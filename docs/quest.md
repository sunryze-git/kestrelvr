# Quest client

The Quest 3 and Quest 3S join as Android headsets in phase 4 ([architecture.md](architecture.md) section 14). The Android client, `kestrel-client-android`, starts the OpenXR session, shows the lobby and streams from a PC with MediaCodec decoders and AAudio. It has streamed from `kestrel-test-server` and from `kestrel-session` with `hello_xr` on a Quest 3 ([results/quest3-client.md](results/quest3-client.md)). This document holds the plan for it: what the client shares with the Steam Frame client, what is Android-only, how it builds on NixOS, and the order of work. What the Quest 3 offers comes from [results/quest3-probe.md](results/quest3-probe.md). The design it follows is in [architecture.md](architecture.md) section 7.

## Shared and Android-only parts

The Quest and Steam Frame clients share three crates.

- `kestrel-client-core` runs the client loop, discovers PCs and manages stream settings and eye sizes.
- `kestrel-client-xr` runs the OpenXR session, tracks the headset and controllers, and renders with Vulkan.
- `kestrel-client-lobby` draws the screens with egui and handles connections.

The Android build also uses `kestrel-proto`, `kestrel-transport`, `kestrel-fec`, `kestrel-decode` with `mediacodec` and `kestrel-audio` with `aaudio`. `kestrel-audio` needs `cmake` on the path to build libopus.

Android-only parts:

