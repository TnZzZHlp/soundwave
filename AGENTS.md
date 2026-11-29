# AGENTS.md

## Project overview

Soundwave streams the Windows default output device (WASAPI loopback) as PCM to Android phones over LAN QUIC. One shared capture feeds an independent QUIC datagram stream per receiver, with no hard receiver cap. There is no cloud service, account system, codec, or mDNS discovery. Android reconnects after a drop with exponential backoff (1–10 s) until the server returns or the user disconnects. See `README.md` for setup and troubleshooting.

Data flow: WASAPI loopback -> shared-mode conversion -> f32 -> i16 PCM -> bounded queue of 10 ms capture blocks -> broadcast fan-out -> per-receiver QUIC datagrams -> Android jitter buffer -> SPSC PCM ring -> Kotlin `AudioTrack`.

Ownership split: Rust owns QUIC, packet validation, certificate pinning, jitter buffer, and PCM ring. Kotlin owns Android lifecycle, notification, Wi-Fi lock, and AudioTrack. Kotlin must not own streaming objects or network state.

## Repository layout

```text
crates/protocol/        # Audio constants, fixed datagram header, postcard control messages
crates/transport/       # Quinn control/datagram helpers, pairing, fingerprint-pinned TLS
windows-server/src/     # clap options and GPUI dashboard/tray; Windows runtime
  application/         # Capture hub, receiver registry, sessions, volume and calibration
  audio/               # WASAPI capture and conversion
  network/             # QUIC listener and silence detection
  ui/                  # Desktop windows and tray
android/app/src/main/rust/                         # QUIC, jitter, PCM ring, soundwave_native JNI library
android/app/src/main/java/com/example/audiostream/  # Activity, foreground service, AudioTrack, JNI bridge
```

## Stack

- Rust edition 2024; `rust-toolchain.toml` selects stable with Clippy and rustfmt. The workspace declares Rust 1.85; `windows-server` overrides it to 1.89. Core libraries use Tokio, Quinn 0.11, rustls 0.23 with ring, and postcard. GPUI and WASAPI dependencies are Windows-only.
- Declare shared Rust dependencies in root `Cargo.toml` under `[workspace.dependencies]` and reference them with `.workspace = true`; internal crates use path dependencies.
- Android: Kotlin 2.0.21, AGP 8.7.3, Java/JVM target 17, compile/target SDK 36, Build Tools 36.0.0, min SDK 26, ABIs `arm64-v8a` and `x86_64`.

## Build and verify

Run these non-mutating Rust checks from the root (verified on Linux):

```bash
cargo fmt --check
cargo check --workspace --all-targets --all-features
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

- `Justfile` provides build and verification shortcuts (`cargo install just`). Prefer the direct checks above for validation: `just verify` also invokes `cargo lint`, which is not defined in the checked-in Cargo config and may rewrite sources if locally aliased to Clippy `--fix`.
- **Windows:** `cargo build --release -p audio-stream-server` on Windows with the MSVC toolchain and Windows SDK (`fxc.exe` for GPUI). The non-Windows binary is a stub; Linux tests cover the portable server modules and Android Rust crate, not WASAPI or the desktop UI. On Unix, `just build-server` is a compile check only (`x86_64-pc-windows-gnu` Rust target and MinGW-w64), not a release build.
- **Android:** Install JDK 17, Android SDK Platform 36, Build Tools 36.0.0, and the NDK. Set `ANDROID_NDK_HOME` (or `ANDROID_NDK_ROOT`), run `cargo install cargo-ndk` and `rustup target add aarch64-linux-android x86_64-linux-android`. From `android/`, run `./gradlew :app:assembleRelease` (`.\gradlew.bat :app:assembleRelease` on Windows). Gradle's `buildRustNative` runs `cargo ndk -t arm64-v8a -t x86_64 -o ../jniLibs build --release` from `android/app/src/main/rust`; it packages `libsoundwave_native.so` into `android/app/build/outputs/apk/release/app-release.apk`.
- `.github/workflows/release.yml` builds the native MSVC executable and signed APK for `v*` tags or a manual run. Gradle generates a reusable local development keystore if none is supplied. Do not commit keystores, signing credentials, or server private keys; Android updates require the original signing key.

## Coding conventions

- Rust 2024 idioms: `#![deny(unsafe_op_in_unsafe_fn)]` at crate top (server `main.rs` and Android `lib.rs`); `#[unsafe(no_mangle)]` and `pub extern "system"` for JNI exports.
- JNI exports are named `Java_com_example_audiostream_NativeBridge_native*` and mirror `NativeBridge.kt`; renaming one side breaks the other.
- Rust tests are inline in `#[cfg(test)]` modules, including local QUIC tests; doc comments (`///`) on public items are the norm. The Kotlin calibration output check under `android/app/src/test/` is a standalone `main()`, not a JUnit suite.
- No emoji anywhere (source, comments, docs, commit messages).

## Architecture rules to preserve

- Wire format: fixed 12-byte big-endian header (`sequence u32 | timestamp u64`, timestamp in source samples) followed by i16 LE PCM. Postcard control messages travel on a reliable, length-delimited QUIC stream. Both peers must agree on `PROTOCOL_VERSION` in `crates/protocol/src/control.rs`; incompatible wire changes require a version bump and a coordinated upgrade.
- Bounded latency policy: if the capture queue or PCM ring is full, drop the oldest; underrun becomes silence. Never let buffering grow unbounded.
- Independent per-receiver volume: every connected receiver plays immediately at its own system media volume without calibration or group profiles. Volume sliders in both the main window and the tray right-click popup adjust each receiver independently via `SetVolume` (`VolumePurpose::User`).
- Datagram sizing: use Quinn's maximum datagram size to pick 10/5/4/2/1 ms packets and advertise the chosen duration in `StreamInfo`. Never assume an Ethernet MTU or rely on IP fragmentation.
- Security: the server creates a persistent self-signed cert and key in `%LOCALAPPDATA%\Soundwave` (or `--identity-dir`); Android pins the leaf SHA-256 fingerprint. Treat a changed fingerprint as a pairing change; verify it with a trusted source instead of bypassing pinning.
- Jitter starts at 20 ms and Android automatically raises it in 10 ms steps after underruns or late packets, capped at 100 ms. Confirmed-missing sequences become silence, never infinite waits.

## Constraints and pitfalls

- Each receiver adds about 1.5 Mbit/s of PCM over Wi-Fi, so AP airtime is the practical limit. Allow inbound UDP 48400 by default in Windows Firewall; opening TCP alone does not help.
- `--capture-to` writes raw PCM (no WAV header): 48 kHz, stereo, i16 LE.
- `.gitignore` excludes `target/`, `android/app/src/main/jniLibs/`, Gradle artifacts, `*.pcm`, `*.wav` — do not commit generated native libs.
- For end-to-end playback, use Windows with a default render device and preferably a physical Android phone on the same LAN. AP isolation blocks connectivity. QR pairing requires IPv4; `--pairing-host` changes what is advertised, not where the server listens.
