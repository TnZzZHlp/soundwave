package com.example.audiostream

import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.media.AudioManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.SystemClock
import kotlin.math.abs

/**
 * Foreground-service owner for background, lock-screen, and task-switch audio.
 * Rust owns QUIC/jitter/ring state; AudioTrack is the small Android platform shim.
 */
class AudioService : Service() {
    companion object {
        const val ACTION_CONNECT = "com.example.audiostream.action.CONNECT"
        const val ACTION_DISCONNECT = "com.example.audiostream.action.DISCONNECT"
        const val EXTRA_HOST = "host"
        const val EXTRA_PORT = "port"
        const val EXTRA_FINGERPRINT = "fingerprint"
        private const val PLAYBACK_RETRY_MS = 500L
    }

    private var playback: AudioTrackPlayback? = null
    private var resourceSession = 0L
    private var retryPlaybackAt = 0L
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null
    private var reconnectRequested = false
    private var currentServer = ""
    private var lastNotifiedState = Int.MIN_VALUE
    private val mainHandler = Handler(Looper.getMainLooper())
    private val deviceVolume by lazy { DeviceVolumeControl(this) }

    @Volatile private var statusThread: Thread? = null

    private fun updateStatus() {
        val state = NativeBridge.nativeGetState()
        val text = when (state) {
            NativeBridge.STATE_CONNECTING -> "Connecting to $currentServer"
            NativeBridge.STATE_CONNECTED -> "Connected to $currentServer"
            NativeBridge.STATE_ERROR -> "Connection lost — retrying"
            NativeBridge.STATE_DISCONNECTED -> "Disconnected"
            else -> "Preparing audio stream"
        }
        if (state != lastNotifiedState) {
            getSystemService(NotificationManager::class.java)
                .notify(NotificationHelper.NOTIFICATION_ID, NotificationHelper.build(this@AudioService, text))
            lastNotifiedState = state
        }
        syncStreamingResources()
    }

    private fun watchStatus() {
        if (statusThread != null) return
        val thread = Thread({
            val watcher = Thread.currentThread()
            var revision = -1L
            while (statusThread === watcher) {
                val updated = NativeBridge.nativeWaitForUpdate(revision)
                if (updated != revision) {
                    revision = updated
                    mainHandler.post {
                        if (statusThread === watcher) updateStatus()
                    }
                }
            }
        }, "SoundwaveStatus")
        statusThread = thread
        thread.start()
    }

    override fun onCreate() {
        super.onCreate()
        NotificationHelper.createChannel(this)
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_CONNECT -> {
                val host = intent.getStringExtra(EXTRA_HOST)?.trim().orEmpty()
                val port = intent.getIntExtra(EXTRA_PORT, 48_400)
                val fingerprint = intent.getStringExtra(EXTRA_FINGERPRINT)?.trim().orEmpty()
                connect(host, port, fingerprint)
            }
            ACTION_DISCONNECT -> disconnectAndStop()
        }
        return START_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onDestroy() {
        reconnectRequested = false
        lastNotifiedState = Int.MIN_VALUE
        statusThread = null
        playback?.stop()
        releaseWifiLock()
        deviceVolume.close()
        NativeBridge.nativeShutdown()
        super.onDestroy()
    }

    private fun connect(host: String, port: Int, fingerprint: String) {
        deviceVolume.cancelCalibration()
        if (host.isBlank() || fingerprint.isBlank() || !NativeBridge.nativeConnect(host, port, fingerprint)) {
            currentServer = host.ifBlank { "Windows server" }
            startForeground(
                NotificationHelper.NOTIFICATION_ID,
                NotificationHelper.build(this, "Connection setup failed — open the app"),
            )
            updateStatus()
            return
        }

        reconnectRequested = true
        lastNotifiedState = Int.MIN_VALUE
        currentServer = "$host:$port"
        startForeground(
            NotificationHelper.NOTIFICATION_ID,
            NotificationHelper.build(this, "Connecting to $currentServer"),
        )
        syncStreamingResources()
        watchStatus()
    }

    private fun disconnectAndStop() {
        deviceVolume.cancelCalibration()
        reconnectRequested = false
        lastNotifiedState = Int.MIN_VALUE
        statusThread = null
        NativeBridge.nativeDisconnect()
        playback?.stop()
        releaseWifiLock()
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    private fun syncStreamingResources() {
        val session = NativeBridge.nativeGetAudioSession()
        if (session != resourceSession) {
            playback?.stop()
            deviceVolume.cancelCalibration(resourceSession)
            resourceSession = session
            retryPlaybackAt = 0
        }
        if (reconnectRequested && session != 0L) {
            deviceVolume.applyPending(session)
            applyVolumeAdjustment(session)
        }
        if (reconnectRequested && session != 0L && NativeBridge.nativeIsAudioActive(session)) {
            acquireWifiLock()
            startPlayback(session)
        } else {
            playback?.stop()
            if (playback == null && session != 0L) {
                NativeBridge.nativeReportPlayback(session, NativeBridge.nativeGetPlaybackRequest(session), false)
            }
            releaseWifiLock()
        }
    }

    private fun startPlayback(session: Long) {
        if (playback != null || SystemClock.elapsedRealtime() < retryPlaybackAt) return
        val worker = AudioTrackPlayback(session) { worker, failed ->
            mainHandler.post {
                if (playback === worker) {
                    playback = null
                    if (reconnectRequested && failed && resourceSession == session) {
                        retryPlaybackAt = SystemClock.elapsedRealtime() + PLAYBACK_RETRY_MS
                        mainHandler.postDelayed({ if (reconnectRequested) syncStreamingResources() }, PLAYBACK_RETRY_MS)
                    }
                    if (reconnectRequested) syncStreamingResources()
                }
            }
        }
        playback = worker
        worker.start()
    }

    private fun applyVolumeAdjustment(session: Long) {
        val steps = NativeBridge.nativeTakeVolumeAdjustment(session)
        if (steps == 0) return
        val manager = getSystemService(AudioManager::class.java)
        val direction = if (steps > 0) AudioManager.ADJUST_RAISE else AudioManager.ADJUST_LOWER
        runCatching {
            repeat(abs(steps)) {
                manager.adjustStreamVolume(AudioManager.STREAM_MUSIC, direction, 0)
            }
        }
    }

    @Suppress("DEPRECATION")
    private fun acquireWifiLock() {
        if (wifiLock?.isHeld != true) {
            releaseWifiLockOnly()
            val manager = applicationContext.getSystemService(WIFI_SERVICE) as? WifiManager
            if (manager != null) {
                val mode = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                } else {
                    WifiManager.WIFI_MODE_FULL_HIGH_PERF
                }
                wifiLock = manager.createWifiLock(mode, "Soundwave:streaming").apply {
                    setReferenceCounted(false)
                    acquire()
                }
            }
        }
        if (wakeLock?.isHeld != true) {
            val powerManager = applicationContext.getSystemService(POWER_SERVICE) as? PowerManager
            if (powerManager != null) {
                wakeLock = powerManager.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "Soundwave:streaming").apply {
                    setReferenceCounted(false)
                    acquire()
                }
            }
        }
    }

    private fun releaseWifiLockOnly() {
        wifiLock?.let { lock ->
            if (lock.isHeld) lock.release()
        }
        wifiLock = null
    }

    private fun releaseWifiLock() {
        releaseWifiLockOnly()
        wakeLock?.let { lock ->
            if (lock.isHeld) lock.release()
        }
        wakeLock = null
    }
}
