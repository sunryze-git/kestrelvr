# KestrelVR architecture proposal

Status: draft for maintainer review. The decisions taken so far are listed in section 16. External facts and their sources are in [research.md](research.md). Numbers in this document are targets, not measurements, unless stated otherwise.

## Terms

| Term | Meaning |
|---|---|
| OpenXR, OpenVR | The open VR API standard, and Valve's older SteamVR API that many games still use |
| Monado | The open-source OpenXR runtime KestrelVR builds on; `xrt_instance` and `comp_base` are its internal extension points |
| xrizer, OpenComposite | Translators that run OpenVR games on an OpenXR runtime |
| Lepton | The Steam Frame's Android compatibility layer |
| Steam Linux Runtime 4 | Valve's container for building and running native Linux ARM64 apps on the Frame |
| IDR | A full keyframe the decoder can start from without earlier frames; large, so expensive on a lossy link |
| FEC | Forward error correction: extra packets that let the receiver rebuild lost ones without asking again |
| VBV | The encoder's rate buffer; a small one keeps each frame near the target size |
| P2 power state | A lower NVIDIA clock state that CUDA forces, which can cost GPU performance |
| `adb reverse` | Android debugging tool feature that tunnels a port over USB |
| MVP, phase 0 to 5 | The roadmap stages in section 14 |

## 1. Goals and non-goals

### Goals

1. Stream OpenXR applications (and OpenVR applications through xrizer or OpenComposite) from a Linux PC to a standalone headset over Wi-Fi, with stable frame pacing and low motion-to-photon latency.
2. Degrade gracefully on imperfect Wi-Fi: no multi-frame freezes or smearing from a single lost packet, and bitrate that follows the link.
3. Make latency observable: every frame carries per-stage timestamps, and the user and developers can see where time goes.
4. Install and connect without manual firewall, mDNS or sandbox debugging in the common case.
5. Support a GPU vendor only once real hardware is in the test loop. AMD is first. NVIDIA follows when hardware or a regular tester is available. Intel is best-effort until ANV ships Vulkan Video encode by default (research.md section 5).
6. Tolerate mismatched client and server versions within a major version.

### Non-goals

