# Soundwave — Windows to Android LAN audio

Soundwave captures the current Windows output device with WASAPI loopback and streams PCM to Android phones over LAN QUIC. Several phones can listen at the same time; the server sends one independent QUIC datagram stream to each receiver. It is intentionally a small V0.2: no cloud service, accounts, WebRTC, RTP, virtual audio device, or codec is involved.

```text
Windows system audio
  WASAPI loopback → Windows shared-mode conversion → f32 → i16 PCM
  bounded 10 ms capture queue → fan-out → one QUIC Datagram stream per receiver
  reliable per-receiver QUIC control stream (Hello / StreamInfo / Start / Stop / AdjustVolume / AudioIdle)
  Android QUIC client → jitter buffer → lock-free PCM ring
  Kotlin AudioTrack platform shim → speaker / headset
```

The Android foreground service owns the process lifecycle and notification. Rust owns the QUIC connection, packet parsing, certificate pinning, jitter buffer, and PCM ring; Kotlin does not own streaming objects or network state.

The Android native crate is included in the top-level Cargo workspace so its portable protocol, jitter, and JNI code receives the same host-side checks and tests. Android ABI packaging still happens separately through `cargo-ndk`.

## Project layout

```text
.
├── crates/
│   ├── protocol/       # Audio format constants, datagram encoding, and control messages
│   └── transport/      # Quinn control/datagram helpers and fingerprint-pinned TLS
├── windows-server/     # WASAPI loopback CLI and QUIC sender
└── android/
    └── app/
        └── src/main/
            ├── java/com/example/audiostream/ # Activity, foreground service, notification, JNI declarations
            └── rust/                         # Android QUIC/jitter/ring JNI cdylib
```

## Wire format and latency policy

Every audio datagram has a fixed manual, network-byte-order header:

```text
0              4              12
+--------------+--------------+----------------------
| sequence u32 | timestamp u64| PCM i16 LE payload
+--------------+--------------+----------------------
```

The normal source format is 48 kHz, stereo, signed 16-bit little-endian PCM. Capture produces 10 ms blocks (480 samples per channel, 1,920 bytes). Before sending, the server checks Quinn's advertised maximum datagram size. It uses 10 ms when safe; otherwise it splits a capture block into 5 ms, 4 ms, 2 ms, or 1 ms packets and advertises that frame duration in `StreamInfo`. It never assumes a fixed Ethernet MTU or relies on IP fragmentation.

The live path is deliberately bounded. If the capture queue or PCM ring is full, the oldest audio is discarded. A playback underrun becomes silence. This prevents unbounded latency growth when Wi-Fi or the output device falls behind.

The Android client starts with a 20 ms jitter target. When it detects playback underruns or packets arriving too late, it automatically increases the target by 10 ms, up to 100 ms, and briefly re-buffers. The client tolerates small reordering, converts a confirmed missing sequence to silence, and never waits forever for a lost packet.

Use the server dashboard to adjust media volume. With one phone connected, its slider changes the phone's system media volume directly. With multiple phones, the master device's slider adjusts the group using a saved calibration profile. These commands travel over the reliable control stream; they do not apply a private `AudioTrack` gain.

The calibration profile is a multi-phone feature. While exactly one phone is connected the server streams to it directly at whatever system media volume the phone already has, and no calibration profile is needed or consulted. That bypass is granted once the phone reports a usable device status, and it is not revoked when a second phone connects: the first phone keeps playing, while the newly joined phone waits until it matches a saved profile role with confirmed volumes. When the second phone leaves, the remaining phone continues without a gap.

## Security and pairing

QUIC always uses TLS. On its first launch, the Windows server creates a self-signed certificate and private key in:

```text
%LOCALAPPDATA%\Soundwave
```

The server dashboard and **Server information** dialog show the SHA-256 certificate fingerprint. Android pins the actual leaf certificate hash; it does not accept arbitrary certificates. The identity persists across server restarts, so the fingerprint stays stable unless that directory is removed or `--identity-dir` is changed.

