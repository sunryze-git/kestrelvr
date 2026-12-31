# Changelog

User-visible changes to KestrelVR. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions are the year and month of the release, such as `26.11`, with a third number for a bugfix release in the same month.

## [Unreleased]

### Added

- Stop Server on the dashboard's Status page and `kestrel stop` stop the server, which keeps running after the dashboard closes.
- The dashboard's Apps page starts the PC's VR apps, adds others by command, and sets which start when a headset connects.
- The headset lists the PC's VR apps after it connects and starts the one you choose. The in-stream menu opens the same list.
- `kestrel apps` lists the PC's VR apps from Steam and the application menu, starts them, adds others by command, and chooses which start by themselves when a headset connects.
- A PC that the headset reaches over two networks, such as the router and the Steam Frame's own Wi-Fi, shows both links with their response times. Connect uses the fastest one, or the one you choose.

### Changed

- A headset waiting for the stream to resume checks idle decoders less often.
- Foveated video takes less GPU time and power to sharpen on the Steam Frame.
- Sharpening a passthrough frame takes less GPU time on the Steam Frame.
- The PC Flatpak asks for access to the host's Steam and application directories, and to start programs on the host, so that it can start VR apps.
- While the dashboard is open, a pairing request appears there without choosing Pair a Headset first.
- The headset tries for 30 s instead of 15 s to get a lost stream back.

### Removed

- The PC's `bitrate`, `foveation` and `ten-bit` settings. The bitrate adjusts itself, up to a limit you can change on the headset. Foveated encoding and 10-bit color are also set on the headset. The server ignores the old settings in saved configurations. Remove `kestrel config set` for them from startup scripts, and take them out of `services.kestrelvr.settings` on NixOS.

### Fixed

- Setting both error correction limits to the same value on the headset keeps that value when you connect to another PC.
- When you connect directly with `--openxr`, the PC gets the headset's field of view and eye separation when the runtime provides them.
- After a stall, the headset shows a stereo pair before the next frame pushes it out of the queue.
- On Steam Frame, changing the resolution of an AV1 stream no longer triggers an unnecessary keyframe request.
- Enlarging a picture no longer draws a dark line along its bottom edge when the decoder adds black padding.
- The headset keeps the passthrough mask out of the picture while reconnecting.
- A paired PC connects at a new address without pairing again, also when you type the address. The headset lists it once.
- A headset that gives up pairing disappears from the PC's requests at once. Its request stayed for up to 2 minutes.
- When pairing fails, the headset shows the reason the PC gave.
- Foveation no longer blurs the area you look at. The Strong and Light levels resampled it on eye sizes such as 2704x2704 on a Steam Frame at 125% and the Quest 3's 2064x2208.
- Apps get all ten SlimeVR tracker slots from the start of the session. Trackers that SlimeVR sends later work without a server restart.
- The session starts again after it was killed. It failed with `Address already in use` until someone deleted its socket.
- The PC Flatpak works with Steam games without launch options and connects to SlimeVR, and the Steam Frame Flatpak can load SteamVR.
- The headset reconnects by itself after KestrelVR restarts on the PC during a stream.
- With the PC's UDP port blocked, the headset stops connecting and names the port to allow, instead of connecting and losing the stream over and over.
- Disconnecting a headset on the PC while its link is lost keeps it disconnected. It came back by itself.
- The headset says why when the PC ends the stream. If the PC cannot encode one of the eyes, the stream ends with that reason instead of leaving the eye black.
- Long values on the dashboard's Status page wrap instead of squeezing the row's title, as Foveation did.

## [26.12] - 2026-12-20

### Added

- KestrelVR Dashboard starts the server when needed. Use Start Server to retry or run `kestrel start`.
- Experimental Flatpak builds for the PC dashboard and server together and the Steam Frame client.

- Foveated H.265 streams spend more of their bitrate where the eye looks, on GPUs with `VK_KHR_video_encode_quantization_map`. `kestrel-session --qp-ramp` sets how much, and 0 turns it off. AV1 streams do the same with `--av1-qp-ramp`, which is off unless set.
- The SlimeVR client starts automatically with the session. Remove `kestrel config set slimevr` from startup scripts. The server ignores the old setting in saved configurations. Apps see only the tracker roles SlimeVR exposes at session startup. If more roles become available, the dashboard and CLI prompt you to restart the server. The dashboard and `kestrel status` show the connection state and the number of active trackers.
- `kestrel doctor` checks for a SlimeVR server, and for the rewrite whether its driver setting is on.
- A NixOS module, `nixosModules.default`, with `services.kestrelvr` options. It adds the `kestrel-server` user unit, and can open the firewall, make KestrelVR the system's default OpenXR runtime and apply server settings.
- VR View: the session publishes one of the headset's eyes, the left unless the `view-eye` setting picks the right, as the PipeWire video source `kestrelvr.view`, 1920x1080 at up to 60 fps by default, for PipeWire clients such as OBS's "Video Capture Device (PipeWire)" source and GStreamer's `pipewiresrc`. The dashboard shows it on a VR View page and in a pop-out window that F11 makes fullscreen, for a screen recorder's window capture. `kestrel view snapshot PATH` saves one frame as a PNG. The eye changes at once, also while an app runs: `kestrel config set view-eye right`, or Left eye and Right eye on the VR View page.
- A Performance setting in the headset's Advanced settings asks the runtime for a CPU and GPU level through `XR_EXT_performance_settings`: Saver, Low, High or Boost. High is the default, as it is for apps that ask for none.
- Finger tracking from Steam Frame controllers. With the `finger-tracking` setting on, apps get hand tracking through `XR_EXT_hand_tracking`, with the hand joints the headset's runtime tracks from its controllers. Turn it on with `kestrel config set finger-tracking on` or the Finger Tracking switch on the dashboard. It takes effect at once, also while an app runs. OpenVR apps through stock xrizer, such as VRChat, then ignore controller gestures and show each hand turned about 24 degrees ([session.md](docs/session.md#hands)).