- Matching WiVRn's tracking breadth (face, body, Lighthouse, SlimeVR) in early phases. These can come later through the same input path.
- A SteamVR driver. SteamVR games are reached through OpenVR translation.
- Implementing an OpenXR runtime from scratch.
- Local tethered headsets (DRM lease, direct mode). KestrelVR runs headless.
- Windows or macOS servers.
- Desktop-in-VR and overlays of its own in early phases. WayVR runs on the session instead ([session.md](session.md#layers)).

## 2. Differences from WiVRn and ALVR

WiVRn is the more active of the two and uses the same runtime base this document recommends, so copying its feature list would not justify a new project. KestrelVR differs in the areas both existing projects leave open. Each row is tied to a pain point in research.md section 7.

| Area | WiVRn / ALVR today | KestrelVR | Pain point |
|---|---|---|---|
| Loss recovery | IDR on any loss, no FEC (source grep) | Per-frame FEC, then reference-frame recovery, IDR as last resort | Bad Wi-Fi behavior (4) |
| Bitrate | Fixed (WiVRn), latency heuristic (ALVR) | Delay-gradient congestion controller using per-packet timestamps, with a fixed-bitrate mode kept | Bad Wi-Fi (4), stutter (1) |
| Packet pacing | None found | Shards paced across a fraction of the frame interval | Stutter (1) |
| Audio | PCM (WiVRn, inference); devices vanish between sessions (ALVR) | Opus; PipeWire devices that persist while the server runs | Audio (8), bandwidth |
| Protocol | Exact-build lockstep (WiVRn) | Versioned, capability-negotiated, forward-compatible control messages | Version lockstep (6) |
| Monado coupling | Pinned fork with patches | Out-of-tree plugin against pinned upstream, patch count tracked and upstreamed | Maintenance cost |
| Observability | Per-frame timestamps (WiVRn), latency graph (ALVR) | Same timestamps, always on, exported as a timeline and used to tune prediction automatically | Stutter (1), "cannot be reliably estimated" |
| Setup | Avahi and firewall are top troubleshooting items | mDNS plus manual address and pairing-code fallback, `kestrel doctor` checks for firewall, codecs, ICDs, pressure-vessel variables | Setup friction (5) |
| NVIDIA | Acknowledged gap in WiVRn README | NVIDIA hardware or a regular tester before claiming support; release gate per vendor | NVIDIA (2) |
| Release cadence | ALVR: no stable release since July 2025 | Small, regular releases; see section 14 | Cadence (10) |

The transport work (FEC, pacing, congestion control) carries the most uncertainty. WiVRn's maintainer reported that bandwidth estimation from frame reception times was too noisy (WiVRn #540). KestrelVR's controller uses per-packet one-way delay variation instead, which is a different signal, but whether it is stable enough on Wi-Fi must be measured before it becomes the default. The fixed-bitrate mode stays as a fallback either way.

## 3. Component overview

```mermaid
flowchart LR
  subgraph PC["Linux PC"]
    App["OpenXR app<br/>(or OpenVR app + xrizer/OpenComposite)"]
    subgraph Session["kestrel-session process (per connection)"]
      Monado["Monado IPC server<br/>(upstream, pinned)"]
      Plugin["kestrel xrt_instance plugin<br/>(devices, compositor target)"]
      Comp["Compositor stage<br/>layer squash, foveation warp, RGB to YUV"]
      Enc["Encoder abstraction<br/>Vulkan Video / NVENC"]
      Core["Streaming core<br/>packetizer, FEC, pacer, congestion control,<br/>clock sync, pose prediction, telemetry"]
      Audio["Audio<br/>Opus encode/decode"]
    end
    Daemon["kestrel-server daemon<br/>discovery, pairing, config, runtime switching,<br/>app launching, PipeWire devices, CLI/D-Bus"]
    PW["PipeWire"]
  end
  subgraph HMD["Headset (Steam Frame: SteamOS ARM64; later headsets: Android)"]
    Net["Transport + FEC decode<br/>reassembly, feedback"]
    Dec["Hardware decode<br/>V4L2 (Frame) / MediaCodec (Android, later)"]
    Render["Vulkan renderer<br/>defoveation, projection layer"]
    XR["OpenXR runtime<br/>(vendor)"]
    Input["Tracking and input sampling"]
    AOut["Audio playback / mic"]
  end
  App -- "IPC (monado_comp_ipc)" --> Monado
  Monado --> Plugin --> Comp --> Enc --> Core
  Daemon -- "spawns, supervises" --> Session
  PW <--> Audio --> Core
  Core <-- "UDP media + control" --> Net
  Net --> Dec --> Render --> XR
  Input --> Net
  AOut <--> Net
  Plugin <-- "poses, input" --> Core
```

## 4. Integration with the Linux VR stack

### Decision

KestrelVR is a Monado-based OpenXR runtime. The server-side integration is a Monado `xrt_instance` implementation (the extension point WiVRn uses), built against a pinned upstream Monado revision. OpenVR applications run through xrizer or OpenComposite, configured via `openvrpaths.vrpath`.

### Rationale

- Monado is conformant and widely used as a base by vendors, so KestrelVR does not have to implement OpenXR coverage itself.
- It has no dependency on SteamVR, whose Linux support Valve itself calls incomplete, and whose third-party driver story is unsupported (research.md section 4).
- WiVRn proves the `xrt_instance` plus `comp_base` route works for streaming, including compositor and encoder sharing one `VkDevice`.
- Monado is BSL-1.0, which is compatible with GPL-3.0 (section 12).

### Monado coupling

- Build Monado as a CMake subproject at a pinned commit, with KestrelVR's instance, devices and compositor target in KestrelVR's own tree.
- Keep all Monado-facing code in one small layer (`server/monado/`). The streaming core has no Monado headers; it talks to the plugin through a narrow interface (submit frame, get predicted pose, push input, report timing).
- Keep local patches in `patches/monado/`, each listed with an upstream MR link. WiVRn carries 13 patches (research.md section 8), so expect a small patch set rather than none, and shrink it through upstreaming.
- Never track Monado `main`. Bump the pin deliberately, on a schedule (for example once per KestrelVR minor release) rather than ad hoc.

### Process model

Follow WiVRn's split of a daemon and a Monado process, because it keeps Monado's process-global state out of the daemon:

- `kestrel-server`: long-lived user service. Handles discovery, pairing, config and runtime switching, and exposes all of it on a D-Bus API. Holds no Vulkan device. It binds the listening socket and starts `kestrel-session` on it when it starts, before any headset connects ([server.md](server.md#sessions)). Pairing, settings, session status, mDNS discovery, OpenXR runtime switching and starting apps are done; the OpenVR runtime is not.
- `kestrel` (CLI) and `kestrel-dashboard` (desktop GUI) are both clients of that D-Bus API. They have the same capabilities, so anything the dashboard does can be scripted, and the dashboard can be closed without affecting a session.
- `kestrel-session`: the OpenXR runtime. It runs while the daemon runs, and headsets connect and disconnect under it, one at a time, so an app started before a headset connects streams once one does and keeps running while none is connected. It runs Monado's IPC server, the compositor stage, encoders, the streaming core and the PipeWire devices in one process, so the compositor to encoder hop shares one `VkDevice`. The app to compositor hop still crosses a process boundary (Monado IPC swapchains and sync primitives). Cross-process semaphore and sync-fd behavior on NVIDIA proprietary is unverified and is checked once NVIDIA hardware is available.

Monado creates its system once per process, with the HMD's eye size, blend modes, system name and vendor id. The session creates it from the last headset's display, which it saves in the key directory (security.md, "Keys on disk"), and keeps it for every headset that connects. A headset whose display differs streams at the session's eye size, and the daemon starts the session again once no app and no headset uses it, so the next connection gets the new display ([session.md](session.md#connections)). Settings the session reads at start restart it the same way. Settings for the stream apply from the next headset on, without a restart. While no headset is connected, apps stay focused, their frames are dropped and the head holds its last pose.

### Runtime selection

The user makes KestrelVR the default OpenXR runtime from the dashboard or with `kestrel runtime make-default`, and can return to the runtime it replaced ([server.md](server.md#runtime-switching)). It stays the default while no headset is connected, so an app started before a headset connects finds KestrelVR, and the session is already running for it. `openvrpaths.vrpath` is not switched yet ([server.md](server.md#not-done)). `kestrel doctor` and a `kestrel steam-launch-options` helper are to print the required `PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES=1` and filesystem exposure, since missing variables are a recurring packaging bug (WiVRn #1175). Neither does yet.

### Rejected alternatives

| Option | Why rejected |
|---|---|
| SteamVR driver (ALVR model) | Closed `vrserver`; Valve does not support third-party drivers on Linux; ALVR needs a Vulkan layer and stack-walking hacks; Valve's own Steam Link competes on the same path. |
| Own OpenXR runtime | Conformance, multi-client IPC and swapchain sharing are the bulk of Monado; no precedent; years of work before streaming quality can be addressed. |
| Monado plus optional SteamVR adapter | Doubles early work for a path with an unreliable future. Can be revisited if Valve publishes a supported driver story. |
| Fork WiVRn | Differentiation would become a patch set on someone else's moving tree, and WiVRn's `AGENTS.md` rules out contributing back with AI tooling. Both projects are GPL-3.0-or-later, so individual WiVRn files can still be reused where they fit (section 12). |

## 5. Server pipeline

### Capture

- The plugin's compositor receives committed layers from Monado. With a single projection layer, go directly to the foveation pass; otherwise squash layers first (WiVRn's fast path and fallback).
- Frame submission is synchronized with timeline semaphores (Vulkan 1.2 core).

### Compositor stage (one compute pass)

- Foveation warp: non-uniform resampling toward a center that follows the headset's gaze, or a fixed center without eye tracking, codec-independent. The warp parameters travel with each frame. Done in `kestrel-encode`'s conversion pass (protocol 1.6, [encode.md](encode.md#foveation)), with the gaze from protocol 1.7 ([session.md](session.md#foveation)), at a share of 0.75 by default ([results/frame-worn.md](results/frame-worn.md)). In H.265 the band's blocks are also coded 8 QP steps below rate control's QP, through `VK_KHR_video_encode_quantization_map` ([results/qp-ramp.md](results/qp-ramp.md)).
- Color conversion to YUV 4:2:0, BT.709 full range as in WiVRn. On AMD the result is written directly into the encoder's input planes. On NVIDIA and other drivers it goes to an intermediate image followed by a plane copy, as WiVRn does, and the copy is counted in the compositor budget (section 8). On RADV, evaluate `VK_VALVE_video_encode_rgb_conversion` to skip the compute conversion on GPUs whose encoder has AMD's format converter (EFC); it is exposed on the RX 9070 XT and needs the compositor's output image to be created with the video profile and encode-source usage.
- Output: one image array with left and right eye layers, double or triple buffered.

### Encode

- Encoder abstraction with backends ordered by preference:
  1. Vulkan Video (H.265 default; AV1 selectable). This is the only backend written, and it does not encode H.264. Cross-vendor, no ffmpeg or CUDA dependency, same `VkDevice` as the compositor.
  2. NVENC through CUDA interop, for NVIDIA drivers where Vulkan Video is broken or slower. Document the P2 power-state workaround.
  3. A software fallback (x264) for development and CI, behind a build feature. x264 is GPL-2.0-or-later and compatible with the project license; it stays off by default because it is too slow for users.
- VAAPI is deliberately not a target: it is the backend with the most distro-specific breakage in both projects (research.md section 7).
- One encoder session per eye, as WiVRn does, so the two eyes can use separate encode queues where hardware has them. Side-by-side remains an experiment, since no evidence favors either.
- Rate control: CBR with a VBV of about two frames where the driver supports it. On the RX 9070 XT two frames raised the lowest frame's VMAF with no longer send time. VBR stays off, since it doubled or tripled the p99 send time ([results/encoder-quality.md](results/encoder-quality.md)). Probe capabilities at startup and keep a quirk table (for example `maxBitrate == 0`). RADV pads every CBR picture with filler data; `kestrel-encode` drops it, so the bitrate is an upper bound ([encode.md](encode.md)).
- Reference-frame recovery after a lost frame (protocol 1.2): Vulkan Video has the application manage the decoded picture buffer, so the encoder references the last frame the client decoded, which the client names in its recovery request. On RADV the recovery frame is a P frame ([encode.md](encode.md)). The encoder sends an IDR when it no longer holds that frame or the client's decoder failed. Decoder behavior on each headset must be tested; the Frame's has not been.
- Intra refresh (`VK_KHR_video_encode_intra_refresh`, exposed by RADV and ANV) spreads a keyframe's cost over several frames. It is not used: the client shows no frame whose reference is missing, so a refresh cycle would freeze the eye for longer than one IDR ([encode.md](encode.md#not-implemented)).
- 10-bit H.265 where both sides support it, on by default. The session offers it when the GPU encodes Main 10 from P010 pictures, and a headset when its decoder decodes Main 10 and its renderer draws the result ([session.md](session.md#bit-depth)). On the RX 9070 XT it cost no encode time and cut banding in gradients ([results/ten-bit.md](results/ten-bit.md)).

### Packetize

- Each encoded frame is split into shards that fit a 1200-1400 byte payload (WiVRn uses 1400; the lower bound leaves room for the FEC and crypto headers on links with smaller MTU).
- Systematic Reed-Solomon FEC: k data shards plus m parity shards per FEC block. m is the fewest parity shards that keep the chance of losing more than m of the block's k+m shards below 10^-4, if each is lost independently at the share of datagrams the client reported lost over the last second, within a least and a most share of k. With bounds of 5% and 50%, a 58-shard block gets 3 parity shards with no loss and 5 at 1% loss, and an 84-shard block gets 15 at 5% loss. The session sets both bounds to 10% by default, and the headset can change them during a stream (protocol 1.4). With a fixed bitrate, adaptive parity raised parity on loss from a full queue, which added load and kept the queue full ([results/phase2-transport.md](results/phase2-transport.md)). With adaptive bitrate a 50% bound cut corrupted refreshes on the harness's random loss profiles, but on the 2 ms queue it settled in 2 of 6 runs at about 6% loss and parity 0.22 to 0.26: the extra parity overflowed the queue, and the loss stayed under the 10% at which the controller cuts the rate ([results/phase2-adaptive-bitrate.md](results/phase2-adaptive-bitrate.md)). If any k of a block's k+m shards arrive, the block decodes without a round trip. The codec is `reed-solomon-simd` (GF(2^16)), which allows up to 65535 shards per block, so most frames fit in one or two blocks; a block index in the shard header covers the rest. The codec needs an even shard payload, which 1200 and 1400 are. If RaptorQ is chosen instead, the guarantee becomes "k plus a small overhead", not exactly k.
- The pacer spreads a frame's shards over a configurable fraction of the frame interval instead of bursting them, which should reduce Wi-Fi queue buildup. The session spreads a frame over a quarter of the interval by default. On the loopback harness this let frames at 50 Mbit/s per eye through a 50 KB queue that dropped every unpaced frame, for 2.1 ms more from commit to decode at p50 ([results/phase2-transport.md](results/phase2-transport.md)). Its effect on Wi-Fi has not been measured.

## 6. Transport protocol

### Channels

- One UDP socket for media, input, audio and feedback, multiplexed by stream ID (similar to ALVR's sharded multiplexing, so small input and audio packets are not stuck behind a large video frame).
- One TCP connection for control: handshake, capability negotiation, settings, and anything that needs reliable ordered delivery.
- Wired mode over `adb reverse` gets a TCP-only mode where media frames are written whole with no FEC. Native USB without developer mode (as WiVRn v26.9 does on Meta headsets) is a later item; its mechanism was not researched.

QUIC was considered for control and for datagram media. It was not chosen for the MVP because its congestion control and loss recovery would have to be overridden for media, and its fit for VR was not researched. It remains an option for the control channel.

### Discovery and pairing

- Advertise over mDNS (`_kestrelvr._udp`, [protocol.md](protocol.md) section 10) when the user turns it on, but never require it. The advertisement carries a fingerprint of the PC's key, so a headset finds its stored key after the PC's address changes.
- Baseline (phase 1): manual host entry on the headset. The headset shows a short pairing code and the user enters it on the PC (`kestrel pair`, [server.md](server.md#pairing)), so no headset camera access is needed.
- A QR code shown by the server is a later convenience. It needs per-vendor camera or passthrough access on the headset (on Quest this is a vendor permission, not OpenXR), so it is gated per headset.
- Paired devices store each other's public keys and reconnect without prompts.
- Crypto (protocol 1.0, designed in [protocol.md](protocol.md) section 9, threat model in [security.md](security.md)): the headset generates a six-digit code and the first contact runs CPace over it, which allows no offline guessing. Each side then swaps its long-term X25519 key, sealed under the CPace output. Later sessions authenticate with a Noise IK handshake over the stored keys. Control frames and UDP datagrams are ChaCha20-Poly1305 with a nonce from a per-direction counter, separate keys per direction, and a replay window on datagrams.

### Versioning

- The handshake carries a protocol major and minor version plus a capability set (codecs, FEC schemes, tracking features).
- Same major version: connect and use the intersection of capabilities. Different major version: refuse with a clear message on both sides naming the versions and where to update.
- Control messages are sets of tagged, length-prefixed fields with field-level evolution: unknown fields are skipped, fields added within a major version are optional, and tags are never reused. This is the same record format as input packets, so the protocol has one record decoder. Protocol Buffers was not used because `prost` needs `protoc` at build time, which would break plain `cargo test`.
- Media shards use a fixed little-endian binary header with a version byte. Minor versions may only append fields after a header-length byte, which older peers skip. Any other change is a major bump.
- Input packets carry tagged, length-prefixed records (TLV). Unknown tags are skipped, so new tracking types (hands, eyes, face, body) can be added within a major version.

### Media shard header

| Field | Size | Purpose |
|---|---|---|
| version, header length, stream id | 1 + 1 + 1 B | demultiplexing, forward-compatible extension |
| packet counter | 8 B | loss detection, AEAD nonce, replay window, congestion feedback |
| frame index | 4 B | reassembly |
| FEC block index, shard index, data count k, parity count m | 1 + 2 + 2 + 2 B | FEC |
| send timestamp | 4 B (µs, wrapping) | one-way delay variation |

Every frame payload starts with a 7-byte prefix (frame length, FEC block count, metadata length) and per-frame metadata (predicted display time, render pose, FOV, keyframe flag, the frame it references), all in the first data shard of block 0, which FEC protects like any other. The block count tells the receiver when a frame is complete. Byte layouts for every message are in [protocol.md](protocol.md).

### Feedback and congestion control

- The client returns, at least once per frame: highest received sequence, a loss bitmap, receive timestamps for a sample of packets (every fourth media datagram), the per-frame stage timestamps (received, decode start/end, composited, displayed), modelled on WiVRn's ten-timestamp feedback, and the display timing of each frame it composes (predicted display time, period and latch time).
- The server runs a delay-gradient controller after GCC ([draft-ietf-rmcat-gcc-02](https://datatracker.ietf.org/doc/html/draft-ietf-rmcat-gcc-02)). It groups the sampled datagrams by 5 ms of send time and fits a line to the smoothed change in one-way delay from group to group, as WebRTC's trendline estimator does. When the line rises past an adaptive threshold, the send rate drops to 85% of the rate the client received, at most once per 200 ms. While the delay is flat the rate grows by 8% a second, to at most 1.5 times the received rate. Two more signals lower it: a one-way delay that stays more than 10 ms above the least of the last 10 s for 70 ms and is not falling, because a queue that filled faster than the line could show stays full at a flat delay, and loss above 10%. Wi-Fi delays single groups by tens of milliseconds and then delivers the rest at once, which the 70 ms leave out. When the app gives the server less to send than the rate allows, as `hello_xr` does, the received rate shows only what was sent, so it is scaled up by the share of the rate the server used before the cut and the growth limit apply. Keyframes and recovery frames are left out of the gradient, with the group after them, since the queue they build says nothing about the path.
- Each eye's encoder bitrate is half the send rate less headers and parity, between a least bitrate and the bitrate in `Settings`, and the encoder takes a new bitrate without a keyframe ([encode.md](encode.md)). The headset can raise the bitrate in `Settings` to the PC's `bitrate` setting, or to 200 Mbit/s per eye where that is `auto` ([session.md](session.md#settings-from-the-headset)).
- The server paces the compositor to the display timing, so both eyes are decoded before the latch they are meant for ([session.md](session.md#pacing)).
- Decode time reported by the client is to be a separate limiter, since the server cannot otherwise see decoder load (the problem WiVRn's maintainer raised in #540). It is not implemented.
- Adaptive bitrate is the session's default; `--bitrate-mode fixed` keeps each eye at the bitrate in `Settings` ([session.md](session.md)). On the loopback harness's 100 Mbit/s bottleneck, which the fixed 50 Mbit/s per eye overloads, it cut corrupted refreshes from 80.4 to 1.8%, and on the other profiles it stayed within the ranges of a fixed bitrate. On the Frame's Wi-Fi, which carried the full rate, the controller cut the rate 0 to 2 times a minute, against 5 to 12 before the queue signal waited for 70 ms, and with `hello_xr`'s own frames the encoder stayed at 50 Mbit/s per eye apart from a 5 to 10 s dip after a cut ([results/phase2-adaptive-bitrate.md](results/phase2-adaptive-bitrate.md)).

### Session lifecycle

Reconnect and session stability problems are among the top complaints for both existing projects (research.md section 7), so this is designed in from phase 1.

- Keepalives on both channels. The control channel uses a heartbeat with a short timeout (target 2 s). Media silence beyond the timeout marks the link as lost without tearing down the session.
- A lost link keeps the headset's connection for a grace period (30 s). The client reconnects with a fast handshake using the stored keys and resumes the same connection. The server sends an IDR on resume.
- A server that stops says so, and the client keeps trying for the same 30 s. A restarted server starts a new session with it.
- A connection counts as established only once datagrams have passed in both directions. If they do not on the first connection, the client names the blocked UDP port ([protocol.md](protocol.md) section 4.8).
- Headset sleep and wake, Wi-Fi drops and IP address changes all go through the same resume path. After the grace period the connection ends and `kestrel-session` waits for the next headset. The OpenXR apps keep running through all of it.
- The loopback harness includes link-drop, sleep and address-change scenarios as regression tests.

### Clock sync

NTP-style query/response over UDP, filtered (minimum-RTT sample over a window), mapping headset `XrTime` to server monotonic time. Used for prediction and for the latency timeline.

## 7. Client design

One Rust client, built for the Steam Frame. Platform differences sit behind traits so that Android headsets can follow; everything else is shared.

|  | Steam Frame |
|---|---|
| OS and packaging | SteamOS, native Linux ARM64 binary built in the Steam Linux Runtime 4 ARM64 SDK, run as a non-Steam game |
| OpenXR loader | SLR4 arm64 ships only the shared `libopenxr_loader.so.1` (1.1.47), so load it at run time (`openxr` crate `loaded` feature) or build the loader, as WiVRn does ([PR #1130](https://github.com/WiVRn/WiVRn/pull/1130)). It works only inside SLR4; the probe finds SteamVR's runtime there without `PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES` |
| Decode | Stateful V4L2 M2M (`qcom-iris-decoder`), `VIDIOC_EXPBUF` to dmabuf, imported into Vulkan as NV12 (WiVRn's path). Built and run on a Frame: 1.2 ms median per eye at 1728x1728, and Turnip samples the imported dmabufs the same as a CPU copy ([results](results/frame-client.md)) |
| Codecs | H.264, H.265 8-bit decoded and verified (H.265). The decoder on SteamOS 0.5.10 (kernel 7.2.0) also lists VP9, AV1 and P010 and Q10C output ([results](results/frame-probe.md)). It decodes AV1 8-bit and 10-bit, the latter into P010, matching libdav1d, with a workaround for a corrupt first keyframe; the client offers both where the decoder takes them ([results](results/frame-av1.md)). The client offers H.265 10-bit where `V4L2_CID_MPEG_VIDEO_HEVC_PROFILE` lists Main 10, CAPTURE offers P010 and Turnip imports linear P010 dmabufs. On a Frame it decoded and drew Main 10 in tests and decoded a 10-bit stream, which looked good to a wearer ([results](results/ten-bit.md#steam-frame), [worn run](results/frame-worn.md)) |
| Display | 2160x2160 per eye, 72 to 120 Hz, 144 Hz experimental. SteamVR 2.19.4 recommends 1728x1728 per eye. The client reads the panel's 2160x2160 from DRM and streams at a share of it, 100% by default ([client.md](client.md#eye-size)). It sets the refresh rate per app in its own settings, lists only the rate it displays at, and refused a request for another ([frame.md](frame.md#steamvr-settings-per-binary-name)). The session streams at the headset's display rate and follows it when it changes (protocol 1.5, [session.md](session.md#display-rate)) |
| Eye tracking | `XR_EXT_eye_gaze_interaction`, `XR_META_foveation_eye_tracked` and `XR_FB_foveation` are present. The client reads the gaze through `XR_EXT_eye_gaze_interaction` and sends it for foveation (protocol 1.7, [client.md](client.md#openxr)); not yet run on the Frame |
| Hands | `XR_EXT_hand_tracking` and `XR_EXT_hand_tracking_data_source` are present. Controller hand tracking only (WiVRn #1130): the data source is always `CONTROLLER`, with the wrist at a fixed pose in the grip ([results](results/frame-hand-tracking.md)). The client sends the 26 joints of each hand in the grip's space (protocol 1.10, [client.md](client.md#openxr)), and the session gives them to apps on the predicted grip, moved to the Touch grip apps see ([session.md](session.md#hands)). VRChat posed the hands from them on a worn Frame ([results](results/frame-hand-tracking.md#in-vrchat)) |
| Status | New platform, active development |

The Quest 2 joins with the other Android headsets in phase 4. Its differences from the Frame:

- Horizon OS (Android), packaged as an APK with NativeActivity via `android-activity`. Khronos OpenXR loader with `XR_KHR_loader_init_android`.
- Decode through `ndk::media::MediaCodec` to `ImageReader` to `AHardwareBuffer`, imported into Vulkan (ALVR's Rust path, no JNI). H.264 and H.265; no AV1 hardware decode (Meta); 10-bit unverified.
- Decoder setup probes `FEATURE_LowLatency`, `KEY_LOW_LATENCY` and the Qualcomm vendor key, logs which were accepted, and reports measured decode time in feedback. Hold `WIFI_MODE_FULL_LOW_LATENCY` on API 29 and later.
- 1832x1920 per eye, 60 to 120 Hz. No eye tracking; optical hand tracking later.
- Final OS 2.13 in early 2027, critical fixes until the end of 2027.

The Quest 3 and Quest 3S use the same Android client, planned in [quest.md](quest.md). Their differences from the Quest 2 ([research.md](research.md#quest-3-and-quest-3s)):

- Quest 3: 2064x2208 per eye. Quest 3S: 1832x1920 per eye, as on the Quest 2. Both reach 120 Hz.
- Snapdragon XR2 Gen 2 and Android 14.
- AV1 hardware decode on the Quest 3. The server encodes AV1 where the GPU does ([encode.md](encode.md#av1)).
- Colour passthrough through `XR_FB_passthrough`. The runtime offers it only when the manifest declares `com.oculus.feature.PASSTHROUGH`. No eye tracking.

Measured on a Quest 3 ([results/quest3-probe.md](results/quest3-probe.md)):

- The runtime recommends 1680x1760 per eye and offers 72, 80, 90 and 120 Hz. It picks the starting rate itself. In both probe runs it switched from 90 to 72 Hz 25 to 27 ms after FOCUSED without a request. The stream follows the headset's rate (protocol 1.5, [session.md](session.md#display-rate)), so a rate the user chooses has to be requested through `XR_FB_display_refresh_rate` once the session is focused. Requests took effect within about 40 ms.
- Two decoders at 2064x2208 and 120 fps fall behind. The runtime's 1680x1760 is therefore the eye size base ([client.md](client.md#eye-size)), not the panel's native size.
- A Vulkan 1.3 instance and device with the renderer's features work through `XR_KHR_vulkan_enable2`, although the runtime reports 1.2.0 as its highest tested version.
- `XrTime` equals `CLOCK_MONOTONIC` in nanoseconds.
- The Touch Plus controllers bind through `oculus/touch_controller`, and haptics arrive.
- MediaCodec output imports into Vulkan through an external format, 0x1fa for 8-bit and 0x28e for 10-bit. This works for H.264, H.265 8-bit and 10-bit, and AV1. The renderer therefore needs a YCbCr conversion built from the external format, with the range set to full.
- Decode takes about 4 ms per picture at 1680x1760 and holds no frames, with or without the low-latency component and keys. Two decoders keep up at 120 fps at that size. At 2064x2208 and 120 fps, 7 to 12% of pictures took longer than a frame interval.
- `mdns-sd` finds the PC without a Wi-Fi multicast lock while the app is in the foreground.

Shared design:

- `kestrel-client-core` runs the client loop, feeds the decoders and reports frame timing. `kestrel-client-xr` owns the OpenXR session, tracking and Vulkan renderer. `kestrel-client-lobby` drives the egui screens and connections through both crates. `kestrel-decode` defines a `Decoder` trait with `mediacodec`, `v4l2` and `ffmpeg` (desktop development) backends behind cargo features; `mediacodec` is for the Android headsets. Thin binary crates per platform (`kestrel-client-linux`, `kestrel-client-android`) only wire them together.
- Vulkan only. Decoded frames are imported as external memory and sampled with `VkSamplerYcbcrConversion`, as WiVRn does on both platforms.
- In the headset the client starts in the lobby, an egui panel shown as an OpenXR quad layer, where the user picks, pairs with and connects to a PC ([lobby.md](lobby.md)). Given the PC's address on the command line it connects at once and prints the pairing code to standard output.
- Required OpenXR extensions are checked at instance creation, and a missing one fails with a clear message naming it. Optional extensions are enabled only when the runtime reports them.
- The Frame's Android runtime (Lepton) is not used. It lacks `XR_KHR_convert_timespec_time`, which is why ALVR's client shows a blank screen there, and it exposes only software decoders.
- Decoded frames wait in a short queue per eye until their display time, and the render loop presents the newest one that is due ([client.md](client.md#core-loop)).
- Rendering: defoveation pass into the swapchain, submitted as a projection layer carrying the pose the frame was rendered with, so the headset runtime reprojects to the latest pose. The defoveation is the fragment shader that samples the decoded picture, with a Catmull-Rom filter where the picture is enlarged ([client.md](client.md#foveation), [results/reconstruction.md](results/reconstruction.md)).
- Depth submission and `FB_space_warp` / `EXT_frame_synthesis` are later research items: they need depth and motion vectors from the server, which neither existing project sends.
- The same `kestrel-client-linux` binary runs on an x86_64 desktop with the `ffmpeg` backend (software decode; VAAPI later) for development and CI without a headset. The Frame build is that binary cross-compiled for ARM64 with the `v4l2` backend instead. On a Frame it decodes both eyes at 1.2 ms median. SteamVR kept the session `SYNCHRONIZED` and asked for no frames for the first 202 s of one run, then rendered, and the client ended frames with a projection layer for the rest of a 30-minute run ([results/phase1-frame.md](results/phase1-frame.md)). What the display showed was not checked.
- `kestrel-probe` reports the OpenXR runtime, extensions, views, blend modes and refresh rates, Vulkan external-memory and video-decode support, and V4L2 decoder formats. Running it on each headset replaces the unverified rows in the table above; see [frame.md](frame.md) for the Frame and [results/frame-probe.md](results/frame-probe.md) for its report.

## 8. Latency budget

Targets at 90 Hz (11.1 ms frame). These are planning targets based on rules of thumb from research.md section 5, not measurements. The first job of the MVP telemetry is to replace this column with measured values.

| Stage | Target | Notes |
|---|---|---|
| Tracking sample to server | 2-5 ms | UDP uplink, sent as soon as sampled |
| Wait for frame start and app render | about 11 ms | One frame; app-dependent |
| Compositor stage (squash, warp, YUV) | under 1 ms | One compute pass, plus a plane copy on non-AMD paths |
| Encode (per eye, in parallel) | 2-5 ms | Measured 1.5 ms GPU time at 1832x1920 and 1.9 ms at 2160x2160 on an RX 9070 XT ([encode.md](encode.md)) |
| Packetize, FEC, pacing | under 1 ms, plus pacing spread | Pacing overlaps network time |
| Network | 2-6 ms | Wi-Fi 6, good conditions |
| Reassembly and FEC decode | under 1 ms | |
| Decode | 3-8 ms | Per-SoC, must be measured |
| Client composite and scanout | about 1 frame | Runtime reprojection happens here |
| **Pose used for render to photons** | **about 30-45 ms** | Sum of the rows below the uplink row, before pacing spread and jitter. Rotational error is hidden by headset reprojection; prediction covers the rest |

Pose prediction targets the predicted display time computed from measured stage latencies, not a fixed frame count. The pacer measures commit to the later eye's decode end and commits that long, plus a 1 ms margin, before the client's latch. This addresses ALVR's admission that the pipeline depth "cannot be reliably estimated automatically".

## 9. Tracking and input

- MVP: head pose, two controllers (Oculus Touch profile, which the Frame controllers also emulate by default), buttons, axes and haptics.
- Samples are timestamped in headset time, converted with the clock sync, and stored in a pose history on the server. The plugin answers Monado's pose queries by extrapolating to the requested time, with a cap on extrapolation distance.
- Prediction tuning is automatic from telemetry, with a manual override.
- Hand joints from controllers that track the fingers: the 26 joints of `XR_EXT_hand_tracking` per hand in the grip's space, which the session gives apps with the `CONTROLLER` data source (protocol 1.10, [session.md](session.md#hands)). Behind the `finger-tracking` setting, off by default.
- Later, in order: optical hand tracking (`XR_EXT_hand_tracking`, `XR_EXT_hand_interaction`), eye gaze (`XR_EXT_eye_gaze_interaction`, used for foveation and forwarded to apps), then face and body through the same input path.
- SlimeVR full-body trackers come from the SlimeVR server on the PC over SolarXR, as Monado devices in the session ([slimevr.md](slimevr.md)).

## 10. Audio

- `kestrel-session` creates a PipeWire sink ("KestrelVR headset") and source ("KestrelVR headset microphone") when it starts and removes them when it ends. The session outlives each headset's connection, so the devices stay through reconnects (ALVR #2615) and while no headset is connected. They stay in the session rather than the daemon because the session encodes and plays their samples. A setting that makes them the defaults on connect and restores the previous defaults on disconnect is not done.
- The microphone is opt-in: the headset records only while the user has turned it on on the PC, because it picks up the room and apps on the PC can record the source without asking ([audio.md](audio.md#microphone)).
- Opus at 48 kHz stereo, 10 ms frames, low-delay mode, in both directions. This cuts bandwidth compared to PCM and gives loss concealment.
- The client keeps a small jitter buffer and drifts playback rate slightly to track the server clock rather than dropping or repeating whole frames.

## 11. Language, code standards and contributions

### Language per component

Rust is the default. A part is written in C++ only when C++ is clearly the better fit, usually because it lives inside a C or C++ codebase whose internals it must track. Each such part is listed here with its reason.

- **Monado integration layer: C++.** The `xrt_instance` implementation, devices, the compositor target built on `comp_base`, the IPC server launch and the session `main` are C++. Reasons:
  - They compile against Monado's internal headers, which have no stable API and change with every pin bump. Inline helpers, macros and embedded structs such as `vk_bundle` (about 160 function pointers) are native to C and C++ and awkward through `bindgen`.
  - WiVRn's equivalent layer is C++ under the same license as KestrelVR, so its proven code can be reused (section 12).
  - The layer is kept thin: it translates between Monado and the Rust core and holds no streaming policy.
- **Everything else on the server: Rust.** Transport, FEC, congestion control, clock sync, pose prediction, telemetry, protocol, audio, encoder control, the daemon and the CLI. Network parsing is the main attack surface, and memory safety there is worth the boundary.
- **Boundary:** the `cxx` crate generates a typed, checked bridge between the C++ layer and the Rust core. The bridge stays narrow: submit frame, get predicted pose, push input, report timing.
- **Compositor stage and encoding:** in Rust with `ash` on the session's `VkDevice`, taking Monado's queue mutex for every submission to its queue. The Rust core creates the Vulkan 1.3 instance and device, with an encode queue per eye where the hardware has two, and the C++ layer passes them to Monado with `vk_init_from_given`, as WiVRn does ([session.md](session.md)). `kestrel-encode` implements the conversion and H.265 encoding behind a caller-supplied queue lock ([encode.md](encode.md)). The compute pass of section 5 is not written yet.
- **Client: Rust.** For the Android headsets of phase 4, ALVR shows that MediaCodec decoding works in pure Rust. The non-Rust pieces there are the Android manifest and the Khronos OpenXR loader for Android. On a Quest 3, cargo-apk packaged both without Gradle ([results/quest3-probe.md](results/quest3-probe.md)).
- **Build:** the `kestrel-session` binary has a CMake top level that builds the pinned Monado and the C++ layer and links the Rust core through Corrosion. Every other crate builds with plain Cargo. `cargo xtask` wraps multi-step jobs (the Frame cross-build in the Steam Runtime container, the loopback harness and the Quest APK).

### Crate layout

The layout below is the plan. `kestrel-telemetry` and `patches/monado/` do not exist yet; stage telemetry lives in `kestrel-session`.

```
crates/
  kestrel-proto        wire types, versioning, (de)serialization; no I/O
  kestrel-fec          Reed-Solomon blocks (reed-solomon-simd); no I/O
  kestrel-transport    sockets, pacing, congestion control, clock sync, crypto, session lifecycle
  kestrel-netsim       dev-only relays that add loss, a rate limit, delay and jitter or cut the link, and the named impairment profiles of the loopback harness
  kestrel-telemetry    per-frame stage timestamps, export and opt-in reports
  kestrel-encode       Vulkan Video encoder (H.265, AV1) and the RGB to YUV conversion; nvenc backend later
  kestrel-foveation    the foveation warp between an eye image and its smaller encoded picture
  kestrel-decode       Decoder trait; v4l2 and ffmpeg backends behind features, mediacodec later
  kestrel-audio        Opus and PipeWire
  kestrel-view         the VR View's PipeWire video node: publisher for the session, viewer for the dashboard and CLI; needs libpipewire
  kestrel-session      Rust core of the session process; staticlib with the cxx bridge
  kestrel-server       binary: daemon with the D-Bus API
  kestrel-dbus         the D-Bus API: names, types, errors and the client proxy
  kestrel-session-link channel between kestrel-server and the session it starts
  kestrel-solarxr      SolarXR client for SlimeVR trackers; no native dependencies
  kestrel-cli          binary: `kestrel` command line client
  kestrel-doctor       the checks behind `kestrel doctor`
  kestrel-runtime      finds the active OpenXR runtime as the loader does and makes KestrelVR's the default
  kestrel-dashboard    binary: desktop GUI client
  kestrel-client-core  headset client loop, discovery and settings
  kestrel-client-xr    OpenXR session, tracking and Vulkan renderer
  kestrel-client-lobby headset screens and connection driver
  kestrel-client-android, kestrel-client-linux   thin platform binaries
  kestrel-test-server  streams moving test content without Monado, for client tests and tools
  kestrel-probe        binary: headset and desktop capability report
  xtask                build tasks (`cargo xtask frame-build`, `cargo xtask android-build`)
server/monado/         C++ Monado integration layer, session main and CMake top level; `monado-rev` holds the Monado pin
patches/monado/        local Monado patches
```

Rule: only `server/monado/`, `kestrel-session`, `kestrel-dashboard` (GTK 4 and libadwaita), `kestrel-view` and the `kestrel` CLI through it (libpipewire), and the platform backends need native SDKs. Everything else builds and tests with plain `cargo test` on any Linux machine, so the build and test loop stays fast for both human contributors and AI agents.

### Standards

- Edition 2024, stable toolchain pinned in `rust-toolchain.toml`. No MSRV is declared.
- `rustfmt` with default settings, checked in CI.
- Lints in `[workspace.lints]`: `clippy::pedantic` as warnings with a short list of documented allows, `unsafe_op_in_unsafe_fn` and `clippy::undocumented_unsafe_blocks` denied, `clippy::unwrap_used` denied outside tests. CI runs `cargo clippy --all-targets -- -D warnings`.
- `unsafe` only in FFI and platform backends, each block with a `// SAFETY:` comment.
- C++: C++20, `clang-format` config in the repo (`clang-tidy` is not set up yet), `-Wall -Wextra -Werror` on the `kestrel-session` target, and the `monado` CI job runs `clang-format --dry-run --Werror` and the `-Werror` build. No streaming logic in C++ beyond what the Monado layer needs.
- Errors: `thiserror` in libraries, `anyhow` in binaries. Logging and spans: `tracing`.
- `cargo-deny` checks licenses (an allow list compatible with the project license), advisories and duplicate dependencies.
- Tests: unit tests per crate, property tests for `kestrel-proto` and `kestrel-fec` (round trips, any-k-of-n recovery), and the loopback harness for transport.
- Public items documented; `cargo doc` builds without warnings.

### Known gaps in the Rust ecosystem

Sources are in research.md section 8.

- Vulkan bindings: `ash` pinned to a git revision of master (headers 1.4.352), because the latest release, 0.38 (April 2024, headers 1.3.281), predates `VK_KHR_video_encode_av1` and `VK_KHR_video_encode_intra_refresh`. Switch to the crates.io release once one includes them. `vulkanalia` 0.35 has both extensions and was the alternative; `ash` won on ecosystem size.
- `ndk` 0.9.0 (April 2024) covers MediaCodec and ImageReader. ALVR pins `android-activity` to `=0.6.0` because 0.6.1 causes freezes with one of its dependencies; test before upgrading.
- `cargo-apk` is marked deprecated in favour of `xbuild`. Version 0.10.0 from nixpkgs still built and signed the Quest 3 probe APK with its manifest ([results/quest3-probe.md](results/quest3-probe.md)). The Android client uses `cargo-ndk` and a `cargo xtask` step that runs the SDK's `aapt2`, `zipalign` and `apksigner`, without Gradle ([quest.md](quest.md)).
- V4L2 stateful decode: raw ioctls through `nix`, as in `kestrel-probe`. `v4l2r` (0.0.8, July 2026) runs bindgen against the system `videodev2.h` at build time and declares its license only as a file, so it would need a header path on NixOS and in cross builds and a `cargo-deny` clarification, for about 15 ioctls.

### Contributions

- The policy is in `CONTRIBUTING.md`: AI-assisted contributions are welcome, the contributor must understand and stand behind every line, no sign-off is required, and contributors keep their copyright.
- `AGENTS.md` holds the code, writing and UI rules. It applies to people and AI tools; `CLAUDE.md` points Claude Code to it.
- PRs must pass format, clippy, tests and `cargo-deny`.

## 12. Licensing

KestrelVR is licensed GPL-3.0-or-later, the same terms as WiVRn and xrizer.

- Credit: copies must keep the copyright notices. Contributors keep their copyright (section 11).
- No closed forks: anyone who distributes a modified KestrelVR must publish its source under the same license.
- Commercial use is allowed, as with every open-source license, but a company that ships a modified version must publish its changes.
- A modified server run as a hosted service without distributing binaries does not have to publish its changes. AGPL-3.0 would close that gap if it becomes a concern.
- WiVRn files can be reused: keep their copyright headers and note the origin in the commit.

Dependency licenses for reference:

| Component | Use | License |
|---|---|---|
| Monado | Linked into the session binary | BSL-1.0 (SPDX header on `xrt_instance.h`; subcomponents not audited) |
| WiVRn | Code may be reused | GPL-3.0-or-later (file headers) |
| xrizer | Separate component selected via `openvrpaths.vrpath`, not linked | GPL-3.0-or-later (Cargo.toml) |
| OpenComposite | Separate component, as above | GPL-3.0 (LICENSE.txt) |
| OpenXR SDK / loader | Client and server | Apache-2.0 |
| ash, openxr, ndk and most Rust crates | Linked | MIT OR Apache-2.0 |
| Opus | Linked | BSD-style (COPYING) |
| PipeWire (libpipewire) | Linked | MIT-style (COPYING) |
| nv-codec-headers (NVENC) | Headers only | MIT-style header notice |
| x264 | Optional dev/CI encoder | GPL-2.0-or-later (source headers) |
| raptorq crate | Candidate | Apache-2.0; RaptorQ patent status not checked |
| reed-solomon-simd | Linked | MIT AND BSD-3-Clause |
| ALVR | Reference; reusable with its notice | MIT |

Codec patents: Mesa's default `all_free` build excludes H.264 and H.265 encode, so some distro builds lack them. KestrelVR does not ship codecs itself (it uses the GPU driver), but `kestrel doctor` must detect this and AV1 should be a tested alternative.

## 13. Packaging

- **Server:** Nix flake (first, since it is the development environment), AUR, then Flatpak. The Flatpak must document which features it cannot provide (`uinput` forwarding, as WiVRn found). A systemd user unit runs `kestrel-server` (`crates/kestrel-server/kestrel-server.service`).
- **Steam Frame client:** an ARM64 build cross-compiled against the pinned Steam Linux Runtime 4 SDK sysroot (`cargo xtask frame-build`, see [frame.md](frame.md)), shipped as an archive the user adds as a non-Steam game. A Steam store listing later; WiVRn's experience shows it needs a store video and release automation.
- **Android clients:** from phase 4, a signed APK on GitHub releases. A Meta Horizon Store listing is optional, since Meta stops accepting new Quest 2 app submissions after December 2027.
- **`kestrel doctor`:** checks Vulkan ICDs and video encode capabilities per GPU, codec availability in Mesa, NVIDIA driver version and power-state profile, firewall ports, mDNS reachability, PipeWire, active runtime JSON, pressure-vessel variables, and xrizer/OpenComposite presence. Most of ALVR's Linux troubleshooting page is detectable this way. The Vulkan, H.265 encode, firewall, mDNS, PipeWire, OpenXR runtime, OpenVR runtime and SlimeVR checks are written ([server.md](server.md#kestrel-doctor)); the other checks are still to be written.

## 14. Roadmap

Each phase ends with a tagged release. Phase exit criteria are measured with the built-in telemetry. Wireless comes first; wired modes are a later item.

### Phase 0: groundwork

Done:

- Cargo workspace with the standards from section 11, CI (fmt, clippy, test, deny), `AGENTS.md`, `CONTRIBUTING.md`, Nix dev shell.
- Monado spike: `kestrel-session` builds the pinned Monado with a C++ layer and a Rust core over `cxx`, and `hello_xr` runs against it ([spikes/monado.md](spikes/monado.md)).
- Protocol spec ([protocol.md](protocol.md)) and `kestrel-proto`; `kestrel-fec`.
- `kestrel-probe` and the Frame build pipeline ([frame.md](frame.md)), and the probe's run on a Steam Frame with its hardware decode test ([results/frame-probe.md](results/frame-probe.md)).
- Loopback harness: the server streams to the desktop client on the same machine through `kestrel-netsim` relays, which inject loss, burst loss, delay and jitter without root ([results/phase1-loopback.md](results/phase1-loopback.md)).

### Phase 1: MVP on the Steam Frame

Status: the server and a desktop client stream `hello_xr` end to end on one machine at 90 fps per eye, with 4.8 ms p50 from app commit to client decode ([results/phase1-loopback.md](results/phase1-loopback.md)). The session paces frames to the client's display timing, which cut superseded frames to 0.04 to 0.52% per eye in loopback runs ([results/phase1-pacing.md](results/phase1-pacing.md)). Controllers and haptics run end to end with `hello_xr` ([session.md](session.md#controllers)). Pairing, authentication and encryption are in (protocol 1.0). The Frame client decodes on the Frame's V4L2 decoder and samples the decoded dmabufs in place ([results/frame-client.md](results/frame-client.md)). `hello_xr` streamed from the PC to the Frame over Wi-Fi for 30 minutes at 72 fps per eye with one session, no reconnect and no gap between decoded frames above 66 ms once SteamVR rendered, with 0.14% of frames missing per eye and 21.9 ms p50 from commit to presented ([results/phase1-frame.md](results/phase1-frame.md)). The pacing margin, the loss counts and the startup keyframe loop were changed for protocol 1.1, measured on loopback only ([results/phase1-pacing-loss.md](results/phase1-pacing-loss.md)). Beat Saber (OpenXR, through Proton) was played on the Frame at 90 Hz and 2160x2160 per eye, about 50 ms from app commit to display at p50 ([results/phase1-beatsaber.md](results/phase1-beatsaber.md)); the 72 fps of earlier runs was SteamVR's default setting. The Frame client applies haptics records, which SteamVR ignores while the session is not focused ([results/frame-controllers.md](results/frame-controllers.md)). Monado gets controller velocities, which the client takes from the runtime's poses because SteamVR's own are turned and late ([client.md](client.md)), and apps see the headset's own name and vendor id ([session.md](session.md#what-apps-see)). The PC's audio plays on the Frame at about 77 ms median from the sink to the Frame's output ([results/phase1-audio.md](results/phase1-audio.md)). A second 3-minute `hello_xr` run on the Frame with the runtime rendering, protocol 1.1 and audio showed 14.1 ms p50 and 19.7 ms p99 from decode end to composition (17.1 and 52.2 ms in the Beat Saber run), 90 fps sent per eye, 98.4 to 98.7% of frames presented, haptics records applied with `XR_SUCCESS` in a focused session, and audio at 78 ms median; missing frames are still about twice the reassembly losses ([results/phase1-frame-2.md](results/phase1-frame-2.md)). The `kestrel` CLI pairs, lists and revokes headsets, shows the session and changes settings through `kestrel-server`, which starts `kestrel-session` for each headset ([server.md](server.md)). With the Frame, `kestrel pair` took the code the client printed, `kestrel status` showed the stream, and after `kestrel devices revoke` the PC refused the headset's key ([results/phase2-frame.md](results/phase2-frame.md)). Fixed foveation is in (protocol 1.6) and medium, a share of 0.75, by default. At 60 Mbit/s and 90 Hz a share of 0.7 raised the VMAF 4K of text's central third from 99.26 to 99.88, lowered the whole frame's from 99.16 to 76.84 and cut GPU encode time per eye from 2.39 to 1.29 ms ([results/foveation.md](results/foveation.md)). On a worn Frame, both controllers vibrated in a focused `hello_xr`, and apps saw the headset's own name and vendor. VRChat started from Steam streamed through xrizer to the headless client on one machine at 86 to 90 fps per eye ([results/openvr-xrizer.md](results/openvr-xrizer.md)). The exit criterion below is met. An OpenVR game has not run on the Frame.

- Headset: Steam Frame over Wi-Fi. GPU: AMD RDNA4 on RADV.
- Monado layer with head and controller tracking, single projection layer fast path, fixed foveation.
- Vulkan Video H.265 encode, one session per eye, fixed bitrate.
- UDP media plus TCP control, manual address entry, pairing code, authentication and encryption (protocol 1.0).
- Loss handling: the client requests an IDR when a frame fails to reassemble. This is the baseline phase 2 is measured against.
- Session lifecycle: keepalives, grace period and resume (section 6).
- Client: `v4l2` decode to Vulkan, OpenXR loader from the Steam Linux Runtime, projection layer, per-frame timestamps. Audio output, Opus.
- `kestrel` CLI for pairing, status and settings.
- Exit: `hello_xr` runs on the Frame for 30 minutes without a stall, an OpenVR game streams through xrizer, and the release notes publish a measured latency breakdown. The first public release is tagged at the end of this phase, since encryption and authenticated pairing are in.

### Phase 2: transport

Status: the harness and the baseline are in. `cargo xtask loopback` streams `hello_xr` from `kestrel-session` to a headless client through each `kestrel-netsim` profile and counts the refreshes the client showed frozen, the visibly corrupted frames of the exit criterion ([client.md](client.md)). [results/phase2-baseline.md](results/phase2-baseline.md) has the IDR-request numbers on each profile. Reference-frame recovery replaced them (protocol 1.2): the client names the last frame it decoded, and the server answers with a P frame that references it. On `loss-1-bursts` it cut corrupted refreshes from 3.00 to 2.40% with `hello_xr`'s frames and from 5.94 to 4.62% with frames padded to the bitrate, against the baseline measured again on the same day ([results/phase2-recovery.md](results/phase2-recovery.md)). On the Frame over Wi-Fi, through the same relay, Iris decoded all 2415 recovery frames of 19 runs, which referenced frames 2 to 12 back, without an error, and keyframes stayed at the first one per eye except after a 300 ms stall. There, padded `loss-1-bursts` missed 11.82% of frames with reference recovery against 16.29% with keyframes, and `hello_xr`'s own frames 1.74% against 1.73% ([results/phase2-frame.md](results/phase2-frame.md)). Pacing, adaptive parity and the delay-gradient controller (sections 5 and 6) were measured on the harness ([results/phase2-transport.md](results/phase2-transport.md)). Pacing over a quarter of the frame interval is the default; without it, frames padded to the bitrate did not pass a 50 KB queue at all. Adaptive bitrate is the default since its queue signal waits for 70 ms and a light stream's rate is scaled by the share it used ([results/phase2-adaptive-bitrate.md](results/phase2-adaptive-bitrate.md)). On the harness it cut corrupted refreshes on the 100 Mbit/s bottleneck from 80.4 to 1.8% and stayed within the ranges of a fixed bitrate on the other profiles. Parity stays fixed at 10%: up to 50% it cut corrupted refreshes on the random loss profiles, but on a 2 ms queue it raised its own loss to about 6% in 2 of 6 runs. On the Frame's Wi-Fi, which carried the full rate, the controller cut the rate 0 to 2 times a minute, against 5 to 12 before, the encoder stayed at 50 Mbit/s per eye with `hello_xr`'s own frames apart from a 5 to 10 s dip after a cut, and missed frames did not differ measurably from a fixed bitrate. Not yet measured: corrupted refreshes on the Frame, which need the runtime to render, and the controller on a Wi-Fi link that cannot carry the full rate.

- FEC, pacing, delay-gradient congestion control and reference-frame recovery.
- Exit: on a scripted loss profile (for example 1% random loss plus bursts), fewer visibly corrupted frames than the IDR-request baseline, measured on the same harness.

### Phase 3: usability

Status: `kestrel-dashboard` shows the session, pairs, lists and unpairs headsets and changes settings, with a CLI command for each control ([dashboard.md](dashboard.md)). The session reports its stage latencies, rates, loss, parity and recovery counts to `kestrel-server` every second, which shows them in the `Telemetry` property and `kestrel status` ([server.md](server.md#telemetry)). The dashboard ran against a loopback stream of `hello_xr`. Its keyboard use was driven with `wtype` and its accessibility tree read over AT-SPI; no screen reader has been run against it.

The headset microphone streams to a PipeWire source while the PC's `microphone` setting is on and the client runs with `--microphone` (protocol 1.3, [audio.md](audio.md#microphone)). From capture to the source it took 42.5 ms on one PC and 66.3 to 67.4 ms p50 from the Frame, whose microphone recorded digital silence in that run ([results/phase3-microphone.md](results/phase3-microphone.md)). `kestrel-server` advertises itself over mDNS when the `advertise` setting is on, the Linux client lists PCs with `--discover` and connects by name, and `kestrel doctor` checks GPU encode, the firewall, mDNS, PipeWire and the OpenXR and OpenVR runtimes ([server.md](server.md#discovery)). While KestrelVR is not the default OpenXR runtime, the dashboard shows a banner with a Make Default button; `kestrel runtime make-default` does the same, and `kestrel runtime restore` returns to the runtime it replaced ([server.md](server.md#runtime-switching)). The OpenVR runtime in `openvrpaths.vrpath` is not switched yet. The headset can change the bitrate, bitrate mode, least bitrate, pacing and parity bounds during a stream and keep its choices for the next connection (protocol 1.4, [client.md](client.md#stream-settings)), and the dashboard and `kestrel status` show the settings the stream runs with.

`kestrel-client --openxr` without a server starts in the headset lobby ([lobby.md](lobby.md)): the PCs found over mDNS with their paired state, pairing with the code in large digits, connecting, the errors for a PC that does not answer or refuses the headset, the settings with an Advanced page, address entry on a number pad, and a menu on the left menu button during a stream. The controller's aim ray is the pointer. The lobby blends with the room through `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND` where the runtime has it, as SteamVR on the Frame does. On the Frame, with nobody wearing it, a screen took 0.28 to 0.48 ms of CPU and 0.34 to 0.40 ms of GPU time at the median when it drew, and a still screen drew 3 of 300 frames. Read backs of every screen from the Frame show the design's layout, with the differences lobby.md lists. The lobby adds 3.0 MB to the stripped client. On a worn Frame, the wearer connected from it with the controller and changed the fovea and fixed gaze during a stream ([results/frame-worn.md](results/frame-worn.md)).

The session streams every layer apps submit, which overlays such as WayVR need. A frame that is one projection layer filling images of the stream's eye size goes to the encoder in place. Every other frame, including those of an `XR_EXTX_overlay` session without a primary app, is composited with Monado's own compute layer squasher into one image per eye ([session.md](session.md#layers)). With a test app's projection layer and two quads at 2160x2160 per eye, compositing took 0.16 ms of GPU time and 0.05 ms of CPU time per frame on average on an RX 9070 XT, and the quads landed within 1.5 pixels of where the app's views put them, with and without the projection layer. In two loopback runs each, `hello_xr`, which takes the in-place path, took 2.07 to 2.14 ms at p50 to encode the first eye with the compositing code and 2.06 to 2.09 ms without it. WayVR streams alone and over a game. Cylinder and equirect2 layers have not been tested.

While no app runs, the headset lists the VR apps on the PC and starts the one chosen (protocol 1.12, [lobby.md](lobby.md#apps)). The autostart apps start when a headset connects ([server.md](server.md#apps)). Both have run against scripted sessions and in the lobby's tests. Neither has run with a headset yet.

Not done: opt-in latency reports, and Flatpak and AUR packages. Nothing has run on Intel Arc.

- `kestrel-dashboard` desktop GUI on the same D-Bus API as the CLI, in GTK 4 with libadwaita.
- Headset UI: a lobby the client draws as an OpenXR quad layer outside a stream. It lists PCs found over mDNS or entered by address, shows the pairing code, the connection state and why a connection failed, and holds the stream settings ([lobby.md](lobby.md), after the spike in [spikes/headset-lobby.md](spikes/headset-lobby.md)).
- Opt-in latency reports (section 15).
- Microphone, `kestrel doctor`, Flatpak and AUR packages, mDNS discovery.
- Layer compositing, so overlays such as WayVR stream alone or over a game.
- Intel Arc as best-effort through ANV's experimental Vulkan Video encode.

### Phase 4: features and headsets

Status: eye-tracked foveation is implemented. On a worn Frame the band followed the gaze, and at a share of 0.8 the wearer did not notice foveation ([results/frame-worn.md](results/frame-worn.md)). The client reads the gaze through the cross-vendor `XR_EXT_eye_gaze_interaction` and sends it with the head pose (protocol 1.7). The session filters it, predicts it to each frame's display time and centers each eye's band where it meets that eye's image, falling back to a fixed center the headset chooses when no tracked gaze comes ([session.md](session.md#foveation)). The headset lobby sets the band's size and the fixed center, and tints the band in the stream while it does ([lobby.md](lobby.md#foveation-calibration)). On loopback, a scripted gaze circling 14 degrees moved the left eye's band center between 0.40 and 0.60 of the image. With the `finger-tracking` setting on, apps get the hand joints the Frame tracks from its controllers (protocol 1.10, [session.md](session.md#hands)). The client's controller hand tracking was measured on the Frame ([results](results/frame-hand-tracking.md)). On a worn Frame, VRChat through an xrizer patched to report controller joints as `Partial` posed the hands from the joints and kept controller gestures ([results](results/frame-hand-tracking.md#in-vrchat)). The session gives apps SlimeVR's trackers as Monado tracker devices: SlimeVR Server v21's computed trackers, or the bones the server rewrite routes to its driver output ([slimevr.md](slimevr.md)). With server 21, VRChat through xrizer tracked the body with them, and they came back after SlimeVR restarted. Against the rewrite, the client registered its trackers and got poses that followed a fed head, without a headset or an app.

- Eye-tracked foveation on the Frame.
- Passthrough during a stream: apps that alpha-blend their frames show the room, with each frame's alpha in a band below its picture (protocol 1.8, [passthrough.md](passthrough.md)). On a worn Frame, WayVR's panels showed over the room, alone and over a game ([results/frame-worn-2.md](results/frame-worn-2.md)).
- Hand tracking on Quest.
- SlimeVR full-body trackers through SolarXR ([slimevr.md](slimevr.md)).
- NVIDIA (Vulkan Video and NVENC) once hardware or a regular tester is available.
- More headsets as testers appear: Quest 2, Quest 3/3S, Pico 4, Galaxy XR. This brings the Android client with its `mediacodec` decoder and APK packaging.
- Steam store listing for the Frame client.

### Phase 5: wired and research

- Wired mode: `adb reverse` TCP for Quest, then native USB without developer mode; the Frame's options are unresearched.
- Depth and space warp / frame synthesis.
- QP-map foveation on RADV.
- AV1 streams to the Frame: the client decodes AV1 8-bit and 10-bit ([results/frame-av1.md](results/frame-av1.md)), and the session encodes it where the GPU does ([encode.md](encode.md#av1)). On a worn Frame, AV1 10-bit at 2704x2704 per eye with the alpha band streamed for 76 minutes and looked much like H.265 ([results/frame-worn-2.md](results/frame-worn-2.md#av1)). 10-bit H.265 is implemented on both sides and turns on by itself where the Frame's decoder and GPU report support. On a worn Frame, 10-bit video looked good ([results/frame-worn.md](results/frame-worn.md)).

## 15. Testing

- The loopback harness with `kestrel-netsim` impairment profiles (`cargo xtask loopback`) is the regression gate for transport changes.
- A headset smoke test per supported headset OS version, run before each release, to catch firmware-update breakage (WiVRn #560, #826).
- Per-vendor GPU runners (self-hosted) for encoder tests, starting with AMD.

### Opt-in latency reports

- Off by default. The user turns them on in the dashboard or CLI, and can turn them off at any time.
- A report holds per-stage latency statistics, headset model and OS version, GPU and driver, codec, resolution, bitrate and network summary (loss, jitter). No IP addresses, hostnames, usernames, app names or serial numbers.
- The user can see the exact report before it is sent (`kestrel report show`).
- Where reports are sent and how they are stored is undecided; the simplest start is a file the user attaches to a GitHub issue, before any server exists.

## 16. Open questions for the maintainer

Decided: Rust by default and C++ where it fits better (section 11); the Steam Frame as the only current target, with Quest 2 among the later headsets (sections 7 and 14); wireless first (section 14); AMD only until NVIDIA hardware or testers are available; a desktop dashboard plus a CLI over one D-Bus API (section 4); opt-in latency reports (section 15); GTK 4 with libadwaita through `gtk4-rs` for the dashboard, accepting that it looks like a GNOME app on KDE ([spikes/dashboard-toolkit.md](spikes/dashboard-toolkit.md)); GPL-3.0-or-later (section 12); AI-assisted contributions allowed, contributor responsible, no sign-off (section 11).

