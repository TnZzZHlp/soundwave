package com.example.audiostream

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import android.os.Process
import android.os.SystemClock
import android.util.Log
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.max

internal class AudioTrackPlayback(
    private val session: Long,
    private val finished: (AudioTrackPlayback, Boolean) -> Unit,
) {
    companion object {
        private const val SAMPLE_RATE = 48_000
        private const val CHANNELS = 2
        private const val CHUNK_FRAMES = SAMPLE_RATE / 200
        private const val BUFFER_FRAMES = CHUNK_FRAMES * 4
        private const val WRITE_TIMEOUT_MS = 1000L
    }

    @Volatile private var running = true
    private val thread = Thread({ run() }, "SoundwaveAudioTrack")

    fun start() = thread.start()

    fun stop() {
        running = false
        thread.interrupt()
    }

    private fun shouldContinue(): Boolean = running && NativeBridge.nativeGetAudioSession() == session

    private fun run() {
        var track: AudioTrack? = null
        var failed = false
        try {
            Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
            if (shouldContinue()) {
                track = buildTrack()
                check(track.state == AudioTrack.STATE_INITIALIZED) { "AudioTrack did not initialize" }
                track.setBufferSizeInFrames(BUFFER_FRAMES)
                writePcm(track)
            }
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        } catch (error: RuntimeException) {
            failed = shouldContinue()
            if (failed) Log.w("Soundwave", "AudioTrack failed; will retry", error)
        } finally {
            track?.let {
                runCatching { it.pause() }
                runCatching { it.flush() }
                runCatching { it.release() }
            }
            finished(this, failed)
        }
    }

    private fun buildTrack(): AudioTrack {
        val minBufferBytes = AudioTrack.getMinBufferSize(
            SAMPLE_RATE,
            AudioFormat.CHANNEL_OUT_STEREO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        return AudioTrack.Builder()
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build(),
            )
            .setAudioFormat(
                AudioFormat.Builder()
                    .setSampleRate(SAMPLE_RATE)
                    .setChannelMask(AudioFormat.CHANNEL_OUT_STEREO)
                    .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                    .build(),
            )
            .setTransferMode(AudioTrack.MODE_STREAM)
            .setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            .setBufferSizeInBytes(max(minBufferBytes, BUFFER_FRAMES * CHANNELS * 2))
            .build()
    }

    private fun writePcm(track: AudioTrack) {
        val chunkBytes = CHUNK_FRAMES * CHANNELS * 2
        val buffer = ByteBuffer.allocateDirect(chunkBytes).order(ByteOrder.nativeOrder())
        val requestOut = LongArray(1)
        var playing = false
        var playbackRequest = 0L
        while (running) {
            val available = NativeBridge.nativeReadPcmDirect(session, buffer, requestOut)
            if (available == -1) return
            if (available == -2) continue
            val request = requestOut[0]
            val requestChanged = request != playbackRequest
            if (requestChanged) {
                if (playing) track.pause()
                track.flush()
                playing = false
                playbackRequest = request
                if (request != 0L && request and 1L == 0L) {
                    NativeBridge.nativeReportPlayback(session, request, false)
                    continue
                }
            }
            if (available == 0) {
                if (request != 0L) {
                    if (playing) {
                        track.pause()
                        track.flush()
                        playing = false
                    }
                    NativeBridge.nativeReportPlayback(session, request, false)
                    Thread.sleep(2)
                    continue
                }
                if (!playing) {
                    Thread.sleep(2)
                    continue
                }
                // Keep AudioTrack running with the zero-filled silence chunk during
                // transient rebuffering so we avoid pause/flush/play hardware restarts.
            }

            buffer.clear()
            var lastWrite = SystemClock.elapsedRealtime()
            var verifyRequest = requestChanged || request != 0L
            while (running && buffer.hasRemaining()) {
                if (verifyRequest && NativeBridge.nativeGetPlaybackRequest(session) != request) break
                val written = track.write(buffer, buffer.remaining(), AudioTrack.WRITE_NON_BLOCKING)
                verifyRequest = true
                check(written >= 0) { "AudioTrack.write returned $written" }
                if (written == 0) {
                    check(SystemClock.elapsedRealtime() - lastWrite < WRITE_TIMEOUT_MS) { "AudioTrack stopped accepting samples" }
                    Thread.sleep(1)
                    continue
                }
                if (buffer.hasRemaining()) lastWrite = SystemClock.elapsedRealtime()
                if (!playing && running && NativeBridge.nativeGetPlaybackRequest(session) == request) {
                    track.play()
                    playing = true
                }
            }
            if (request != 0L && playing && !buffer.hasRemaining() && NativeBridge.nativeGetPlaybackRequest(session) == request) {
                NativeBridge.nativeReportPlayback(session, request, true)
            }
        }
    }
}
