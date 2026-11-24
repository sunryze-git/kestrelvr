# Beat Saber on the Steam Frame, 2026-11-23

The first game through KestrelVR: Beat Saber played for about 5 minutes on the Steam Frame, streamed from the PC over Wi-Fi.

## Setup

| | |
|---|---|
| PC | Ryzen 7 7800X3D, RX 9070 XT (RADV), NixOS |
| Headset | Steam Frame, SteamOS 0.5.10, SteamVR set to 90 Hz and 2160x2160 per eye |
| Network | Frame on the LAN over 5 GHz Wi-Fi, PC wired |
| Game | Beat Saber 1.40.8 (OpenXR) from BSManager, GE-Proton 10-34, `wineopenxr` to `kestrel-session` as the active OpenXR runtime |
| Stream | H.265, 2160x2160 per eye, 90 Hz, 50 Mbit/s per eye ceiling, 10% parity, protocol 1.0 with encryption |

SteamVR on the Frame defaults to 72 Hz and 1728x1728 until both are changed in its settings; the session streams what the runtime reports when the client connects.

## Results

Counts and client stage times come from the client's `--stats-json` on the Frame, 27,299 frames per eye over 304 s. Session times come from its 5 s telemetry summaries.

| | Left | Right |
|---|---|---|
| Presented | 25,967 | 25,804 |
| Superseded | 608 | 584 |
| Missing | 724 | 911 |
| Lost in reassembly | 308 | 373 |
| Recovered by FEC | 280 | 321 |
| Keyframes | 253 | 307 |

The client asked for a keyframe 578 times. The session sent at 90.1 fps per eye, at up to 114 Mbit/s for both eyes in a 5 s window.

| Stage, p50 / p99 in ms | Time |
|---|---|
| Commit to sent (encode both eyes, send) | 3.3 to 3.9 / 4.7 |
| First shard to reassembled | 1.2 / 4.3 |
| Decode (V4L2) | 2.0 / 2.9 |
| Decode end to composited (waiting for the display slot) | 17.1 / 52.2 |
| Composited to displayed (SteamVR on the Frame) | 25.8 / 26.7 |
| First shard to displayed | 46.3 / 81.5 |

Frames were shown at the display time they were rendered for (0.00 ms p50, 0.07 ms p99).

## Observations

From the player:

- Picture quality was very good.
- Latency felt good.
- Controllers felt raw.
- No audio and no controller vibration.
- Beat Saber reported an unknown headset.

From the data:

- About 26 ms is SteamVR's own path on the Frame, from `xrEndFrame` to its predicted display time. The 17 ms wait before composition is KestrelVR's: the pacer schedules each frame for the 99th percentile of recent submit-to-decode times, which Wi-Fi spikes and keyframes inflate.
- The session extrapolates controller poses up to 50 ms from the last two samples. The client sends the runtime's controller velocities, but the session does not pass them to Monado.
- The Frame client receives haptics records but has no OpenXR haptics output.
- Beat Saber sees the name of the session's Monado headset, not the headset's own.
- Missing frames are about twice the frames lost in reassembly, because each loss costs two frames.
- Each lost frame leads to a keyframe request, and keyframes raise the bitrate, which raises loss. Phase 2 replaces keyframe recovery.
