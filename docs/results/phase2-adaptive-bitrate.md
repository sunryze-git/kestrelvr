# Phase 2: adaptive bitrate as the default

2026-11-24. [phase2-frame.md](phase2-frame.md) kept adaptive bitrate opt-in for three reasons: on the Steam Frame's Wi-Fi the delay signals cut the rate 2 to 5 times a minute on a link that carried the full rate, a light stream stayed at `--min-bitrate` after the first cut, and adaptive parity had raised parity on queue loss at a fixed bitrate ([phase2-transport.md](phase2-transport.md)). This file measures which signal made the cuts, the changes made for each reason, and the result on the Frame and on the loopback harness. Every run's summary is in [phase2-adaptive-bitrate.json](phase2-adaptive-bitrate.json).

## Changes

| Commit | Change |
|---|---|
| `3a92b5d` | The session's 5 s `stream rate` line names the signals that lowered the rate: `causes=trend:N,queue:N,loss:N` ([session.md](../session.md#telemetry)). |
| `3dbf662` | The queue signal counts only once the one-way delay has stayed more than 10 ms above its least for 70 ms. Before, one group 15 ms above it was enough. |
| `39d9265` | Before the cut and the growth limit apply, the received rate is scaled up by the share of the allowed rate the server sent. A stream that uses the whole rate is cut to 85% of the received rate as before; a stream the app keeps below it is cut to 85% of its current rate and grows back to the most. |
| `29edd69` | The encoder takes the most bitrate even when it is within 1/32 of it, and the most send rate maps to exactly the most bitrate. Before, a rate that grew back left the encoder at 48.9 Mbit/s per eye. |
| `14987ef` | `--bitrate-mode`, `adaptive` or `fixed`, replaces `--adaptive-bitrate`, and `adaptive` is the default. The most parity is 0.5 in adaptive mode and the least, 0.1, in fixed mode. |
| `d9119ed` | The most parity is 0.1 in both modes again, after the `shallow-queue` runs under [Loopback](#padded-frames). |

## Setup

As in [phase2-frame.md](phase2-frame.md): `hello_xr` on the PC against `kestrel-session` (`RelWithDebInfo`), `kestrel-client --openxr --no-audio --frames 5400` inside SLR4 on the Frame, connected directly over Wi-Fi without the relay, H.265 at 2160x2160 per eye and 90 Hz, 50 Mbit/s per eye, pacing 0.25. The client binary was built from this branch with `cargo xtask frame-build`, named `kestrel-client`. Nobody wore the headset, so SteamVR kept the session `SYNCHRONIZED`, and missing frames (lost in reassembly or not decodable for a missing reference) are counted instead of corrupted refreshes. The Frame was on Wi-Fi 7 at 5745 MHz, 80 MHz wide, -49 to -50 dBm, 648.5 or 720.6 Mbit/s receive PHY rate (`iw dev wlan0 link` before each run).

The Frame runs used a session that also logged each delta of the trend line and each cut at debug level, which is not committed. The baseline runs used `3a92b5d` with that logging; the final runs used the code of `14987ef` with that logging, built before `3dbf662` and later were committed, so the JSON records every Frame run as `3a92b5d-dirty` and names each batch's code in its `controller` field. The logs are not kept: the JSON has each run's excursion counts, but the replayed queue cuts and the traced run below cannot be checked from it. Each run started with a 1-minute load average of 0.08 to 3.56 on 16 threads and stayed under 4.3; the session sent 89.7 fps or more in every 5 s window after the first. Columns marked "median of windows" give each run's median over its twelve 5 s windows, as the range across runs.

## Which signal cut the rate on Wi-Fi

Eight 60 s runs at `3a92b5d`, 15:18 to 15:28 UTC. Cuts are the session's `causes` at the last window. The queue signal made 56 of the 60 delay cuts.

| Frames, mode | Runs | Missing, % | Cuts per run: trend, queue, loss | Encoder Mbit/s per eye, median of windows (least) |
|---|---|---|---|---|
| padded, fixed | 3 | 0.63 (0.39 to 0.87) | 1, 7, 0; 0, 7, 0; 1, 4, 0 | 50 (50) |
| padded, adaptive | 3 | 0.71 (0.39 to 1.12) | 1, 6, 0; 1, 5, 1; 0, 12, 0 | 47.2 to 49.0 (35.9) |
| natural, fixed | 1 | 0.27 | 0, 8, 0 | 50 (50) |
| natural, adaptive | 1 | 0.04 | 0, 7, 0 | 10.1 (10.1) |

The client received 111.7 to 115.1 Mbit/s, median of windows, in the padded runs, with at most 1.56% loss in a window. The logged deltas show why the queue signal fired: Wi-Fi held a group back and then delivered the next ones at once. Over the eight runs the delay rose more than 15 ms above its least 85 times, by up to 59 ms. 45 of those were a single group, and the longest lasted 85 ms. Above 10 ms it rose 174 times, and 3 times stayed there 70 ms or more. In the fixed runs the controller does not change what is sent, so replaying the new queue rule over their deltas gives the queue cuts it would have made: 0, 0, 1 and 0 against 7, 7, 4 and 8.

With natural frames at `3a92b5d`, the encoder fell to 10.1 Mbit/s per eye within the first 10 s and stayed there.

## Fixed against adaptive on the Frame

Twelve 60 s runs with the changes, 15:58 to 16:13 UTC, fixed and adaptive alternating. The adaptive runs had parity 0.1 to 0.5, the default at `14987ef`, and reached at most 0.118. Means over the runs, with the least and greatest run.

| Frames, mode | Runs | Missing, % | Lost in reassembly | Cuts per run: trend, queue, loss | Encoder Mbit/s per eye, median of windows (least) | Received Mbit/s, median of windows | Loss %, median of windows (most) | Parity, most | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|---|
| padded, fixed | 3 | 2.43 (1.74 to 2.83) | 138.3 | 1, 0, 1; 1, 0, 0; 1, 0, 1 | 50 (50) | 114.5 to 114.8 | 0.09 to 0.48 (1.60) | 0.103 | 9.41/12.61 |
| padded, adaptive | 3 | 2.06 (1.83 to 2.39) | 118.7 | 1, 0, 0; 0, 0, 1; 1, 0, 1 | 50 (47.3) | 115.0 to 115.1 | 0.07 to 0.27 (1.61) | 0.118 | 9.40/12.62 |
| natural, fixed | 3 | 0.05 (0.04 to 0.07) | 3.0 | 1, 0, 0 in each | 50 (50) | 3.6 | 0.00 (0.54) | 0.103 | 6.67/10.00 |
| natural, adaptive | 3 | 0.02 (0.00 to 0.05) | 1.7 | 1, 0, 0; 0, 0, 0; 1, 0, 0 | 50 (47.3) | 3.6 | 0.00 (0.64) | 0.118 | 6.62/9.82 |

- The queue signal made no cut. The controller cut the rate 0 to 2 times per run, against 5 to 12 at `3a92b5d`.
- Each loss cut came in the first 5 s window. Later windows reported at most 1.61% loss, under the 10% at which loss cuts the rate. The first loss report covers every counter below its highest, so datagrams sent before the client was listening count as lost.
- Each of the 10 trend cuts came 6 to 7 s after the start of a wall-clock minute, after a group that arrived 24 to 54 ms late. In the run traced in full (natural, fixed, run 1), the four groups behind it arrived within 1 ms of it, and the smoothed trend crossed the threshold after the delay was back to 1.6 ms. Whatever stalls the link once a minute was not identified.
- With natural frames the encoder stayed at 50 Mbit/s per eye in every window but one or two after a trend cut, which averaged 47.3 to 48.9.
- Adaptive bitrate did not change missing frames measurably: the ranges overlap with both frame types.
- Wi-Fi was worse than in the baseline runs half an hour earlier: padded runs at a fixed bitrate missed 2.43% of frames against 0.63%, with more loss per window. The delay rose above 10 ms 3 to 6 times per run against 15 to 29, so the baseline runs tested the queue rule harder than these.

## Loopback

`cargo xtask loopback` on all profiles, three 60 s runs with seeds 1 to 3, as in [phase2-transport.md](phase2-transport.md), pacing 0.25, with the code of `14987ef` (`29edd69-dirty` in the JSON). Three configurations: the old defaults (`--bitrate-mode fixed`, parity 0.1), adaptive bitrate with parity fixed at 0.1 (`--max-parity 0.1`, the defaults since `d9119ed`), and the defaults of `14987ef` (adaptive bitrate, parity 0.1 to 0.5). Corrupted is the share of display refreshes frozen, means with the least and greatest run; counts add both eyes. Encoder bitrate and parity are each run's median 5 s window, averaged over the runs. Cuts are delay cuts per run with their causes. Load average at the start of each run: 0.22 to 2.16.

### Padded frames

| Profile | Configuration | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Dropped, server to client | Encoder Mbit/s per eye | Parity | Cuts: trend, queue | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|---|---|
| `clean` | fixed | 0.04 (0.03 to 0.06) | 4.7 | 0 | 0 | 0 | 50 | 0.103 | 0, 0 | 8.73/10.16 |
| | adaptive, parity 0.1 | 0.05 (0.04 to 0.06) | 5.3 | 0 | 0 | 0 | 50 | 0.103 | 0, 0 | 8.90/10.16 |
| | adaptive, parity 0.1 to 0.5 | 0.26 (0.09 to 0.35) | 27.7 | 0 | 0 | 0 | 50 | 0.103 | 0, 0 | 9.00/10.39 |
| `loss-1` | fixed | 0.06 (0.05 to 0.09) | 6.7 | 0 | 0 | 6911 | 50 | 0.103 | 0, 0 | 8.99/10.34 |
| | adaptive, parity 0.1 | 0.06 (0.04 to 0.07) | 6.3 | 0 | 0 | 6911 | 50 | 0.103 | 0, 0 | 8.89/10.28 |
| | adaptive, parity 0.1 to 0.5 | 0.09 (0.07 to 0.10) | 9.7 | 0 | 0 | 6912 | 50 | 0.103 | 0, 0 | 9.06/10.32 |
| `loss-1-bursts` | fixed | 4.29 (3.89 to 4.63) | 463.7 | 456.7 | 419.7 | 13720 | 50 | 0.103 | 0, 0 | 8.95/10.33 |
| | adaptive, parity 0.1 | 4.23 (3.82 to 4.52) | 457 | 452 | 417.3 | 13722 | 50 | 0.103 | 0, 0 | 8.78/10.29 |
| | adaptive, parity 0.1 to 0.5 | 3.52 (3.28 to 3.64) | 379.7 | 372 | 345.3 | 13961 | 49.7 | 0.121 | 0, 0 | 8.95/10.31 |
| `bottleneck` | fixed | 80.37 (79.85 to 81.41) | 8720.3 | 8707.3 | 5419 | 87763 | 50 | 0.103 | 0, 29 | 19.97/22.28 |
| | adaptive, parity 0.1 | 1.81 (1.61 to 2.03) | 195.3 | 16 | 10.7 | 170 | 40.2 | 0.106 | 0, 25 | 15.49/22.60 |
| | adaptive, parity 0.1 to 0.5 | 1.85 (1.78 to 1.94) | 199.7 | 15 | 9.3 | 226 | 40.3 | 0.111 | 0, 26 | 15.38/22.72 |
| `shallow-queue` | fixed | 0.06 (0.05 to 0.06) | 6 | 0 | 2 | 31 | 50 | 0.103 | 0, 0 | 11.83/13.76 |
| | adaptive, parity 0.1 | 0.07 (0.06 to 0.07) | 7.7 | 0 | 2 | 31 | 50 | 0.103 | 0, 0 | 11.87/13.76 |
| | adaptive, parity 0.1 to 0.5 | 0.07 (0.06 to 0.07) | 7.3 | 0 | 2 | 1639 | 50 | 0.103 | 0, 0 | 11.89/13.76 |

The three `clean` runs with parity 0.1 to 0.5 were the first after a build. Their frozen refreshes came one or two at a time throughout the runs, with no frame missing and no cut. Run again after the other configurations, three runs each gave 0.05% (0.04 to 0.07) with parity 0.1 to 0.5 and 0.06% (0.03 to 0.09) with the old defaults.

On `shallow-queue` each configuration lost the first keyframe of each eye, as in [phase2-transport.md](phase2-transport.md). The loss signal cut the rate once with parity 0.1 and 2 or 3 times with parity up to 0.5, all in the first 5 s window. With parity up to 0.5 the relay dropped 1639 datagrams per run against 31, with the same 2 frames lost in reassembly and none missing. The server sent 2275 to 3264 more datagrams per run than with parity 0.1, and the client's per-second line shows its FEC recovering 34 to 120 frames per eye in the first 3 s of each run and none later. This points to parity rising after the lost keyframe, its extra datagrams overflowing the 2 ms queue until it fell back, and FEC recovering what was dropped. Parity was not logged per second, so that sequence is inferred. The 5 s windows report loss and parity over their last second only, so they did not show it.

Three more padded `shallow-queue` runs with parity 0.1 to 0.5, at `2a3ec8d` later the same day (`recheck-new-padded` in the JSON), did not recover. In two of them parity settled at 0.22 and 0.24 and loss at 6.1 and 6.7% (medians of the 5 s windows), the send rate stayed at 126 Mbit/s, and the relay dropped 50997 and 50315 datagrams; the third dropped 2826 and settled at parity 0.103. The extra parity kept the 2 ms queue overflowing, and the controller never cut the rate: the loss stayed under its 10% limit, and a 2 ms queue cannot reach the 10 ms queue limit. FEC recovered the drops, so corrupted refreshes stayed at 0.08 to 0.11%. Three runs with parity at 0.1 right after them (`recheck-abrp01-padded`) dropped 31 or 32 datagrams. Load average at the start of these runs: 0.44 to 1.13.

### Natural frames

| Profile | Configuration | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Dropped, server to client | Encoder Mbit/s per eye | Parity | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|---|
| `clean` | fixed | 0.12 (0.10 to 0.16) | 13 | 0 | 0 | 0 | 50 | 0.103 | 6.50/7.90 |
| | adaptive, parity 0.1 | 0.11 (0.10 to 0.12) | 12.3 | 0 | 0 | 0 | 50 | 0.103 | 6.45/7.80 |
| | adaptive, parity 0.1 to 0.5 | 0.09 (0.06 to 0.10) | 9.7 | 0 | 0 | 0 | 50 | 0.103 | 6.45/7.85 |
| `loss-1` | fixed | 0.33 (0.30 to 0.36) | 36 | 25 | 19.7 | 754 | 50 | 0.103 | 6.52/7.87 |
| | adaptive, parity 0.1 | 0.34 (0.33 to 0.34) | 36.3 | 26.7 | 21 | 756 | 50 | 0.103 | 6.54/7.89 |
| | adaptive, parity 0.1 to 0.5 | 0.09 (0.06 to 0.11) | 9.3 | 0.3 | 0.3 | 916 | 50 | 0.103 | 6.48/7.86 |
| `loss-1-bursts` | fixed | 2.46 (2.21 to 2.76) | 266 | 256.7 | 184.3 | 1576 | 50 | 0.103 | 6.49/7.86 |
| | adaptive, parity 0.1 | 2.38 (2.21 to 2.67) | 257 | 248 | 181.3 | 1578 | 50 | 0.103 | 6.52/7.88 |
| | adaptive, parity 0.1 to 0.5 | 1.90 (1.74 to 2.17) | 205 | 196.7 | 136.7 | 2002 | 48.8 | 0.128 | 6.43/7.89 |
| `bottleneck` | fixed | 0.10 (0.09 to 0.13) | 11.3 | 0 | 0 | 0 | 50 | 0.103 | 8.77/10.58 |
| | adaptive, parity 0.1 | 0.12 (0.08 to 0.16) | 12.7 | 0 | 0 | 0 | 50 | 0.103 | 8.76/10.57 |
| | adaptive, parity 0.1 to 0.5 | 0.10 (0.08 to 0.11) | 10.3 | 0 | 0 | 0 | 50 | 0.103 | 8.81/10.54 |
| `shallow-queue` | fixed | 0.09 (0.07 to 0.10) | 9.7 | 0 | 0 | 0 | 50 | 0.103 | 8.58/10.12 |
| | adaptive, parity 0.1 | 0.10 (0.08 to 0.11) | 10.3 | 0 | 0 | 0 | 50 | 0.103 | 8.61/10.09 |
| | adaptive, parity 0.1 to 0.5 | 0.07 (0.06 to 0.09) | 8 | 0 | 0 | 0 | 50 | 0.103 | 8.56/10.11 |

No configuration cut the rate on any natural profile, and the encoder stayed at 50 Mbit/s per eye.

### The bottleneck against the old controller

Padded `bottleneck` with adaptive bitrate and parity 0.1, three runs each. The `3a92b5d` runs logged each delta at debug level.

| Controller | Corrupted, % | Frozen | Missing frames | Dropped | Cuts per run: trend, queue | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|
| `3a92b5d`, queue above 15 ms | 1.62 (1.50 to 1.72) | 175.3 | 17 | 176 | 6.3, 17.0 | 15.97/25.47 |
| queue above 12 ms for 100 ms | 2.49 (2.36 to 2.64) | 269.3 | 31 | 293 | 11.0, 17.0 | 16.11/26.73 |
| the same, received rate not scaled | 2.17 (1.86 to 2.51) | 234 | 43 | 401 | 15.7, 12.7 | 15.55/24.70 |
| queue above 10 ms for 70 ms | 1.69 (1.57 to 1.87) | 182.7 | 29 | 284 | 1.0, 24.0 | 15.70/23.86 |
| `14987ef` (as the second row of the table above) | 1.81 (1.61 to 2.03) | 195.3 | 16 | 170 | 0, 25 | 15.49/22.60 |

The first try, 12 ms for 100 ms, removed every queue cut on the Frame in three runs but let the queue sit higher on the bottleneck, where most frozen refreshes are late frames. Turning the scaling of the received rate off in a temporary build did not bring it back, so the persistence was the cause. 10 ms for 70 ms kept the bottleneck within the old controller's range in one set of three runs and within 0.2 points of its mean in the next, and replayed over the Frame's baseline deltas it cut once in eight runs. [phase2-transport.md](phase2-transport.md) had 1.89% (1.81 to 2.03) for the same profile and settings with the old controller.

## Defaults

- **Adaptive bitrate is the default.** On the loopback harness, with parity at 0.1, it cut padded `bottleneck` from 80.37 to 1.81%, and on every other profile its ranges overlapped those of a fixed bitrate. On the Frame's Wi-Fi it cut the rate 0 to 2 times a minute, against 5 to 12 before, kept `hello_xr`'s own frames at 50 Mbit/s per eye, and missed frames did not differ measurably from a fixed bitrate.
- **Parity stays at 0.1 in both modes.** With adaptive bitrate, a most of 0.5 cut natural `loss-1` from 0.34 to 0.09% and `loss-1-bursts` from 2.38 to 1.90% natural and 4.23 to 3.52% padded. On padded `shallow-queue` it turned the queue's loss into more parity and more loss, as it did with a fixed bitrate in [phase2-transport.md](phase2-transport.md), and in 2 of 6 runs stayed there for the whole minute at about 6% loss. A higher most needs the controller to react to loss that parity causes before it is the default.

## Not covered

- A Wi-Fi link that cannot carry the full rate. Every Frame run was near one access point, and adaptive bitrate's benefit there is shown only on the loopback harness.
- Game content whose frames fill part of the bitrate. The rule for a stream below its rate was measured with `hello_xr`'s 3.6 Mbit/s and with frames padded to the bitrate, not with anything in between.
- The once-a-minute stall behind the remaining trend cuts. WebRTC adds datagrams that arrive in a burst after a delay to the group before them, which would keep such a stall from moving the trend line; it is not implemented.
- Corrupted refreshes on the Frame, which need the runtime to render.
- Three runs per configuration, and one Frame position at two times of day half an hour apart, between which the Wi-Fi changed.
