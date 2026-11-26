# Linux PCVR streaming: landscape research

Snapshot as of 2026-11-23. Sources are linked inline. "Unverified" marks claims not confirmed from a primary source. "Inference" marks conclusions drawn from reading or grepping source code rather than from documentation.

Source code references are to WiVRn `master` at commit 04837ba and ALVR `master` (workspace version `21.0.0-dev14`) as read on 2026-11-22.

## 1. Summary

- Two open-source Linux streamers exist: [WiVRn](https://github.com/WiVRn/WiVRn) (GPL-3.0, Monado-based OpenXR runtime) and [ALVR](https://github.com/alvr-org/ALVR) (MIT, SteamVR driver). No newer open-source Linux streamer was found.
- WiVRn is active, with a release every 2-3 months. ALVR has not had a stable release since v20.14.1 (2025-07-14).
- Neither project has forward error correction (source grep), a packet pacer, or congestion-driven bitrate control based on delay signals. WiVRn uses a fixed bitrate chosen on the client. ALVR has a heuristic adaptive mode.
- Both recover from loss by requesting an IDR frame, which adds bitrate when the link is already bad.
- The SteamVR path on Linux is fragile and only partly supported by Valve. The Monado path avoids Valve but ties the project to Monado internals that are not a stable API.
- Vulkan Video encode works on RADV (AMD) by default for recent hardware, is experimental on Intel (Alchemist only), and works on the NVIDIA proprietary driver.
- The most common complaints are tracking jitter, NVIDIA performance, encoder breakage on specific Mesa/driver combinations, setup friction (mDNS, firewall, sandboxes), and clients broken by headset firmware updates.

## 2. WiVRn

### Project

- C++, GPL-3.0-or-later (file headers), created 2022-09, last push 2026-11-19. [repository metadata](https://api.github.com/repos/WiVRn/WiVRn)
- Releases roughly every 2-3 months; latest is [v26.9](https://github.com/WiVRn/WiVRn/releases/tag/v26.9) (2026-09-12).
- Two main maintainers (Patrick Nicolas, Guillaume Meunier) and 2-4 active committers in the last 90 days. [contributor list](https://api.github.com/repos/WiVRn/WiVRn/contributors)
- [AGENTS.md](https://github.com/WiVRn/WiVRn/blob/master/AGENTS.md) forbids AI agents from opening PRs, filing issues or commenting.

### Architecture

- The server is a Monado-based OpenXR runtime with a pinned Monado commit ([monado-rev](https://github.com/WiVRn/WiVRn/blob/master/monado-rev)) and 13 local patches in `patches/monado` (section 8).
- It implements its own Monado `xrt_instance`. `create_system` builds a base system and attaches a WiVRn compositor built on Monado's `comp_base`, reusing Monado's `vk_bundle`. [target_instance_wivrn.cpp](https://raw.githubusercontent.com/WiVRn/WiVRn/master/server/target_instance_wivrn.cpp), [compositor.cpp](https://raw.githubusercontent.com/WiVRn/WiVRn/master/server/compositor/compositor.cpp)
- Process model: a long-lived `wivrn-server` handles D-Bus, Avahi and a TCP listener. On headset connect it forks a child that runs Monado's IPC server. [main.cpp](https://raw.githubusercontent.com/WiVRn/WiVRn/master/server/main.cpp)
- On connect it sets the active OpenXR and OpenVR runtime config and reverts it on disconnect. OpenVR games go through [xrizer](https://github.com/Supreeeme/xrizer) or OpenComposite. [docs/steamvr.md](https://github.com/WiVRn/WiVRn/blob/master/docs/steamvr.md)
- Protocol version is a compile-time hash of the packet types, so client and server must be the exact same build. [protocol_version.h](https://github.com/WiVRn/WiVRn/blob/master/common/protocol_version.h)
- Build: CMake for the server, Gradle for the APK. Optional Qt 6 dashboard.

### Video

- Encoders: `vulkan` (H.264, H.265, AV1; AV1 never auto-selected), `nvenc`, `vaapi` via ffmpeg, `x264`, `raw`. Default order is vulkan, nvenc, vaapi, x264. [configuration.md](https://github.com/WiVRn/WiVRn/blob/master/docs/configuration.md)
- 10-bit by default where codec, encoder and decoder support it.
- Each eye is a separate stream with its own encoder; alpha is a third stream at half resolution.
- The compositor hands a `vk::Image` and a semaphore straight to the encoder in the same process and `VkDevice`. The Vulkan encoder has a no-copy path (AMD) and a plane-copy path (NVIDIA). [video_encoder_vulkan.cpp](https://raw.githubusercontent.com/WiVRn/WiVRn/master/server/encoder/video_encoder_vulkan.cpp)
- NVENC path: Vulkan buffer exported as an opaque fd, imported into CUDA. CUDA forces the GPU into the P2 power state; the documented workaround is an NVIDIA application profile. [docs/nvenc.md](https://github.com/WiVRn/WiVRn/blob/master/docs/nvenc.md)
- Foveation is a server-side non-uniform warp before encode, undone on the client. Parameters travel with each frame. Eye-tracked and fixed modes exist. [wivrn_packets.h](https://github.com/WiVRn/WiVRn/blob/master/common/wivrn_packets.h)
- H.264 uses one slice per frame. `VK_KHR_video_encode_intra_refresh` is read but not used for recovery (source read).
- Bitrate is set on the client (default 50 Mbps); no automatic adaptation was found. Dynamic bitrate is open as [#540](https://github.com/WiVRn/WiVRn/issues/540); the maintainer found bandwidth estimation from frame reception times too noisy and notes that decode load cannot be measured from the server.
- A Pyrowave (near-lossless GPU codec) prototype was rejected: the headset GPU was too weak and transmit time outweighed encode savings. [#540](https://github.com/WiVRn/WiVRn/issues/540)

### Transport

- TCP plus UDP on port 9757, with a `tcp-only` option. mDNS discovery via Avahi. [README](https://github.com/WiVRn/WiVRn/blob/master/README.md)
- Video shards of at most 1400 bytes, tagged with stream, frame and shard index. The first shard carries pose, FOV, foveation and display time; the last carries encode and send timestamps.
- Per-frame client feedback with ten timestamps (encode, send, first/last packet received, decoder in/out, blit, display), used for IDR control and pacing.
- AES encryption after a PIN-based handshake. Exact cipher mode and key exchange are unverified.
- No FEC found (grep). Loss recovery is a three-state IDR handler: any lost frame triggers an IDR and frames are skipped until it arrives. [idr_handler.h](https://github.com/WiVRn/WiVRn/blob/master/server/encoder/idr_handler.h)
- No packet pacer found; sockets set IP_TOS and large buffers.
- Wired: native USB mode on Meta headsets without adb or developer mode (v26.9); `adb reverse` TCP for others.

### Latency, tracking, audio

- Clock sync via `timesync_query`/`timesync_response`. Server-side pose history with extrapolation to predicted display time. `app_pacer` predicts display time from feedback. [pose_list.cpp](https://github.com/WiVRn/WiVRn/blob/master/server/driver/pose_list.cpp)
- Client reprojection details unverified.
- Tracking coverage is broad: controllers, hands, eye gaze, face (Meta, HTC, Pico, Android), body, SlimeVR, Lighthouse via SteamVR, gamepad/keyboard/mouse forwarding.
- Audio: PipeWire virtual speaker and optional microphone, S16 format. No Opus references found; audio is likely uncompressed PCM (inference). [audio_pipewire.cpp](https://github.com/WiVRn/WiVRn/blob/master/server/audio/audio_pipewire.cpp)

### Headsets and packaging

- Supported: Quest 1/2/3/3S/Pro, Pico Neo 3 and Pico 4, Vive Focus 3 and XR Elite (both "laggy"), Samsung Galaxy XR. Not supported: Play for Dream ([#465](https://github.com/WiVRn/WiVRn/issues/465)).
- Steam Frame: CI builds a native ARM64 client in the Steam Linux Runtime 4 SDK container, which runs on the Frame as a non-Steam game (section 8); a Steam store release is planned ([#1216](https://github.com/WiVRn/WiVRn/issues/1216)). Jitter on some units ([#1173](https://github.com/WiVRn/WiVRn/issues/1173)).
- Linux client is debug-only, with no hardware decode or audio.
- Packages for Arch (AUR), Fedora, Gentoo, NixOS, Ubuntu PPA and Flathub. The Flatpak cannot use Lighthouse or `uinput` forwarding.
- Client from the Meta Store or as an APK.

## 3. ALVR

### Project

- Rust and C++, MIT. Last stable v20.14.1 (2025-07-14); master is `21.0.0-dev14` with nightlies. [repo](https://github.com/alvr-org/ALVR)
- The roadmap says "Due to the low development capacity, no ETA can be provided." Vulkan Video encoder rewrite is "blocked by adoption by AMD and Intel"; a Monado driver is "blocked on refactors". [Roadmap](https://github.com/alvr-org/ALVR/blob/master/wiki/Roadmap.md)
- Recent master work is a socket rewrite and wired-connection fixes.

### Architecture

- Cargo workspace. `server_core` (Rust) holds connection, bitrate, tracking and statistics, and exposes a C API. `server_openvr` is the SteamVR driver (Rust and C++).
- Linux capture: SteamVR's `vrcompositor` is wrapped and a Vulkan layer derived from Mesa's WSI layer adds a fake display and shares swapchain images. Its README admits hacks that make it "heavily dependent" on SteamVR. [vulkan_layer](https://github.com/alvr-org/ALVR/tree/master/alvr/vulkan_layer)
- Client: Rust core plus an OpenXR frontend using OpenGL ES ("todo: switch to vulkan" in source). Per-vendor OpenXR loader binaries for Quest 1, old Pico and YVR. [client_openxr](https://raw.githubusercontent.com/alvr-org/ALVR/master/alvr/client_openxr/src/lib.rs)
- egui dashboard; settings schema generates UI and C++ settings.

### Video and transport

- Linux encoders via ffmpeg: VAAPI, NVENC (Vulkan to CUDA copy), x264. No Vulkan Video encoder. [platform/linux](https://github.com/alvr-org/ALVR/tree/master/alvr/server_openvr/cpp/platform/linux)
- UDP or TCP, selectable. A multiplexed socket layer shards packets with a stream ID so small packets interleave with video shards. [sockets](https://github.com/alvr-org/ALVR/tree/master/alvr/sockets/src)
- No FEC found in settings or the sockets crate (not a full-repo grep, so unverified elsewhere).
- Adaptive bitrate estimates throughput from bytes, network latency and a saturation multiplier, with optional encoder/decoder/network latency limiters. It does not use congestion signals such as ECN. [bitrate.rs](https://github.com/alvr-org/ALVR/blob/master/alvr/server_core/src/bitrate.rs)
- Prediction: `steamvr_pipeline_frames` defaults to 2.1 in code, while its help text still says "The correct value should be 2 but 3 is default" and "cannot be reliably estimated automatically". [settings.rs](https://github.com/alvr-org/ALVR/blob/master/alvr/session/src/settings.rs)
- Foveated encoding with eye-tracked mode (30 ms gaze filter). Whether the Linux shader path works as documented is unverified.
- Sliced encoding listed as "Upcoming" since 2023; not implemented as far as verified.
- Audio via PipeWire; devices appear on connect and disappear on disconnect ([#2615](https://github.com/alvr-org/ALVR/issues/2615) open).
- Wired mode bundles its own adb and needs developer mode.

### Headsets

- Quest 1/2/3/3S/Pro, Pico Neo 3/4/4 Ultra, Play For Dream, Vive Focus 3/Vision/XR Elite, Apple Vision Pro (visionOS port), PhoneVR. Steam Frame requested ([#3411](https://github.com/alvr-org/ALVR/issues/3411)): the APK launches under Lepton, the Frame's Android compatibility layer, but renders nothing (section 8).

### Linux-specific problems

From [Linux-Troubleshooting.md](https://github.com/alvr-org/ALVR/blob/master/wiki/Linux-Troubleshooting.md) and open issues:

- SteamVR needs `vrmonitor.sh %command%`, otherwise a black screen.
- wlroots needs `QT_QPA_PLATFORM=xcb`; old GNOME needs `WAYLAND_DISPLAY=''`; KDE error 303 after X11 removal ([#3466](https://github.com/alvr-org/ALVR/issues/3466)).
- AMDVLK breaks SteamVR; hybrid GPU needs PRIME offload.
- VAAPI encoder missing on distros that ship Mesa without H.264/H.265; HEVC VAAPI corrupt on RDNA4 with Mesa 26.2 ([#3451](https://github.com/alvr-org/ALVR/issues/3451)); Intel Arc VAAPI not detected ([#3391](https://github.com/alvr-org/ALVR/issues/3391)).
- Auto-reconnect broken on nightly ([#3456](https://github.com/alvr-org/ALVR/issues/3456)), latency spikes ([#3326](https://github.com/alvr-org/ALVR/issues/3326)).

## 4. Linux VR stack

### Monado

- OpenXR-conformant runtime for Linux, Android and Windows. [monado.freedesktop.org](https://monado.freedesktop.org/)
- Latest release is 25.1.0, released 2025-12-09 ([GitLab releases API](https://gitlab.freedesktop.org/api/v4/projects/monado%2Fmonado/releases), [Collabora](https://www.collabora.com/news-and-blog/news-and-events/monado-25-1-0-enabling-tomorrows-openxr-experiences.html)). No 26.x release is listed.
- Used as a base by Android XR, NVIDIA CloudXR, Pico, Qualcomm and others. [GamingOnLinux](https://www.gamingonlinux.com/2026/03/monado-becomes-the-open-source-foundation-for-various-openxr-vr-vendors)
- `monado-service` runs drivers and the compositor; apps connect over IPC at `$XDG_RUNTIME_DIR/monado_comp_ipc`. [Collabora](https://www.collabora.com/news-and-blog/news-and-events/service-process-and-out-of-process-compositing-in-monado.html)
- `libmonado` is a "semi-stable" C control API with Rust bindings. Whether it can drive streaming-specific control is unverified. [monado.h](https://monado.pages.freedesktop.org/monado/monado_8h.html)
- `xrt_instance` and `comp_base` are internal interfaces with no stability promise; WiVRn pins a revision.
- Source files carry `SPDX-License-Identifier: BSL-1.0` (checked on `xrt_instance.h`).

### SteamVR on Linux

- Valve says SteamVR on desktop Linux "isn't fully supported at this time"; full Steam Frame adapter streaming is Windows only, though "many Linux configurations already support streaming to Steam Frame" through Steam Link. [Mixed](https://mixed-news.com/en/?p=35109) (secondary source)
- Valve said ALVR v20.14.1 "is not supportable on SteamVR's side" (2026-10-14). [Mixed](https://mixed-news.com/en/valve-alvr-current-point-release-not-supportable-steamvr/) (secondary)
- NVIDIA 580-series drivers break Steam Link VR (SteamVR error 405); a user suspects missing `VK_KHR_maintenance9`. [Mixed](https://mixed-news.com/en/valve-nvidia-580-driver-steam-link-vr-linux-vulkan-maintenance9/)
- SteamVR 2.17 improved wired Linux support and added initial USB streaming. [GamingOnLinux](https://www.gamingonlinux.com/2026/09/steamvr-2-17-arrives-ready-to-go-for-the-steam-frame/). SteamVR beta 2.19.1 runs under the Sniper runtime and supports OpenVR/OpenXR runtimes inside Flatpak and bubblewrap; the effect on third-party streamers is unverified. [GamingOnLinux](https://www.gamingonlinux.com/2026/11/steamvr-beta-2-19-1-is-a-big-upgrade-for-streaming-steam-link-and-linux/)
- The driver API (`IVRDriverDirectModeComponent_009`, `IVRVirtualDisplay_002`) is public in [openvr_driver.h](https://raw.githubusercontent.com/ValveSoftware/openvr/master/headers/openvr_driver.h) but binds to the closed `vrserver`.

### OpenVR translation

- [xrizer](https://github.com/Supreeeme/xrizer) (Rust, GPL-3.0): "currently immature" but releasing regularly; v0.6 fixes Half-Life: Alyx; overlays out of scope.
- [OpenComposite](https://gitlab.com/znixian/OpenOVR/-/raw/openxr/README.md) (C++, GPL-3.0): older and more mature; no Linux switcher; unimplemented interfaces crash. The Linux VR Adventures wiki (LVRA) notes it is no longer developed ([Envision docs](https://vronlinux.org/docs/fossvr/envision)).
- Both need the runtime JSON and `monado_comp_ipc` socket exposed to Steam's pressure-vessel (`PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES=1`, `PRESSURE_VESSEL_FILESYSTEMS_RW`).

### Proton

- `wineopenxr` bridges Windows OpenXR games. Proton Experimental (2026-10) added early 32-bit OpenXR with `PROTON_USE_WOW64=1`. [Mixed](https://mixed-news.com/en/proton-experimental-early-32-bit-openxr-support-wow64-flag/). Stable Proton status unverified.
- Proton older than 9 fails to initialize VR. [LVRA](https://vronlinux.org/docs/fossvr/wivrn/)

### Display path

- A pure streamer needs no physical display, so DRM lease and Wayland protocol support do not apply headless. NVIDIA proprietary has reported DRM-lease failures ([NVIDIA forum](https://forums.developer.nvidia.com/t/nvidia-proprietary-non-open-modules-completely-unable-to-acquire-a-drm-lease-on-any-display-server-all-known-nvidia-drivers-any-hardware/341244)).

### Other prior art

- [ElectricMaple](https://gamingonlinux.com/2024/06/electricmaple-joins-wivrn-and-alvr-in-giving-options-to-stream-vr-to-a-headset/) (Collabora/PlutoVR): Monado plus GStreamer remote rendering, aimed at vendors. 2026 status unverified.
- Envision orchestrates Monado and xrizer; LVRA now recommends WiVRn's own GUI for WiVRn.
- Virtual Desktop, Air Link, Quest Link and Pico Connect: Linux host support unverified, generally understood to be Windows-only.

## 5. Encode and transport state of the art

### Encoder backends

| Backend | State | Source |
|---|---|---|
| RADV Vulkan Video | H.264, H.265, AV1, intra refresh, quantization map, enabled by default when the VCN encode queue supports WRITE_MEMORY. Which VCN generations pass that test is unverified. H.264/H.265 depend on the distro's `-Dvideo-codecs` choice (default `all_free` excludes them). | [radv_video_enc.c](https://gitlab.freedesktop.org/mesa/mesa/-/raw/main/src/amd/vulkan/radv_video_enc.c), [meson.options](https://gitlab.freedesktop.org/mesa/mesa/-/raw/main/meson.options) |
| RADV extras | `VK_VALVE_video_encode_rgb_conversion` (RGB to YUV in the encoder); `quantization_map` only where the AVC `qp_map` cap is set. | [features.txt](https://gitlab.freedesktop.org/mesa/mesa/-/raw/main/docs/features.txt) |
| ANV Vulkan Video | Experimental (`ANV_DEBUG=video_encode`), Gen12.5/Alchemist only. H.265 10-bit and AV1 merged Aug 2026. | [anv_physical_device.c](https://gitlab.freedesktop.org/mesa/mesa/-/raw/main/src/intel/vulkan/anv_physical_device.c), [Phoronix](https://phoronix.com/news/Intel-DG2-Vulkan-Video-AV1) |
| NVIDIA Vulkan Video | H.264/H.265 since 535.43.22 beta (Dec 2023); AV1 fixes on Blackwell in 595.44.02 beta. First stable branch with AV1 encode unverified. | [Wccftech](https://wccftech.com/nvidia-first-to-offer-driver-support-new-vulkan-h-265-h-264-video-encode-extensions/), [Phoronix](https://phoronix.com/news/nvidia-595.44.02-linux-vulkan) |
| NVENC (CUDA) | Mature; WiVRn and ALVR both use it. P2 power-state issue under CUDA. | [docs/nvenc.md](https://github.com/WiVRn/WiVRn/blob/master/docs/nvenc.md) |
| VAAPI | radeonsi and iHD; fragile across distros and new hardware (see ALVR issues above). | |
| AMF on Linux | Exists via AMDGPU-PRO Vulkan; no evidence of a latency advantage. Unverified. | [Phoronix](https://www.phoronix.com/news/AMD-AMF-1.4.33) |
| ffmpeg Vulkan encoders | `h264_vulkan`, `hevc_vulkan`, `av1_vulkan` exist; minimal slice control; CBR handling unverified. | [libavcodec](https://github.com/FFmpeg/FFmpeg/tree/master/libavcodec) |

### Techniques

- Intra refresh: `VK_KHR_video_encode_intra_refresh` is exposed by RADV and ANV but unused by WiVRn. No data on quality at VR bitrates.
- Rate control: drivers expose CBR/VBR with quirks (WiVRn disables rate control when `maxBitrate == 0`). A small VBV of about one frame is the usual goal; WiVRn's VBV settings unverified.
- Slices: Vulkan Video accepts multiple slices per picture, but results return per frame, so early partial readback is unlikely without vendor support (unverified). Slice-level decode on Quest unverified.
- Foveation: warp-before-encode works with any encoder. QP maps are available only on RADV AVC where the cap is set; whether they beat warping is unverified.
- Per-eye streams vs side-by-side: no evidence found on which has lower latency.

### Transport

- Both projects use UDP with app-level sharding. WiVRn adds TCP for control.
- No FEC or packet pacer was found in either project (source grep; partial for ALVR, see section 3). Burst-sending a frame's shards likely hurts Wi-Fi queueing (inference).
- QUIC, WebRTC, SRT, RaptorQ vs Reed-Solomon, and Wi-Fi 6E/7 behavior were not researched and are unverified for this use.
- No measured end-to-end latency budget was found in either project's docs.

## 6. Client and headset landscape

### Client implementations

- WiVRn: C++, Vulkan. MediaCodec async decode to `AImageReader`, imported as `AHardwareBuffer` with `VkSamplerYcbcrConversion`, with a BT.709 full-range override because the driver ignores metadata. Codec preference AV1, H.265, H.264; software decoders rejected. The Qualcomm low-latency vendor key is commented out. [android_decoder.cpp](https://raw.githubusercontent.com/WiVRn/WiVRn/master/client/decoder/android/android_decoder.cpp)
- WiVRn uses the standard loader with `xrInitializeLoaderKHR` and requests only `XR_KHR_convert_timespec_time` as mandatory; everything else is optional. [application.cpp](https://raw.githubusercontent.com/WiVRn/WiVRn/master/client/application.cpp)
- WiVRn holds `WIFI_MODE_FULL_LOW_LATENCY` on API 29+.
- ALVR: Rust, GLES, per-vendor loaders, decoder vendor keys passed from server config.
- Neither client submits depth or `FB_space_warp`. ALVR's async space warp request ([#311](https://github.com/alvr-org/ALVR/issues/311)) is long-standing.
- Per-SoC MediaCodec decode latency and which devices honor `KEY_LOW_LATENCY` or the QTI vendor key: unverified, must be measured.

### Headsets

| Device | Notes |
|---|---|
| Quest 2/3/3S/Pro | Supported by both projects. Meta Store distribution. Firmware updates repeatedly break clients (WiVRn [#560](https://github.com/WiVRn/WiVRn/issues/560), [#826](https://github.com/WiVRn/WiVRn/issues/826)). |
| Pico 4 / 4 Ultra | Both projects; `BD_*` extensions. |
| Vive Focus 3 / XR Elite | "Laggy" on WiVRn. |
| Play For Dream | ALVR only. |
| Samsung Galaxy XR (Android XR) | WiVRn supported. Sideloading on by default ([UploadVR](https://uploadvr.com/samsung-galaxy-xr-has-easy-sideloading-and-open-bootloader)). OpenXR 1.1 with `FB_*`, `META_*` and `ANDROID_*` extensions; actual shipped set unverified, enumerate at runtime ([Android XR extensions](https://developer.android.com/develop/xr/openxr/extensions)). |
| Steam Frame | SteamOS on ARM64, Android apps via Valve's open-source Lepton. Streaming clients must run natively, because Lepton lacks a required OpenXR extension and hardware decoding (section 8). WiVRn runs a native ARM64 build under Steam Linux Runtime 4. |
| Apple Vision Pro | Not OpenXR; ALVR has a visionOS port. |

### Commercial competition

- Virtual Desktop (closed) added foveated streaming for eye-tracked headsets in v1.34.16. Linux host unverified, likely not.
- Steam Link VR on Steam Frame uses eye-tracked foveated streaming; Valve claims over 10x effective bandwidth improvement, with no independent measurement found. Linux hosts are partly supported. [PC Gamer](https://www.pcgamer.com/hardware/vr-hardware/foveated-streaming-genius-tech)

### Distribution

- Meta Horizon Store (both projects), APKs from GitHub for other vendors. Neither is on F-Droid. Quest sideloading needs developer mode; 2026 requirements unverified.

## 7. User pain points

Ranked by how often they appear in issues and docs, not by survey. Reddit and Discord could not be read.

1. **Tracking jitter and stutter.** WiVRn [#282](https://github.com/WiVRn/WiVRn/issues/282) (40 comments), [#234](https://github.com/WiVRn/WiVRn/issues/234) (21); ALVR refresh-rate microstutter [#2537](https://github.com/alvr-org/ALVR/issues/2537) (60 comments); ALVR prediction default that "cannot be reliably estimated".
2. **NVIDIA.** WiVRn's README says it "isn't properly optimized for NVIDIA GPUs due to the lack of developers with NVIDIA hardware"; [#873](https://github.com/WiVRn/WiVRn/issues/873) (16 comments); CUDA P2 power state; ALVR [#3393](https://github.com/alvr-org/ALVR/issues/3393).
3. **Encoder fragility.** Mesa/Flatpak mismatch artifacts (WiVRn [#846](https://github.com/WiVRn/WiVRn/issues/846)), RDNA4 HEVC VAAPI corruption, Intel Arc detection, distro codec builds.
4. **Bad Wi-Fi behavior.** Fixed bitrate, no FEC, IDR-on-loss; corrupted audio listed as a network symptom in WiVRn's README.
5. **Setup friction.** Avahi and firewall are WiVRn's top two troubleshooting items; SteamOS Avahi config ([#1001](https://github.com/WiVRn/WiVRn/issues/1001)); pressure-vessel variables missing from packages ([#1175](https://github.com/WiVRn/WiVRn/issues/1175)); ALVR's SteamVR launch-option workarounds.
6. **Version lockstep.** WiVRn requires identical client and server builds.
7. **Session stability.** Reconnect bugs on both (WiVRn [#741](https://github.com/WiVRn/WiVRn/issues/741), [#987](https://github.com/WiVRn/WiVRn/issues/987); ALVR [#3456](https://github.com/alvr-org/ALVR/issues/3456)).
8. **Audio devices.** ALVR devices vanish between connections ([#2615](https://github.com/alvr-org/ALVR/issues/2615)); both require manual device selection.
9. **Sandboxing.** Flatpak loses Lighthouse and `uinput`; Steam Flatpak needs overrides.
10. **Release cadence.** ALVR has 16+ months of work only on nightlies.
11. **New hardware.** Steam Frame and Play For Dream coverage gaps.

Community comparisons (unverified, secondary): WiVRn is described as easier and more Linux-native, ALVR as more mature with more options; one user found WiVRn sharper but more jittery ([pistack](https://www.pistack.xyz/posts/2026-06-06-self-hosted-vr-streaming-alvr-wivrn-wireless-pcvr/)). A GamingOnLinux commenter reported controllers cutting out in Half-Life: Alyx on WiVRn but not ALVR ([comments](https://www.gamingonlinux.com/2026/02/wireless-vr-streaming-levels-up-on-linux-with-the-latest-wivrn-release/page=1/)).

## 8. Target headsets and Rust tooling

### Steam Frame

- Snapdragon 8 Gen 3, 16 GB LPDDR5X, 2160x2160 LCD per eye, 72 to 120 Hz with 144 Hz experimental (sources disagree on the top end). Two eye-tracking cameras. Wi-Fi radio and dongle details unverified. Most specs come from secondary sources, since Valve's developer wiki blocks automated fetches.
- Valve recommends custom engines target Android 10 or Linux ARM64, and documents `XR_EXT_eye_gaze_interaction` and the `XR_FB_foveation*` / `XR_META_foveation_eye_tracked` extensions. The controllers emulate Oculus Touch by default; the name of the Frame controller profile extension is unverified. [Steamworks: custom engines](https://partner.steamgames.com/doc/steamhardware/steamframe/engines/custom)
- The Android route (Lepton) does not work for streaming clients: its OpenXR runtime lacks `XR_KHR_convert_timespec_time`, and it exposes only software decoders (`OMX.google.*`). ALVR's APK shows a blank screen there. [ALVR #3411](https://github.com/alvr-org/ALVR/issues/3411), [WiVRn #1114](https://github.com/WiVRn/WiVRn/issues/1114)
- WiVRn's native ARM64 client was merged on 2026-09-27 ([PR #1130](https://github.com/WiVRn/WiVRn/pull/1130)). It is built in CI in the Steam Linux Runtime 4 ARM64 SDK container, and run as a non-Steam game or through the runtime's `run` script. The SLR4 arm64 runtime ships only the shared OpenXR loader `libopenxr_loader.so.1` (1.1.47), with no static `libopenxr_loader.a`, and SteamOS outside the container has no loader. A Steam store release is pending ([#1216](https://github.com/WiVRn/WiVRn/issues/1216)).
- Decode: stateful V4L2 M2M on the `qcom-iris-decoder` device, capture buffers exported with `VIDIOC_EXPBUF` and imported into Vulkan as NV12 dmabufs ([v4l2_decoder.cpp](https://github.com/WiVRn/WiVRn/blob/master/client/decoder/v4l2/v4l2_decoder.cpp)). Vulkan Video decode is not exposed by Turnip on the Adreno 750, and FFmpeg's `v4l2m2m` has no zero-copy path there ([frameplayer](https://github.com/eepykith/frameplayer)). PR #1130 says the SteamOS kernel does not support 10-bit and AV1 decode. On SteamOS 0.5.10 (kernel 7.2.0) Iris decodes both ([results/ten-bit.md](results/ten-bit.md#steam-frame), [results/frame-av1.md](results/frame-av1.md)).
- Measured by the PR author: 52 to 53 ms motion-to-photon at 3360x3360 per eye, 70% foveation, H.265 8-bit, 80 Mbit/s. Jitter reports remain open ([#1173](https://github.com/WiVRn/WiVRn/issues/1173)).
- Valve's Steam Link streaming with its wireless adapter is fully supported on Windows only; some Linux setups work over Wi-Fi ([Mixed](https://mixed-news.com/en/?p=35109), secondary source quoting Valve).
- The Frame has no optical hand tracking, only controller finger curls (comment quoted in PR #1130).

### Quest 2

- 1832x1920 per eye, 60 to 120 Hz ([Meta specs](https://www.meta.com/quest/products/quest-2/tech-specs/)). AV1 is not hardware decoded on Quest 2 ([Meta](https://developers.meta.com/horizon/documentation/web/browser-video/)). H.264 and H.265 work in practice (both existing streamers use them); 10-bit is unverified.
- Horizon OS 2.13 is the final OS for Quest 2 and Quest Pro and rolls out January to March 2027. Quarterly security patches and critical bug fixes continue to the end of 2027, new app submissions close in December 2027, and Meta will not test new OS and SDK releases against these headsets ([UploadVR](https://uploadvr.com/meta-is-winding-down-quest-2-quest-pro-support-next-year)).

### Quest 3 and Quest 3S

- Quest 3: 2064x2208 per eye, 110° horizontal and 96° vertical field of view. Quest 3S: 1832x1920 per eye, 96° by 90°. Both use a Snapdragon XR2 Gen 2 with 8 GB of memory, run Android 14 and reach 120 Hz ([Meta, compare devices](https://developers.meta.com/horizon/essentials/compare-devices), updated 2026-10-23). The page gives only the highest refresh rate. A Quest 3 offered 72, 80, 90 and 120 Hz through `XR_FB_display_refresh_rate` ([results/quest3-probe.md](results/quest3-probe.md)).
- Both track the head and hands, with no eye tracking listed, and have colour stereo passthrough (same page).
- Passthrough extensions are offered only to apps whose manifest declares `com.oculus.feature.PASSTHROUGH` ([Meta, passthrough](https://developers.meta.com/horizon/documentation/native/android/mobile-passthrough/)). WiVRn and ALVR declare it with `required="false"` ([WiVRn manifest](https://github.com/WiVRn/WiVRn/blob/2529e0bfa0c71648e3d57b0fd3ac14652bade0d2/AndroidManifest.xml#L59-L61), [ALVR Cargo.toml](https://github.com/alvr-org/ALVR/blob/66ffca3685ebbd614c261a75bd834230e0160cb4/alvr/client_openxr/Cargo.toml#L114-L116)). On a Quest 3, the probe's manifest without it got no `XR_FB_passthrough` and only the opaque blend mode. With it, passthrough worked (same results doc).
- AV1 decoding "will work on Quest 3 and above only" ([Meta, media requirements](https://developers.meta.com/horizon/documentation/android-apps/media-requirements/)). The page does not say whether that includes the Quest 3S. It lists H.264 and H.265 without per-device detail. A Quest 3 lists hardware H.264, H.265 and AV1 decoders, each with a low-latency variant. It decoded H.264, H.265 8-bit and 10-bit, and AV1 test clips in hardware at about 4 ms per picture (same results doc).
- MediaCodec settings in the existing clients:
  - ALVR sets `operating-rate` to `i32::MAX`, `priority` to 0 and `vendor.qti-ext-dec-low-latency.enable` to 1, and leaves `low-latency` commented out ([settings.rs](https://github.com/alvr-org/ALVR/blob/66ffca3685ebbd614c261a75bd834230e0160cb4/alvr/session/src/settings.rs#L1878-L1886)).
  - WiVRn sets `operating-rate` to the frame rate and `priority` to 0, and leaves the Qualcomm key commented out ([android_decoder.cpp](https://github.com/WiVRn/WiVRn/blob/2529e0bfa0c71648e3d57b0fd3ac14652bade0d2/client/decoder/android/android_decoder.cpp#L139-L144)).
  - On a Quest 3, neither the low-latency components nor `low-latency` nor the Qualcomm key changed decode latency measurably. ALVR's set added about 1.4 ms (same results doc).

### Rust tooling

| Piece | State | Source |
|---|---|---|
| `openxr` crate | 0.22.0, September 2026 | [crates.io](https://crates.io/crates/openxr) |
| `ash` | Latest release 0.38.0 (April 2024, Vulkan 1.3.281) lacks AV1 encode and intra refresh; `master` is at 1.4.352 with both, unreleased | [crates.io](https://crates.io/crates/ash), [ash master](https://github.com/ash-rs/ash) |
| `vulkanalia` | 0.35.0, February 2026 | [crates.io](https://crates.io/crates/vulkanalia) |
| `ndk` | 0.9.0 (April 2024); MediaCodec, ImageReader and hardware buffers | [docs.rs](https://docs.rs/ndk/latest/ndk/media/media_codec/index.html) |
| `android-activity` | 0.6.1; ALVR pins `=0.6.0` because 0.6.1 causes freezes with a dependency | [ALVR Cargo.toml](https://github.com/alvr-org/ALVR/blob/master/alvr/client_openxr/Cargo.toml) |
| `cargo-apk` | Deprecated in favor of `xbuild`. 0.10.0 from nixpkgs still built the Quest 3 probe APK ([results/quest3-probe.md](results/quest3-probe.md)) | [docs.rs](https://docs.rs/crate/cargo-apk/latest) |
| `v4l2r` | 0.0.8, July 2026; not used, the V4L2 backend uses raw ioctls | [crates.io](https://crates.io/crates/v4l2r) |

- ALVR's Android decoder is pure Rust: `ndk::media::MediaCodec` into `ImageReader`, with `image.hardware_buffer()` passed to the renderer and no JNI ([android.rs](https://github.com/alvr-org/ALVR/blob/master/alvr/client_core/src/video_decoder/android.rs)).

### Monado from Rust

- Monado builds with CMake. A derived runtime adds Monado as a subdirectory and supplies a target with an `xrt_instance_create` implementation ([understanding targets](https://monado.pages.freedesktop.org/monado/understanding-targets.html)). There is no installed SDK or stable ABI.
- `xrt_instance` is a C struct with five function pointers and is effectively a per-process singleton ([xrt_instance.h](https://monado.pages.freedesktop.org/monado/xrt__instance_8h_source.html)). `static inline` wrappers can be bypassed by calling the function pointers, or wrapped with bindgen's `--wrap-static-fns` (use a recent bindgen).
- WiVRn fetches Monado at a pinned revision with `FetchContent`, applies 13 local patches ([patches/monado](https://github.com/WiVRn/WiVRn/tree/master/patches/monado)), and links `aux_*`, `base`, `comp_multi`, `comp_util`, `ipc_server` and `target_helpers`. It forks the Monado IPC server process after a headset connects (`start_server()` in [main.cpp](https://github.com/WiVRn/WiVRn/blob/master/server/main.cpp)).
- `comp_base` embeds Monado's `vk_bundle` (about 160 function pointers). WiVRn shares the queue lock between its own Vulkan code and the bundle ([wivrn_vk_bundle.h](https://github.com/WiVRn/WiVRn/blob/master/server/utils/wivrn_vk_bundle.h)). An uncommitted phase 0 experiment did the same from `ash` and created an H.265 encode session on Monado's device ([spikes/monado.md](spikes/monado.md)); it is not yet reproduced in committed code.
- No existing Rust project implements Monado's `xrt_*` interfaces. `libmonado-rs` only wraps the control API through `dlopen`.
- Corrosion 0.6.1 links a `cxx` static library into an executable that also links Monado's static libraries (`ipc_server`, `comp_null`, `base`, `target_helpers`); see [spikes/monado.md](spikes/monado.md).
- FEC: `reed-solomon-simd` 3.1 (GF(2^16), up to 65535 shards per block, MIT AND BSD-3-Clause) was chosen over `reed-solomon-erasure`, which is GF(2^8) with a 256-shard cap. Measured on a Ryzen 7 7800X3D at 1200-byte shards and 10% parity: encode 16 µs for 100 KB and 102 µs for 500 KB; decode with one lost data shard per block 169 µs and 494 µs.

## 9. Open research items

- `comp_base` stability across Monado pin bumps. Threading, swapchain fds and sync at the pinned revision are answered in [spikes/monado.md](spikes/monado.md).
- Cross-process timeline semaphore sharing on NVIDIA proprietary.
- WiVRn's crypto mode and key exchange.
- FEC benefit on Wi-Fi 6/6E/7; RaptorQ vs Reed-Solomon; QUIC/WebRTC fit.
- Per-SoC decode latency and low-latency key behavior.
- Current Quest developer-mode and store policy for streaming clients.
