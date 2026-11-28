package com.example.audiostream

import android.content.Context
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.provider.Settings

internal class DeviceVolumeControl(context: Context) {
    private val manager = context.getSystemService(AudioManager::class.java)
    private val deviceId = Settings.Secure.getString(context.contentResolver, Settings.Secure.ANDROID_ID) ?: ""
    private val name = "${Build.MANUFACTURER} ${Build.MODEL}".take(80)
    private val handler = Handler(Looper.getMainLooper())
    private data class Calibration(val session: Long, val volume: Int)

    private var calibration: Calibration? = null
    private var deadline = 0L
    private var reportedVolume = -1
    private val watchdog = object : Runnable {
        override fun run() {
            val session = NativeBridge.nativeGetAudioSession()
            calibration?.let {
                if (it.session != session || SystemClock.elapsedRealtime() >= deadline) {
                    val failed = !cancelCalibration(it.session)
                    if (it.session == session) report(session, 0, failed)
                }
            }
            if (session != 0L &&
                runCatching { manager.getStreamVolume(AudioManager.STREAM_MUSIC) != reportedVolume }.getOrDefault(false)
            ) {
                report(session, 0, false)
            }
            handler.postDelayed(this, 200)
        }
    }
    private val routeCallback = object : AudioDeviceCallback() {
        override fun onAudioDevicesAdded(devices: Array<out AudioDeviceInfo>) = routeChanged()
        override fun onAudioDevicesRemoved(devices: Array<out AudioDeviceInfo>) = routeChanged()
    }

    init {
        manager.registerAudioDeviceCallback(routeCallback, handler)
        handler.postDelayed(watchdog, 500)
    }

    fun close() {
        cancelCalibration()
        handler.removeCallbacks(watchdog)
        manager.unregisterAudioDeviceCallback(routeCallback)
    }

    fun cancelCalibration(session: Long = calibration?.session ?: NativeBridge.nativeGetAudioSession()): Boolean {
        NativeBridge.nativeStopTestTone(session)
        val original = calibration?.takeIf { it.session == session }?.volume ?: return true
        calibration = null
        return runCatching {
            if (!speakerOnly()) return@runCatching false
            manager.setStreamVolume(AudioManager.STREAM_MUSIC, original, 0)
            manager.getStreamVolume(AudioManager.STREAM_MUSIC) == original
        }.getOrDefault(false)
    }

    private fun routeChanged() {
        val session = NativeBridge.nativeGetAudioSession()
        val failed = runCatching {
            !speakerOnly() && !cancelCalibration()
        }.getOrElse {
            cancelCalibration()
            true
        }
        report(session, 0, failed)
    }

    fun applyPending(session: Long) {
        while (true) {
            val command = NativeBridge.nativeTakeDeviceCommand(session)
            if (command == 0L) return
            val requestId = command ushr 24
            val operation = (command ushr 16) and 0xff
            var failed = false
            var restoredExpiredCalibration = false
            var commandVolume: Int? = null
            try {
                if (calibration?.session == session && SystemClock.elapsedRealtime() >= deadline) {
                    restoredExpiredCalibration = true
                    failed = !cancelCalibration(session)
                }
                val calibrating = calibration?.session == session
                when (operation) {
                    1L -> if (calibrating) deadline = SystemClock.elapsedRealtime() + 6000
                    2L, 6L, 7L -> {
                        if (manager.isVolumeFixed || (operation != 2L && !speakerOnly()) || (operation == 6L && !calibrating) || (calibrating && !speakerOnly())) {
                            failed = true
                        } else {
                            val index = (command and 0xffff).toInt().coerceIn(minimum(), manager.getStreamMaxVolume(AudioManager.STREAM_MUSIC))
                            manager.setStreamVolume(AudioManager.STREAM_MUSIC, index, 0)
                            val actual = manager.getStreamVolume(AudioManager.STREAM_MUSIC)
                            commandVolume = actual
                            failed = actual != index
                        }
                    }
                    3L -> {
                        if (manager.isVolumeFixed || !speakerOnly()) {
                            failed = true
                        } else {
                            if (!calibrating) calibration = Calibration(session, manager.getStreamVolume(AudioManager.STREAM_MUSIC))
                            deadline = SystemClock.elapsedRealtime() + 6000
                        }
                    }
                    4L -> failed = !cancelCalibration(session)
                    8L -> failed = true
                    5L -> {
                        val expected = (command and 0xffff).toInt()
                        if (!calibrating || !speakerOnly() || manager.getStreamVolume(AudioManager.STREAM_MUSIC) != expected) {
                            failed = true
                        } else {
                            calibration = null
                        }
                    }
                }
            } catch (_: RuntimeException) {
                failed = true
            }
            report(session, requestId, failed, operation == 1L && !restoredExpiredCalibration, commandVolume)
        }
    }

    private fun minimum(): Int = if (Build.VERSION.SDK_INT >= 28) manager.getStreamMinVolume(AudioManager.STREAM_MUSIC) else 0

    private fun speakerOnly(): Boolean = CalibrationOutputPolicy.isSpeakerOnly(
        manager.getDevices(AudioManager.GET_DEVICES_OUTPUTS).map { it.type }.toIntArray(),
    )

    private fun report(session: Long, requestId: Long, failed: Boolean, observeExternalChange: Boolean = false, commandVolume: Int? = null) {
        if (session == 0L || NativeBridge.nativeGetAudioSession() != session) return
        try {
            val volume = commandVolume ?: manager.getStreamVolume(AudioManager.STREAM_MUSIC)
            var values = volume.toLong()
            values = values or (minimum().toLong() shl 16)
            values = values or (manager.getStreamMaxVolume(AudioManager.STREAM_MUSIC).toLong() shl 32)
            if (manager.isVolumeFixed) values = values or (1L shl 48)
            if (speakerOnly()) values = values or (1L shl 49)
            if (failed) values = values or (1L shl 50)
            if (observeExternalChange && !failed && requestId != 0L && reportedVolume >= 0 && volume != reportedVolume) {
                NativeBridge.nativeReportDevice(session, 0, deviceId, name, values)
            }
            if (!failed || commandVolume != null) reportedVolume = volume
            NativeBridge.nativeReportDevice(session, requestId, deviceId, name, values)
        } catch (_: RuntimeException) {
            NativeBridge.nativeReportDevice(session, requestId, deviceId, name, (1L shl 48) or (1L shl 50))
        }
    }
}
