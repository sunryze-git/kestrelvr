# Second Steam Frame worn run, 2026-11-26

From 23:15 UTC on 2026-11-26 to 01:27 UTC on 2026-11-27, with the Steam Frame worn: passthrough in a stream and AV1, with WayVR as the app. It started on `main` at `3f8f879`, and the two fixes named below were built and deployed during the run. Codecs, sizes and reconnects come from the daemon's log. Latencies, loss and recovery counts come from `kestrel status --json --watch`: each p50, p99 and loss value is the median of what it printed over the session, and recovery frames and keyframes are the session's totals.

| | |
|---|---|
| PC | RX 9070 XT, RADV, `kestrel-server` and `kestrel-session` release builds |
| Headset | Steam Frame, SteamOS 0.5.10, SteamVR/OpenXR, `kestrel-client --openxr` inside SLR4 |
| App | WayVR alone |
| Stream | 2704x2704 per eye; 120 Hz in the first session and 72 Hz after it |

## Passthrough in a stream

The headset asked for alpha in every session but one, and the session logged `apps can show the room; each picture carries its alpha at 1/2 resolution`. WayVR's panels showed over the room. WayVR over a game also streamed, in a session before these logs start.

In foveated H.265 the passthrough mask was shifted. Iris reports H.265's coded size as the visible one, so the client drew a 2160-wide picture as 2176 wide and read the band's lower strip 8 texels off. Since `12df207` the client takes H.265's visible size from the SPS ([decode.md](../decode.md#v4l2-backend)), and the mask lined up.

The two sessions below also differ in frame rate, bit depth and foveation share, so only the mask compares across them.

| | First, H.265 10-bit | Later, H.265 8-bit |
|---|---|---|
| Time | 23:15 to 23:20, before `12df207` | 23:50 to 23:53, after it |
| Frame rate | 120 Hz | 72 Hz |
| Foveation share | 0.8 | 0.75 |
| Encoded picture per eye | 2160x2164 | 2024x2028 |
| Coded size with the band | 2176x2720 | 2048x2544 |
| GPU encode, p50 | 2.35 ms | 2.52 ms |
| Decode on the Frame, p50 / p99 | 2.71 / 4.00 ms | 1.59 / 2.43 ms |
| Commit to presented, p50 / p99 | 24.24 / 28.42 ms | 25.38 / 26.69 ms |
| Loss | 0.65% | 0% |
| Recovery frames | 1129 in 5 minutes | 7 in 3 minutes |

## Passthrough in the lobby

The lobby showed the room only while SteamVR's Room View was on. With it off the background was black. The runtime lists `ALPHA_BLEND`, but the Frame offers no passthrough extension, so the client cannot turn the room on by itself.

## AV1

In each AV1 session the headset asked for AV1 10-bit:

- With foveation at a share of 0.75, the session encoded 2024x2028 per eye, coded 2024x2540 with the band, from 23:20 to 23:44. Iris decoded it at 2.08 ms p50 and 3.20 ms p99, commit to presented was 15.59 ms p50 and 22.02 ms p99, and the encoders sent 692 recovery frames in 24 minutes.
- Without foveation the coded size with the band was 2704x3396, 43 by 54 superblocks of 64x64. That is more than one AV1 tile may hold (2304 superblocks), but RADV coded it as one tile, and Iris returned no 10-bit pictures for it. The client reconnected for 8-bit AV1 within 5 to 9 s, three times between 23:47 and 00:10. The 8-bit streams also reported no decode times, and the encoders sent 1102 to 45,330 recovery frames per session.
- At 23:59 the headset asked for no alpha. Without the band, 2704x2704 is 43 by 43 superblocks and fits one tile. Iris decoded it at 3.25 ms p50 and 3.81 ms p99.
- Since `aebcf69` the encoder cuts such a frame into tile rows ([encode.md](../encode.md#av1)). From 00:11 to the end of the logs at 01:27, AV1 10-bit at 2704x2704 with the band streamed for 76 minutes without a reconnect for 8-bit. Iris decoded it at 3.40 ms p50 and 4.64 ms p99, GPU encode took 3.73 ms, commit to presented was 18.94 ms p50 and 26.06 ms p99, and the session sent 7 keyframes and 33 recovery frames.

The wearer found the AV1 picture much like H.265's. WayVR's panels were mostly still, so the video took 0.37 Mbit/s against an encoder bitrate of 48 Mbit/s per eye.

## Not tested

- How audio sounds: nobody judged it.
- AV1 with a game, and how the foveated periphery looks in AV1.
- The encode and decode time the alpha band adds.