Treat a changed fingerprint as a pairing change. Do not accept a fingerprint from an untrusted source.

## Requirements

Windows server:

- Windows 10 or Windows 11
- Rust stable with the MSVC toolchain
- An active default Windows render/output device

Android app:

- Android Studio with Android SDK and Android NDK installed
- Android SDK Platform 36 and Build Tools 36.0.0
- JDK 17
- Rust stable
- `cargo-ndk`
- A physical `arm64-v8a` phone is the primary target; `x86_64` is included for an emulator

Both devices must be on the same LAN. Enterprise/guest Wi-Fi networks with AP isolation will usually prevent the connection.

## Build everything with Just

Install the task runner once:

```powershell
cargo install just
```

From the repository root, build the release Windows server and signed Android APK with:

```powershell
just
```

`just` runs the Android Gradle wrapper after the release Windows-server build, so the Android prerequisites above are required. The APK is written to `android\app\build\outputs\apk\release\app-release.apk`. On the first local build, Gradle creates a throwaway signing key at `android\app\local-release.keystore`; that key is for development installs only. Official builds are signed with the release keystore held in the repository's GitHub Actions secrets.

Useful task shortcuts:

```powershell
just                 # Release Windows server and Android APK
just build           # All release workspace crates and Android APK
just build-server    # Release Windows server only
just build-android   # Signed Android release APK only
just verify          # Rust format, check, test, and lint
just --list          # List tasks
```

## Build the Windows server

From the repository root:

```powershell
cargo build --release -p audio-stream-server
```

The executable is `target\release\audio-stream-server.exe`. Build it on Windows: the release profile links a static CRT and GPUI compiles its HLSL shaders with `fxc.exe` from the Windows SDK, so a Unix host cannot produce a working release build. On Unix, `just build-server` runs a `x86_64-pc-windows-gnu` compile check instead; it requires the `x86_64-pc-windows-gnu` Rust target and MinGW-w64 linker, and `just` on Unix cannot produce the exe.

Useful development checks:

