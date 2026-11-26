# Steam Frame worn run, 2026-11-26

The first run with the Steam Frame worn: 10-bit video, foveation that follows the eyes, and the lobby, at commit `3e3afd9`.

| | |
|---|---|
| PC | RX 9070 XT, RADV, `kestrel-server` and `kestrel-session` release builds |
| Headset | Steam Frame, SteamOS 0.5.10 (build 20261118.6185655, kernel 7.2.0), SteamVR/OpenXR 2.19.4, Turnip in Mesa 27.0.0-devel, `kestrel-client --openxr` inside SLR4 |
| Network | Frame on the LAN over Wi-Fi, PC wired |
| Apps | OpenXR apps the wearer started on the PC |

The wearer connected from the lobby with the controller, twice. Both sessions streamed H.265 10-bit at 2704x2704 per eye and 120 Hz, with the headset's saved 50 Mbit/s per eye. The 8-bit fallback did not trigger.

## Sessions

| | First, 20:04 to 20:05 | Second, 20:05 to 20:12 |
|---|---|---|
| Foveation share | 1, none | 0.8 |
| Encoded and decoded picture per eye | 2704x2704 (decoded 2752x2704) | 2164x2164 (decoded 2176x2176) |
| GPU encode, p50 / p99 | 2.93 / 2.95 ms | 1.88 / 1.90 ms |
| Decode on the Frame, p50 / p99 | 2.98 / 4.74 ms | 2.09 / 3.23 ms |
| Commit to decoded, p50 / p99 | 12.21 / 16.72 ms | 9.02 / 12.93 ms |
| Commit to presented, p50 / p99 | 23.03 / 26.72 ms | 20.01 / 22.81 ms |

Each value is the median over the session's 5 s telemetry windows: 12 in the first session, 80 in the second. Both sessions ran at 120 fps. Loss had a median of 0.10% per window and reached 3.7% in one. The eyes asked to recover 617 times over both sessions, and the encoders sent 554 recovery frames.

## Eye tracking

In the second session the band followed the gaze from 20:05:44 to 20:06:23 and from 20:07:03 to 20:12:07, with a drop of under a second at 20:05:54. From 20:06:23 to 20:07:03, while the wearer moved the fixed gaze in the lobby, no gaze came and the band held the fixed center. The wearer also raised the fovea from 0.15 to 0.20 and moved the fixed gaze to 40 down and 10 left from the lobby.

## What the wearer saw

- 10-bit video looked good.
- At a share of 0.8 with the band following the eyes, the wearer did not notice foveation. The logs show that it was in effect, from the encoded size and the lower encode and decode times above.
- A lower share, the band's tint in the headset and the fixed center seen off-axis were not tried, so how far the softer periphery shows on the panel remains unchecked.