### Changed

- The dashboard combines pairing and devices in Headsets. Status shows live metrics and expandable stream details. Settings groups PC controls on one page, and VR View holds the eye selector.

- The OpenXR renderer submits eye draws asynchronously across `xrReleaseSwapchainImage` and `xrEndFrame`, overlapping GPU work with compositor submission and `xrWaitFrame`, and measures draw time with GPU timestamp queries.
- The headset draws each eye at the stream's eye resolution. An eye resolution above 100% was scaled down to the panel's size before the headset's lens correction.
- The headset enlarges the outer part of a foveated picture with a Catmull-Rom filter, which keeps edges sharper than the bilinear filter it used. It goes back to the bilinear filter while drawing does not fit the display's refresh interval.
- With the PC's `bitrate` setting on `auto`, a headset can choose up to 200 Mbit/s per eye. Streams still start at the default for their refresh rate.
- The server encodes one eye while the other eye's packets are still being sent. Paced sending throughput is 1.91x higher, and the audio resampler and SolarXR tracker encoding use less CPU.
- The headset and the Linux client find NAL units and convert decoded pictures faster, and draw each eye with a shader specialized for its settings. MediaCodec and V4L2 decoders are polled more often between frames.
- The server converts frames to the encoder's format up to 2.1x faster on the GPU and reads encoded bitstreams from cached memory, which lowers encode latency.
- On Linux and Android the transport sends and receives datagrams in batches and paces them with a 200 us timer. On loopback at 90 Hz, 500 KB frames are delivered in a median of 2.7 ms instead of 3.4 ms. A datagram that fails to send no longer drops the rest of its batch.
- Forward error correction and packet headers use less CPU and make no per-frame allocations on the encode and decode paths.

### Fixed

- A malformed H.265 sequence parameter set can no longer overflow the picture size calculation.
- Both eyes now present frames from the same server display time together, and decoder threads drain finished pictures while waiting for the next network frame, eliminating stereo eye desync.
- Apps draw the corners of each eye. Black wedges showed at the bottom corners on a Quest, most of all while turning the head.
- AV1 with Passthrough on now streams on GPUs whose AV1 encoder needs picture heights in multiples of more than 2. The eye's encoder failed to start there, and that eye showed nothing.
- The session's `foveation encodes each eye as` log line names the size the encoder gets.

## [26.11] - 2026-11-27

### Added

- `kestrel-server`, a user service that pairs headsets, keeps settings, advertises the PC over mDNS, makes KestrelVR the default OpenXR runtime and keeps the streaming session running while it runs, so OpenXR apps can start before a headset connects and keep running while headsets disconnect and reconnect. It serves all of this on a D-Bus API.
- The `kestrel` command line client and the `kestrel-dashboard` desktop app, with the same controls: session status and statistics, pairing, paired headsets, settings and runtime switching. `kestrel doctor` checks GPU encoding, the firewall, mDNS, PipeWire and the OpenXR and OpenVR runtimes.
- `kestrel-session`, an OpenXR runtime built on Monado that streams OpenXR apps, and OpenVR apps through xrizer, including Steam games inside pressure-vessel without launch options. It streams every layer apps submit, so overlays such as WayVR stream alone or over a game.
- H.265 and AV1 encoding with Vulkan Video on AMD GPUs with RADV, at 8 or 10 bits, with fixed or eye-tracked foveation.
- Wire protocol 1.8: pairing with a code, authentication and encryption, error correction, paced sending, adaptive bitrate and recovery from lost frames without a keyframe.
- The PC's audio on the headset, and the headset's microphone as a PipeWire source. Both PipeWire devices stay while headsets disconnect and reconnect.
- A Nix flake package for the PC side, and an archive of the Steam Frame client.
- The Steam Frame client: hardware decoding of H.265 and AV1, a lobby to find, pair with and connect to PCs and change stream settings, a menu during a stream, controllers with haptics, eye tracking for foveation, and passthrough for apps that blend their frames with the room.

[Unreleased]: https://github.com/sunryze-git/kestrelvr/compare/v26.12...HEAD
[26.12]: https://github.com/sunryze-git/kestrelvr/compare/v26.11...v26.12
[26.11]: https://github.com/sunryze-git/kestrelvr/releases/tag/v26.11
