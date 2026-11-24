# Phase 1 Steam Frame results, second run

2026-11-23. `hello_xr` streamed by `kestrel-session` on the PC to `kestrel-client --openxr` on the Steam Frame for 3 minutes, on `main` at `213ba25` with the pacing, loss, controller and audio changes of the three phase 1 branches. [phase1-beatsaber.md](phase1-beatsaber.md) is the earlier run it is compared with.

## Setup

| | |
|---|---|
| PC | RX 9070 XT (RADV), `kestrel-session` built per [session.md](../session.md), TCP 9880 and UDP 9881 |
| Frame | SteamOS 0.5.10, SteamVR running, client from `cargo xtask frame-build` inside Steam Linux Runtime 4 arm64 |
| Network | Frame over Wi-Fi, PC wired |
| Stream | H.265, 2160x2160 per eye, 90 Hz, 50 Mbit/s per eye, protocol 1.1 |
| App | `hello_xr -g Vulkan2 -ff Hmd -vc Stereo`, a nearly static scene (0.07 Mbit/s for both eyes) |
| Audio | a 440 Hz tone at 5% volume played into the session's sink with `pw-play --target kestrelvr.headset` |

Both runs paired a fresh key store on the Frame (`Pairing code` typed at the session) and used `--frames 16200 --stats-json`. Nobody wore the headset.

## OpenXR session states

| Run | States | Frames waited | With a projection layer |
|---|---|---|---|
| First | `IDLE`, `READY`, `SYNCHRONIZED`, then no change | 2236 | 0 |
| Second | `IDLE`, `READY`, `SYNCHRONIZED`, `VISIBLE` in the same millisecond, `FOCUSED` 0.7 s later | 16 728 | 16 199 |

The first run never rendered, so its picture timings say nothing about presentation. The same client and session reached `FOCUSED` in the second run a minute later; the cause is not known. Everything below is the second run unless stated.

## Second run

16 200 frames per eye in 184 s. Client records, with the session's 5 s telemetry for commit-based stages.

| | Left | Right |
|---|---|---|
| Presented | 15 993 | 15 945 |
| Superseded | 176 | 211 |
| Missing | 32 | 45 |
| Reassembly lost | 14 | 21 |
| Recovered by parity | 3 | 3 |
| Keyframes received | 15 | 22 |

The session received 35 keyframe requests and sent 90.0 fps per eye in every window. The client presented 98.7% (left) and 98.4% (right) of the frames, 88.8 and 88.6 per second.

| Stage, p50 / p99 in ms | Time | Beat Saber run |
|---|---|---|
| First shard to reassembled | 0.00 / 0.00 | 1.2 / 4.3 |
| Decode (V4L2) | 1.5 / 2.7 | 2.0 / 2.9 |
| Decode end to composited (wait before composition) | 14.1 / 19.7 left, 13.6 / 19.4 right | 17.1 / 52.2 |
| Composited to displayed | 26.6 / 27.0 | 25.8 / 26.7 |
| First shard to displayed | 42.2 / 48.0 left, 41.8 / 47.6 right | 46.3 / 81.5 |
| Commit to composited (session, median of windows) | 19.6 / 22.9 | not listed |
| Commit to displayed (commit to composited plus composited to displayed) | about 46.2 / at most 49.9 | about 50 p50 |

The commit to displayed p99 is the sum of the two p99 values, so it is an upper bound. The Beat Saber run's commit to displayed is the figure [architecture.md](../architecture.md) section 14 quotes.

The wait before composition dropped from 17.1 / 52.2 ms to 14.1 / 19.7 ms. The two runs differ in app, bitrate and keyframe load (`hello_xr` sends almost nothing, so no keyframe is large), so the comparison does not isolate the pacer.

Missing frames do not match reassembly losses. The 14 left and 21 right losses show as 14 and 21 runs of consecutive missing frames, each 2 or 3 frames long, so missing is 2.3 and 2.1 times the loss count. Each loss event costs the lost frame and the frame after it, which the decoder skips while it waits for the keyframe.

## Audio

| | |
|---|---|
| Packets sent by the session | 500 per 5 s window |
| Packets received by the client | 17 014 at its last log line |
| Concealed, late, underruns, skipped | 10, 5, 4, 0 |
| Buffer level (`buffer_ms`), median / maximum after the first 15 s | 29.9 / 42.3 ms |
| Output delay reported by PipeWire | 31.3 ms |
| `audio_latency`, median of window p50s (range) | 78.2 ms (66.7 to 91.3) |

The client reported `playing=true` in every log line. The client does not count played packets, and nobody listened to the Frame's speakers, so that the tone was audible is not verified.

## Haptics

`kestrel-test-server --vibrate` streamed to the same client for about 40 s with `RUST_LOG=kestrel_client::xr::input=debug`; the session of this run reached `FOCUSED` within 0.8 s. `hello_xr` could not be used, since it vibrates on a squeeze and no controller was held. The client applied 41 `xrApplyHapticFeedback` and 10 `xrStopHapticFeedback` calls, all `XR_SUCCESS`: the pattern repeats every 4 s: left 200 ms at 160 Hz, right 200 ms at unspecified frequency, left shortest, and right 1 s ended by a stop record after 300 ms. Whether the controllers moved was not checked. [frame-controllers.md](frame-controllers.md) found that SteamVR ignores vibration while the session is not focused, which is why this needs a focused session.

## First run

The runtime stayed `SYNCHRONIZED`, so the frame loop ran about 10 times a second and 14 343 and 14 301 frames counted as superseded. Missing frames were 95 left and 140 right, against 8 and 13 reassembly losses. Most of them lie in runs of 78 frames (left, frame 4350), and 66, 30 and 20 (right, frames 4000 to 4437), which began where the session logged keyframe requests for several frames in the same millisecond. Each run counts once in the reassembly losses. Whether these are datagrams a Wi-Fi stall lost or frames the client dropped after rebuilding them was not determined.

## Defects

- Missing frames are still about twice the reassembly losses: every loss event is a run of 2 or 3 missing frames.
- With the runtime not rendering, a stall costs runs of 20 to 78 frames that count as one reassembly loss each.
- The runtime's state at start (`SYNCHRONIZED` for the whole run or `FOCUSED` at once) varies between identical runs with the headset not worn.
- Not run: vibration by a controller in a focused `hello_xr`, a listener at the Frame's output, a rendering run with a game.
