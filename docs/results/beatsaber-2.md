# Beat Saber on the Steam Frame, second session

2026-11-24. Beat Saber was played for about 17.5 minutes on the Steam Frame, streamed from the PC over Wi-Fi. This is the first game session with protocol 1.3, reference-frame recovery, packet pacing, adaptive bitrate, controller velocities taken from the runtime's poses, audio and the microphone. It is compared with the first session in [phase1-beatsaber.md](phase1-beatsaber.md).

## Setup

| | |
|---|---|
| PC | Ryzen 7 7800X3D, RX 9070 XT (RADV), NixOS, `kestrel-server` starting `build/session/kestrel-session` |
| Headset | Steam Frame, SteamOS 0.5.10, SteamVR 2.19.4 at 90 Hz and 2160x2160 per eye |
| Network | Frame on the LAN over 5 GHz Wi-Fi, PC wired |
| Game | Beat Saber 1.40.8 (OpenXR) from BSManager, as in the first session |
| Stream | H.265, 2160x2160 per eye, 90 Hz, adaptive bitrate up to 50 Mbit/s per eye, pacing 0.25, parity 0.1, protocol 1.3 with encryption |
| Build | `main` at `fe0b92e`, with the client's controller velocities derived from poses |

The numbers come from the client's `--stats-json` on the Frame. The session's timing log was not kept. The client connected about 6 minutes before play started, and SteamVR asked for only 10 frames a second until the headset was put on, so the first 360 s of the file are left out. The window below is 1,050 s.

## Results

| | Left | Right |
|---|---|---|
| Frame numbers | 94,498 | 94,497 |
| Presented | 91,490 (96.8%) | 91,300 (96.6%) |
| Superseded | 796 (0.84%) | 895 (0.95%) |
| Missing | 2,212 (2.34%) | 2,302 (2.44%) |
| Lost in reassembly, share of frames reassembled or lost | 1,353 (1.44%) | 1,371 (1.46%) |
| Recovered by FEC | 1,007 | 1,021 |
| Keyframes | 0 | 0 |
| Frozen refreshes | 3,051 of 95,121 (3.21%) | 3,238 of 95,121 (3.40%) |

Every frame in the window carried a reference: after each loss the session sent a frame that references one the client had, and no keyframe was needed. Each frame lost in reassembly cost 1.6 to 1.7 missing frames per eye, against 2.4 in the first session.

| Stage, p50 / p99 in ms | First session | This session |
|---|---|---|
| First shard to reassembled | 1.2 / 4.3 | 2.3 / 5.8 |
| Decode (V4L2) | 2.0 / 2.9 | 1.9 / 3.0 |
| Decode end to composited | 17.1 / 52.2 | 14.9 / 22.3 |
| Composited to displayed (SteamVR on the Frame) | 25.8 / 26.7 | 25.8 / 26.1 |
| First shard to displayed | 46.3 / 81.5 | 45.0 / 52.8 |

Reassembly takes about 1 ms longer at p50, probably because pacing spreads a frame's shards over a quarter of the frame interval.

The `kestrel status` reading taken during play showed 89.8 fps per eye, 24.7 Mbit/s of video, the encoder at 50 Mbit/s per eye, 0.78% loss and the rate lowered 12 times, with `commit to presented` at 12.35 ms p50 and 20.17 ms p99. Audio was at 77.5 ms and the microphone at 64.6 ms.

## Observations

From the player: it felt very good. Rolling the controllers felt right once the client took velocities from poses ([client.md](../client.md)); before that, a fast roll tilted the controller up or down until it stopped.

From the data:

- The p99 of the wait before composition fell from 52.2 to 22.3 ms, and the p99 from first shard to display from 81.5 to 52.8 ms. The pacing margin and the end of keyframe recovery both feed into this; the session's own log, which would separate them, was not kept.
- SteamVR's own path on the Frame is unchanged at 25.8 ms and is now more than half of the time from first shard to display.
- 3.2 to 3.4% of refreshes repeated a frame, close to the 2.3 to 2.4% of frames missing. Loss in reassembly was 1.44%, higher than the at most 0.61% per 5 s window seen with `hello_xr` on the same network in [phase2-frame.md](phase2-frame.md). The cause was not looked into.
- Not checked in the data: rumble, audio quality, the microphone's level and whether Beat Saber still names the headset as unknown.