- **`kestrel-client-android`.** A cdylib with a NativeActivity through `android-activity`. It runs `kestrel_client_lobby::driver` with the Android pieces, as `kestrel-client-linux` does with the Linux ones.
- **OpenXR start-up.** On Android, `HeadsetOptions::activity` holds an `kestrel_client_xr::AndroidActivity` built from the activity's `JavaVM` and `Activity`. `Headset::new` passes it as the `openxr` crate's `AndroidPlatformInfo` to `Entry::load` and `create_instance`, and requires `XR_KHR_android_create_instance` ([client.md](client.md#openxr)).
- **The `mediacodec` backend in `kestrel-decode`.** It decodes into an `AImageReader` with format `PRIVATE` and usage `GPU_SAMPLED_IMAGE`, and hands out `FrameStorage::HardwareBuffer` frames ([decode.md](decode.md#mediacodec-backend)).
- **A hardware buffer import in the renderer.** The renderer imports each buffer through `VK_ANDROID_external_memory_android_hardware_buffer` with an external format, and samples it through a YCbCr conversion built from that format, with a pipeline per format ([client.md](client.md#openxr)). The import lives in `crates/kestrel-client-xr/src/hardware_buffer.rs`, behind `cfg(target_os = "android")`. Its choices of conversion, rebuild and crop are plain functions in `external_format.rs` beside it, tested on the host.
- **The `aaudio` backend in `kestrel-audio`.** `aaudio::Playback` and `aaudio::Capture` have the shape of the PipeWire ones, with low-latency 48 kHz stereo `f32` streams that reopen after a device disconnects ([audio.md](audio.md#aaudio)). The client asks the user for `RECORD_AUDIO` at start-up ([Client behaviour on the Quest](#client-behaviour-on-the-quest)). Without the permission, `Capture::start` fails with `Error::MicrophonePermission`.
- **An APK build in `cargo xtask android-build`.** `cargo-ndk` compiles the Rust library, and the xtask packages, aligns and signs the APK with `aapt2`, `zipalign` and `apksigner` from the SDK's build tools, without Gradle.

## Build environment

The `android` dev shell in `flake.nix` holds the Android toolchain. Enter it with `nix develop .#android`. It provides:

- the Android SDK through nixpkgs `androidenv`: platform 34, build-tools 35.0.0 and NDK 27.3.13750724
- the Rust toolchain from `rust-toolchain.toml`, `cargo-ndk`, `cmake`, JDK 17 for `apksigner` and `keytool`, and `zip`
- `ANDROID_HOME`, `ANDROID_NDK_ROOT`, `ANDROID_NDK_HOME` and `JAVA_HOME`
- `KESTREL_OPENXR_LOADER_ANDROID`, the path of the OpenXR loader the APK ships, and `KESTREL_FONT_DIR`, the DejaVu fonts' directory

The SDK is unfree, and `androidenv` builds it only after its license is accepted. The `android` shell sets `allowUnfree = true` and `android_sdk.accept_license = true` in its own nixpkgs config, so entering it accepts the Android SDK license. The shell's closure is about 6.4 GiB.

The `android` CI job checks the headset crates:

```sh
nix develop .#android --command cargo ndk -t arm64-v8a -P 32 check \
  -p kestrel-client-core -p kestrel-client-lobby -p kestrel-client-xr --features kestrel-decode/mediacodec,kestrel-audio/aaudio \
  -p kestrel-proto -p kestrel-transport -p kestrel-fec -p kestrel-decode -p kestrel-audio -p kestrel-client-android
```

**OpenXR loader.** The APK ships the Khronos OpenXR loader for Android. It is `libopenxr_loader.so` from `org.khronos.openxr:openxr_loader_for_android` 1.1.65 on Maven Central. It links only Android system libraries, so the APK needs no `libc++_shared.so`. The client keeps the `openxr` crate's `loaded` feature. The flake's `openxr-loader-android` package fetches the AAR by hash and extracts `jni/arm64-v8a/libopenxr_loader.so`. The `android` shell names that file in `KESTREL_OPENXR_LOADER_ANDROID`. If the loader fails to load, the error names `libopenxr_loader.so` and says to reinstall the app.

**APK.** `cargo xtask android-build` builds the APK, and `--release` builds the library with the release profile:

```sh
nix develop .#android
cargo xtask android-build
adb install -r target/android/kestrelvr-debug.apk
adb logcat -s kestrelvr
```

The job runs `cargo ndk -t arm64-v8a -P 32 build -p kestrel-client-android` and strips the library's debug info with the NDK's `llvm-strip`. `aapt2 link` builds the APK from `crates/kestrel-client-android/AndroidManifest.xml` against platform 34's `android.jar`, with the fonts in `assets/fonts/`, and marks a debug build debuggable. `zip` adds the client library and the loader to `lib/arm64-v8a/` uncompressed, since the manifest sets `extractNativeLibs` to `false`. `zipalign -P 16` aligns them to 16 KiB pages. `apksigner` signs the APK with a debug key that the job creates with `keytool` in `target/android/debug.keystore`. The APK lands in `target/android/kestrelvr-debug.apk`, or `kestrelvr-release.apk`, and is signed with the debug key either way. The package id is `io.github.sunryze_git.KestrelVR.Client`, after the dashboard's application id. The APK's `versionName` is the workspace version, such as `26.11.0`, and its `versionCode` is that version's year, month and patch as two digits each, such as 261100, so each release's code is higher than the last. The client logs to logcat under the tag `kestrelvr`.

**adb.** The `adb` in the shell's SDK talks to the headset over USB. The Quest 3's ADB interface is class ff/42/01, which systemd's `uaccess` rule covers, so NixOS needs no udev rule. Developer mode is turned on in the Meta Horizon phone app, which needs an account in a verified developer organization ([Meta](https://developers.meta.com/horizon/documentation/android-apps/enable-developer-mode)).

## Manifest

These entries come from WiVRn's manifest and Meta's documentation. The probe APK used all of them except `RECORD_AUDIO`:

- **Activity.** `android.app.NativeActivity`, with an intent filter for `MAIN`, `LAUNCHER`, `com.oculus.intent.category.VR` and `org.khronos.openxr.intent.category.IMMERSIVE_HMD`.
- **Application metadata.** `com.oculus.vr.focusaware` set to `true`, and `com.oculus.supportedDevices` set to `quest3|quest3s`. A headset missing from that list runs the app in compatibility mode ([Meta](https://developers.meta.com/horizon/documentation/native/android/mobile-native-manifest/)).
- **Features:**
  - `android.hardware.vr.headtracking`
  - `android.hardware.vulkan.version` `0x400000`
  - `com.oculus.feature.PASSTHROUGH` with `required="false"`. Without it the runtime offers no `XR_FB_passthrough` and no alpha-blend mode.
- **Permissions:**
  - `org.khronos.openxr.permission.OPENXR` and `org.khronos.openxr.permission.OPENXR_SYSTEM`
  - `android.permission.INTERNET`
  - `android.permission.RECORD_AUDIO` for the microphone
- **Queries.** A `<queries>` entry for the intent `org.khronos.openxr.OpenXRRuntimeService` and the providers `org.khronos.openxr.runtime_broker;org.khronos.openxr.system_runtime_broker`. On the Quest 3 both brokers returned nothing, and the loader found the runtime through its system manifest.

## Client behaviour on the Quest

- **Eye size base.** The base is the runtime's recommended 1680x1760, because the Android client leaves `HeadsetOptions::panels` empty. The panel's native 2064x2208 is too much at 120 Hz: two decoders at that size fell behind on 7 to 12% of frames. Whether Horizon OS lets an app read `/sys/class/drm` is unknown, and the client does not rely on it. The lobby's eye resolution setting scales from this base, and passing the panel size instead is a one-line change in `kestrel-client-android`. The eye swapchains take the stream's eye size, so a resolution above 100% reaches the display. At 125%, 2104x2200, the stream is about the panel's size.
- **Display rate.**
  - The runtime offers 72, 80, 90 and 120 Hz and picks the starting rate itself. In both probe runs it switched from 90 Hz to 72 Hz 25 to 27 ms after the session became focused, without a request.
  - The lobby requests the saved rate when it starts. `XrSink` requests it again once the session is focused, and again when `XrEventDataDisplayRefreshRateChangedFB` reports a rate it did not ask for ([client.md](client.md#display-rate)).
  - Hello names the rate that `FrameSink::settled_refresh_millihertz` returns when the lobby connects. `XrSink` reads it with `xrGetDisplayRefreshRateFB` and returns it only while the session is focused and the display runs at the requested rate. Without a settled rate, Hello names the rate the lobby measured from the predicted display period. A stale rate in Hello comes back in the PC's settings, and `Client` would request it again.
- **Hello.** The client offers H.265 and AV1 where the headset has a MediaCodec decoder for them, and their 10-bit codecs where the renderer imports hardware buffers. The NDK cannot ask a decoder which profiles it takes, so a 10-bit codec counts where its 8-bit codec does, and a 10-bit stream that fails falls back to 8-bit ([client.md](client.md#10-bit-pictures)). The lobby's codec and 10-bit color rows ask the PC for one of them ([lobby.md](lobby.md)). The device name and vendor id are the runtime's system name and vendor id from `xrGetSystemProperties`. The eye size is the base above, scaled by the lobby's eye resolution, and the refresh rates are the runtime's.
- **Decoder settings.**
  - Each stream opens a `MediaCodecDecoder` per eye, configured for the eye size base. It follows the size in the stream when the PC sends another. Its `FrameStorage::HardwareBuffer` frames go to `XrSink` through `Client`, as dmabuf and CPU frames do on Linux, and the renderer imports them.
  - The decoder is `c2.qti.<codec>.decoder.low_latency`, or the platform's choice, with `vendor.qti-ext-dec-low-latency.enable` set to 1.
  - Neither the low-latency component nor the key changed decode latency, which stays about 4 ms at 1680x1760.
  - The client leaves out `operating-rate` and `priority`, which added about 1.4 ms.
- **YCbCr range.** For the decoded buffers, `vkGetAndroidHardwareBufferPropertiesANDROID` suggests BT.709 narrow range, which matched the limited-range test clips. The KestrelVR encoder writes full range ([encode.md](encode.md)), so the client sets BT.709 full range itself.
- **Fonts.** The APK ships the DejaVu fonts as assets in `assets/fonts/`, and the client passes their bytes to `kestrel_client_lobby::Fonts::from_bytes`.
- **Audio.** Each stream opens an `aaudio::Playback` on the default output for the PC's audio, with the lobby's audio buffer. The microphone thread opens an `aaudio::Capture` while the PC turns the microphone on. When `Capture::start` fails with `Error::MicrophonePermission`, the client logs it once per process and streams without the microphone until the next connection.
- **Discovery.** The lobby browses for PCs with `mdns-sd` on every interface through `kestrel_client_core::discovery`, without a Wi-Fi multicast lock. Add Manually connects by address with the number pad.
- **Config directory.** Keys, `servers.json`, `stream-settings.json` and the lobby's `lobby.json` live in `config/` in the app's internal data directory. Android creates that directory with mode 0771, and the key store accepts only a directory no other user can write, so `ClientKeys::open` creates `config/` with mode 0700.
- **`android-activity`.** The workspace uses 0.6.1, which `winit` already brings in. ALVR pins `=0.6.0` because 0.6.1 froze with one of its dependencies ([research.md](research.md#rust-tooling)). If the Quest client freezes, pinning `=0.6.0` is compatible with `winit`'s requirement of 0.6.0.
- **Event polling.** The NativeActivity glue in `android-activity` holds the activity's lifecycle callbacks until `android_main` polls for events (`set_activity_state` in `native_activity/glue.rs`), so the frame loop polls them each frame. While the session is not running, the client polls them through `XrSink::wait_frame_with` in place of the sink's 50 ms sleep.
- **Lifecycle.** Pausing the activity changes nothing in the client. The runtime moves the OpenXR session out of focus, and a stream stays connected. When the runtime ends the session or the activity is destroyed, the driver drops the connection, which sends the PC a normal close, stops the audio threads and returns from `android_main`.
- **Microphone permission.** At start-up, `permissions::request_microphone` in `kestrel-client-android` calls `Activity.checkSelfPermission` for `android.permission.RECORD_AUDIO` through JNI, and if the app does not hold it, posts `Activity.requestPermissions` to the activity's main thread. `NativeActivity` does not override `onRequestPermissionsResult`, so the answer never reaches the client. The client polls `permissions::microphone_granted` instead, and logs its result each time the activity resumes. On phones, Android pauses the activity while the dialog shows, so the resume after it should carry the answer. This is not verified on the Quest. `Capture::start` checks the permission too ([audio.md](audio.md#aaudio)).

## Order of work

Each step is its own pull request. Each keeps the default build, clippy and tests green.

1. **Android check in CI.**
   - Add the `android` dev shell to `flake.nix`.
   - Add a CI job that runs `cargo ndk check` for the crates above.
2. **Portable fixes in `kestrel-client-lobby` and `kestrel-client-xr`.**
   - A way to give the lobby its fonts as bytes, such as from the APK's assets. `Fonts::from_dir` reads only files in a directory.
   - A way for the Android event loop to poll between frames instead of the sink's idle sleep.
   - A loader error message that names the platform's library and is not about the Steam Frame.
3. **Android platform info through `Headset::new`.** This changes nothing on Linux.
4. **`kestrel-client-android` and `cargo xtask android-build`.**
   - The APK reaches a focused session and shows the lobby's empty state.
   - The lobby runs without discovery or streaming, which steps 6 and 11 add.
   - The eye size base and display rate behave as above.
   - On the host, the crate's contents are behind `cfg(target_os = "android")`, so `cargo clippy --workspace` still passes.
5. **The `mediacodec` backend.**
   - It follows the `Decoder` contract of [decode.md](decode.md).
   - Its state machine is tested against a fake codec with plain `cargo test`, as the `v4l2` backend's is.
6. **First streamed picture.**
   - First against `kestrel-test-server --size 1680x1760 --refresh 90 --pair`, which pairs the headset on its first connection ([First stream](#first-stream)).
   - Then against `kestrel-session` with `hello_xr`, connecting by address and pairing with `kestrel pair`.
   - Hello carries the fields that [Client behaviour on the Quest](#client-behaviour-on-the-quest) lists.
   - `kestrel-client-android` runs `kestrel_client_lobby::driver` with a `MediaCodecDecoder` factory. Its hardware buffer frames reach the renderer's import through `Client` and `XrSink`.
7. **Hardware buffer import.**
   - The renderer builds its YCbCr conversion, sampler and pipeline from the buffer's external format, and builds new ones if it changes. The old ones go after the GPU has finished with them.
   - Imports are cached per buffer, as dmabufs are.
   - The dmabuf import and its extensions are gated on Linux.
8. **Per-eye field of view and IPD (protocol 1.9).**
   - `XrSink` sends each eye's field of view from `xrLocateViews` in Hello field 14 and the IPD in micrometers in field 15 ([client.md](client.md#eye-views)). The Steam Frame client sends them too.
   - The session's HMD uses them, and without them falls back to a 100° field of view and 63 mm ([session.md](session.md#views)).
   - An IPD change during a session, such as from the Quest 3's IPD wheel, takes effect only in the next session ([session.md](session.md#not-done)).
9. **Controllers and haptics.** The controllers use `/interaction_profiles/oculus/touch_controller`. During a stream, the driver samples `XrPoses` once per frame and passes the records to `Client` as its `PoseSource`, as on Linux. The PC's haptics go to `XrPoses::haptics`.
10. **Audio and microphone through AAudio.**
    - The `aaudio` feature of `kestrel-audio` holds `Playback` and `Capture` on AAudio ([audio.md](audio.md#aaudio)).
    - Their delay arithmetic and stereo conversion are tested on the host with plain `cargo test`.
    - `kestrel-client-android` plays the PC's audio through `Playback` and records the microphone through `Capture` while the PC turns it on ([Client behaviour on the Quest](#client-behaviour-on-the-quest)).
    - It asks for `RECORD_AUDIO` at start-up through JNI and checks it again each time the activity resumes.
11. **The lobby on the Quest.**
    - `kestrel_client_lobby::driver` runs the lobby. The headset with its panel source, the audio backend, fonts, config directory and a function that polls the platform's events are parameters. `kestrel-client-android` runs it.
    - Text entry goes through an in-headset keyboard, since NativeActivity has no input method.
    - Discovery uses `mdns-sd`, which found a PC on the Quest 3 without a Wi-Fi multicast lock.

## First stream

The first test streams from `kestrel-test-server` on the PC, which needs a GPU with Vulkan Video H.265 encode:

```sh
nix develop --command cargo run --release -p kestrel-test-server -- \
  --size 1680x1760 --refresh 90 --pair
```

It listens on TCP port 9870 on every interface and binds a free UDP port. With a firewall on the PC, add `--udp-port 9870` and open TCP and UDP port 9870. The test server does not advertise over mDNS, so the PC does not appear in the lobby's list.

1. Install the APK and start KestrelVR in the headset, with `adb logcat -s kestrelvr` running.
2. On the PCs page, choose Add Manually. Enter the PC's IPv4 address and port 9870, since an empty port is 9770, and choose Connect.
3. The headset is not paired yet, so the lobby shows a six-digit code. Type it into the test server's terminal and press Enter.
4. The headset shows the stream: content that scrolls and moves with the head, tinted warm in the left eye and cool in the right. The test server logs the frames, keyframes and poses of each session when it ends.

Later connections need no code, since the headset keeps the PC's key in `servers.json`. The test server does not answer settings requests, so settings changed during its stream stay as they were.

## PC-side gaps

- **Field of view and IPD.** The session's HMD takes each eye's field of view and the IPD from the headset's Hello (protocol 1.9, [session.md](session.md#views)). A turn of the Quest 3's IPD wheel during a session takes effect only in the next session.
- **H.265 level at the panel size.** The session chooses the H.265 level for at least 144 fps ([session.md](session.md#eye-size)), so a stream at the panel size is level 5.2 even at 72 Hz. Whether the Quest's decoder accepts level 5.2 is not tested. At 1680x1760 the level is 5.1.
- **Hand tracking.** No hand tracking reaches the PC. The client sends hand joints only from controller hand tracking through `XR_EXT_hand_tracking_data_source` ([client.md](client.md#openxr)), and the manifest does not ask for hand tracking. Whether the Quest runtime offers controller hand tracking is not tested.

## Open questions

- Who holds the release signing key, and does CI build or sign the APK?

## Not tested

- Streaming from the APK: a game through `kestrel-session`, rates above 72 Hz from the session, audio playback's delay reports, and the microphone's audio reaching the PC.
- A stream while the activity is paused, and the close the PC receives when the activity is destroyed.
- How MediaCodec decodes the server's reference-recovery frames.
- Discovery while the app is in the background.
- Whether the runtime honours a refresh rate request made before the session runs.
- Any stream other than H.265 8-bit: H.265 10-bit, AV1 8-bit and AV1 10-bit, from the session. The probe decoded H.265 Main 10 and AV1 Main 8-bit test clips on the Quest 3, but not AV1 10-bit ([results/quest3-probe.md](results/quest3-probe.md)).
- AV1 on the Quest 3S.
- The Qualcomm decoder's picture-order and software-fence keys. The codec service logs that "early notify" needs them.
- Decoder threads not attached to the JVM log "Failed to get JNIEnv". Decoding works anyway.
- The hardware buffer import's rebuild on an 8-bit to 10-bit switch.