```powershell
cargo fmt --check
cargo test --workspace --all-targets
cargo check --workspace --all-targets --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

### Validate capture before networking

This writes raw 48 kHz, stereo, i16 little-endian PCM and is useful for verifying that WASAPI loopback sees the system mix:

```powershell
cargo run -p audio-stream-server -- --capture-to capture.pcm --capture-seconds 10
```

The result is raw PCM, not a WAV container. Open it in an audio editor as `48000 Hz`, `signed 16-bit little-endian`, `stereo`.

## Run the Windows server

```powershell
$env:RUST_LOG = "info"
target\release\audio-stream-server.exe
```

By default it listens on all IPv4 interfaces through a single QUIC socket bound to `0.0.0.0:48400`. To change the bind address or identity directory:

```powershell
audio-stream-server --bind 0.0.0.0:48400 --identity-dir C:\SoundwaveIdentity
```

The normal server executable uses the Windows GUI subsystem, so launching it from Explorer opens no terminal window. Instead, **Soundwave Server** opens as a taskbar window and adds a notification-area icon. The dashboard shows the selected IPv4 pairing endpoint and a QR code containing that address, the actual QUIC port, and the public SHA-256 certificate pin; it never contains the certificate private key or session credentials. For manual pairing, use the endpoint shown next to the QR code and the full fingerprint under **Server information**. Closing the dashboard hides it while the server keeps running. Left-click the notification-area icon to pause or enable audio without opening the dashboard. Right-click it to find the same audio toggle, show the dashboard, open **Server information** or **Settings**, or exit the server. Pausing audio keeps phones connected but stops new PCM datagrams; after their audio buffers drain, the phones play silence until audio is enabled again.

With the default wildcard bind, the server lists all usable IPv4 addresses from active non-loopback, non-tunnel adapters at startup. Addresses on adapters with an IPv4 gateway come first, with private addresses preferred within each group. If more than one address is available, the dashboard selects the first by default. Click the IP reachable from your phone to update the QR code, displayed endpoint, and **Copy pairing link** together. This does not change the listener or interrupt existing connections.

To advertise only one address without changing where the server listens, pass `--pairing-host`:

```powershell
audio-stream-server --pairing-host 192.168.1.100
```

A specific IPv4 `--bind` limits the listener and pairing to that address. If both options are specified with a non-wildcard bind, their IPv4 addresses must match for pairing. QR pairing is unavailable with an IPv6 bind. Use **Exit** in the dashboard or notification-area menu to stop a GUI-launched server.

## Build the Android app

1. Install the NDK through Android Studio and point `ANDROID_NDK_HOME` (or `ANDROID_NDK_ROOT`) at it.
2. Install `cargo-ndk` and Android Rust targets:

   ```powershell
   cargo install cargo-ndk
   rustup target add aarch64-linux-android x86_64-linux-android
   ```

3. Open `android/` in Android Studio, let Gradle sync, and build `app`. The `buildRustNative` Gradle task runs:

   ```powershell
   cd android\app\src\main\rust
   cargo ndk -t arm64-v8a -t x86_64 -o ../jniLibs build --release
   ```

   It packages `libsoundwave_native.so` for the selected ABIs before the APK is assembled.

4. Install the signed release APK on the phone.

The Gradle configuration uses API 36, min SDK 26, and Java 17. If you use a command-line Gradle installation instead of Android Studio, run this from `android/`:

```powershell
gradle :app:assembleRelease
```

## Use the Android app

1. Start the Windows server. If the dashboard lists multiple IPs, select the one reachable from your phone before scanning.
2. In **Audio Stream**, tap **Scan pairing QR** and scan the code. The app fills the host, port, and TLS fingerprint but does not connect automatically.
3. Review the populated values, then tap **Connect**.
4. Allow notification permission when Android asks.

The scanner is built into the app: CameraX opens the camera in a dedicated scan screen and ZXing decodes the frames locally. Nothing is sent to another app or service, and scanning works on devices without Google Play services. The app asks for camera access the first time the scan button is used; without it, the host, port, and fingerprint can still be entered manually.

The app starts a `mediaPlayback` foreground service before connecting and holds a Wi-Fi lock only while a live stream is active. The notification has a **Disconnect** action. Audio continues when the activity is destroyed, the app is switched away from, the screen is off, or the phone is locked. Disconnect stops the QUIC task, clears the ring, stops AudioTrack, releases the Wi-Fi lock, removes the foreground notification, and stops the service. If the stream ends for any other reason (server shutdown, network drop, handshake failure), the client reconnects automatically with an exponential backoff from 1 s to 10 s, retrying indefinitely until the server returns or the user disconnects. During connection attempts and retry backoff, AudioTrack is stopped and the Wi-Fi lock is released; both resume after the stream reaches `Connected`.

The UI shows a conservative estimated latency, current buffer duration, and packet/loss/late/underrun counters. The latency number is an estimate (`RTT / 2 + jitter/ring buffering`), not a claim of exact speaker-output latency.

## Releases

Pushing a `v*` tag, or running the **release** workflow manually with a tag, builds and publishes both artifacts:

- `soundwave-<version>.apk`, signed with the release keystore, for `arm64-v8a` and `x86_64`
- `audio-stream-server.exe`, built natively for Windows with the MSVC toolchain and a static CRT

Both jobs also upload `SHA256SUMS-*.txt`, and the workflow verifies the APK signature with `apksigner` before publishing. `versionName` comes from the tag without its leading `v`; `versionCode` is the commit count of the tagged revision.

Release signing uses four repository secrets:

| Secret | Contents |
| --- | --- |
| `SOUNDWAVE_KEYSTORE_BASE64` | Base64 of the PKCS12 release keystore |
| `SOUNDWAVE_KEYSTORE_PASSWORD` | Keystore password |
| `SOUNDWAVE_KEY_ALIAS` | Key alias inside the keystore |
| `SOUNDWAVE_KEY_PASSWORD` | Key password |

The Gradle build also accepts the same values through `SOUNDWAVE_KEYSTORE_PATH`, `SOUNDWAVE_KEYSTORE_PASSWORD`, `SOUNDWAVE_KEY_ALIAS`, and `SOUNDWAVE_KEY_PASSWORD`, or the matching `soundwaveKeystorePath`, `soundwaveKeystorePassword`, `soundwaveKeyAlias`, `soundwaveKeyPassword` Gradle properties, so a signed APK can be reproduced locally. Keep the keystore and its passwords out of the repository: Android only accepts updates to an installed app when the signing key matches.

## Windows Firewall

Allow inbound **UDP 48400** for `audio-stream-server.exe`. QUIC uses UDP; opening TCP 48400 alone is not sufficient.

## Troubleshooting

| Symptom | Check |
| --- | --- |
| Android cannot connect | Select the server IP reachable from your phone, verify Windows Firewall permits the listening UDP port (48400 by default), and check that guest/AP isolation is disabled. |
| Pairing QR is unavailable | Check the reason shown in the dashboard. Use an IPv4 bind and, if needed, restart with a reachable `--pairing-host <IPv4>` compatible with the bind. |
| QR scan cannot start | Grant camera permission to the app and make sure no other app is holding the camera, or enter the host, port, and fingerprint manually. |
| Certificate error | Copy the current server fingerprint exactly. Delete neither the server identity directory nor the app’s saved pairing unintentionally. |
| No sound | Run `--capture-to capture.pcm` and inspect the raw file. Verify Windows is playing through its default output device. |
| One phone connected but silent | Check the dashboard device row for a role label. A phone that connected but never reported a device status cannot be granted playback; reconnecting it usually fixes this. |
| Immediate disconnect | Confirm the Android app and server agree on the protocol version (see [Upgrading](#upgrading)) and that the phone can reach the entered IP address. |
| Repeating underruns or clicks | The client automatically increases its jitter target after underruns or late packets. If problems continue at the 100 ms cap, use a stronger Wi-Fi signal, disable power-saving restrictions, and avoid congested 2.4 GHz networks. |
| High latency | Check the displayed buffer/loss counters. Persistent packet loss or ring overflow means the network/output cannot sustain the stream. |
| One phone stutters while others are fine | Expected: each receiver has its own QUIC congestion control and drops only its own audio. Improve that phone's Wi-Fi signal or reduce interference. |
| Many receivers stutter together | Every receiver costs another ~1.5 Mbit/s of the same PCM over the air, and they share one AP's airtime. The server logs a warning above four receivers; move to 5 GHz, or use fewer phones. |
| Android native build fails | Ensure `cargo-ndk`, the matching NDK, and `aarch64-linux-android` Rust target are installed; then rebuild `buildRustNative`. |

## Upgrading

The current protocol version is 9. A server and app that disagree on it refuse the handshake, so upgrade both together: a v0.4 app cannot stream from a v0.3 or earlier server, and a v0.3 or earlier app cannot stream from a v0.4 server.

Version 0.2 added multi-receiver streaming and idle-stream pausing, which raised `PROTOCOL_VERSION` from 5 to 6 for the `AudioIdle` control message; per-device volume control and microphone-assisted calibration then raised it to 8. The Windows TLS identity in `%LOCALAPPDATA%\Soundwave` is unchanged by an upgrade, so the pairing QR code and the fingerprint already stored on each phone keep working.

Version 0.3 changed no wire format: single-device playback is a server-side decision, so a v0.2 app keeps working against a v0.3 server and the protocol version stays 8.

Version 0.4 raised `PROTOCOL_VERSION` to 9 to add session-scoped reconnect handling and control-stream recovery, along with multi-IP pairing selection and single-click tray audio toggling. Upgrade both the Windows server and the Android app together; the stored TLS fingerprint stays valid and does not require re-pairing.

## Current V0.2 boundaries

This project intentionally does not yet provide Opus, mDNS discovery, device selection, iOS/Linux/macOS support, public-Internet traversal, or accounts. PCM transport remains codec-neutral at the QUIC packet layer so an Opus encoder/decoder can be introduced later without replacing the control or datagram transport.
