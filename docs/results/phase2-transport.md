# Phase 2: pacing, adaptive parity and adaptive bitrate on the loopback harness

This file measures the three transport settings that phase 2 merged without measurements, on the harness of [phase2-baseline.md](phase2-baseline.md) with the reference-frame recovery of [phase2-recovery.md](phase2-recovery.md). Measured on 2026-11-24. The settings, all flags of `kestrel-session` ([session.md](../session.md)):

- `--pacing SHARE` spreads a frame of the bitrate's per-frame size over that share of the frame interval, 2.8 ms at 0.25 and 90 Hz. 0 sends each frame at once.
- `--min-parity` and `--max-parity` bound the parity each FEC block gets for the loss the client reports ([architecture.md](../architecture.md) section 5). Equal bounds fix it.
- `--adaptive-bitrate` sets each eye's encoder to the bitrate the delay-gradient controller allows ([architecture.md](../architecture.md) section 6), between 10 Mbit/s and the 50 Mbit/s of `--bitrate`.

Before this run the defaults were pacing 0, parity fixed at 0.1 and a fixed bitrate.

## Setup

The measure, the harness and the stream are those of the baseline: the share of display refreshes of both eyes that were frozen, `kestrel-session` with `hello_xr` at 2160x2160 per eye, 90 Hz, 50 Mbit/s per eye, encrypted, three 60 s runs per profile and setting with seeds 1 to 3, with `hello_xr`'s own frames (natural) and with frames padded to 69,444 bytes (padded). All 177 runs used commit `4faac57`, protocol 1.2, with `build/session` configured as `RelWithDebInfo`, which builds the session's Rust core with `--release`.

`kestrel-netsim` has a fifth profile since the baseline:

| Profile | Server to client | Client to server |
|---|---|---|
| `shallow-queue` | 200 Mbit/s rate limit with a 2 ms drop-tail queue (50 KB), 2 ms delay | 2 ms delay |

The link carries the padded stream's 114 Mbit/s, but its queue is shorter than a padded frame of both eyes sent at once (about 160 KB), so it drops what an unpaced frame puts above 50 KB. `bottleneck`'s 100 Mbit/s with a 20 ms queue is below the padded stream's rate.

No other measurement or build ran; the desktop session and its idle apps stayed open. The load average at the start of each run was 0.26 to 1.66 on 16 threads. By the baseline's contention rule, no run had a 5 s session window under 80 fps, and two had a client decode time above 10 ms averaged over one second (11.6 and 11.7 ms): padded `shallow-queue` with adaptive parity, seeds 1 and 3, runs in which the stream had broken down.

The clean floor is lower than in the earlier files, 0.06 to 0.07% against 0.22 to 0.31%, and commit to decoded 6.2 to 6.7 ms at p50 against 8.1 to 9.4 ms. The build type and load differ, so compare rows within this file only.

## Results

Means over three runs, with the least and greatest run for the corrupted share. Counts add both eyes over 60 s, 10,800 refreshes. Missing frames and lost in reassembly are as in [phase2-recovery.md](phase2-recovery.md). Dropped counts the relay's drops from server to client: random drops on the loss profiles, full-queue drops on `bottleneck` and `shallow-queue`. Encoder Mbit/s per eye is the median over each run's 5 s windows of the bitrate set on the encoder, which only `--adaptive-bitrate` changes. Commit to decoded is computed as in the baseline. Where the client showed no stream, it stopped after 10 s without a frame (`no frames for 10 s`); those runs have no corrupted share.

### Pacing

Padded frames, parity fixed at 0.1.

| Profile | Pacing | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Dropped, server to client | Encoder Mbit/s per eye | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|
| `clean` | 0 | 0.06 (0.04 to 0.11) | 7 | 0 | 0 | 0 | 50 | 6.69/8.03 |
| | 0.25 | 0.04 (0.02 to 0.06) | 4.3 | 0 | 0 | 0 | 50 | 8.80/10.13 |
| | 0.5 | 0.06 (0.06 to 0.07) | 6.7 | 0 | 0 | 0 | 50 | 11.37/12.57 |
| | 0, adaptive bitrate | 0.06 (0.06 to 0.06) | 6.7 | 0 | 0 | 0 | 50 | 6.68/7.96 |
| | 0.25, adaptive bitrate | 0.04 (0.04 to 0.05) | 4.3 | 0 | 0 | 0 | 50 | 8.69/10.14 |
| | 0.5, adaptive bitrate | 0.05 (0.04 to 0.06) | 5.3 | 0 | 0 | 0 | 50 | 11.25/12.58 |
| `loss-1` | 0 | 0.10 (0.07 to 0.12) | 10.3 | 0 | 0 | 6912 | 50 | 6.84/8.12 |
| | 0.25 | 0.08 (0.07 to 0.09) | 9 | 0 | 0 | 6912 | 50 | 8.97/10.28 |
| `loss-1-bursts` | 0 | 4.45 (4.06 to 4.65) | 480.3 | 474 | 428 | 13723 | 50 | 6.74/8.09 |
| | 0.25 | 4.31 (3.95 to 4.62) | 465.3 | 458.3 | 421.3 | 13720 | 50 | 8.89/10.27 |
| `bottleneck` | 0 | 78.93 (76.03 to 80.54) | 8538 | 8534.3 | 5398.3 | 87407 | 50 | 16.91/19.96 |
| | 0.25 | 78.36 (78.14 to 78.60) | 8482 | 8476 | 5407.3 | 87599 | 50 | 19.93/22.16 |
| | 0, adaptive bitrate | 1.57 (1.29 to 1.99) | 169.7 | 37 | 20 | 324 | 39.8 | 14.53/21.53 |
| | 0.25, adaptive bitrate | 1.89 (1.81 to 2.03) | 204 | 13 | 7.7 | 112 | 40.1 | 15.27/24.46 |
| `shallow-queue` | 0 | no stream | 0 | 0 | 1762.7 | 37715 | 50 | - |
| | 0.25 | 0.04 (0.02 to 0.06) | 4.7 | 0 | 2 | 31 | 50 | 11.82/13.74 |
| | 0.5 | 0.09 (0.08 to 0.09) | 9.3 | 0 | 0 | 0 | 50 | 13.55/14.73 |
| | 0, adaptive bitrate | 25.63 (1.38 to 38.22) | 2769 | 2758.7 | 1751.3 | 19587 | 33.9 | 9.49/11.76 |
| | 0.25, adaptive bitrate | 0.07 (0.06 to 0.08) | 7.7 | 0 | 2 | 31 | 49.2 | 11.79/13.66 |
| | 0.5, adaptive bitrate | 0.08 (0.05 to 0.11) | 9 | 0 | 0 | 0 | 50 | 13.54/14.72 |

Natural frames, parity fixed at 0.1. A natural frame is about a tenth of the bitrate's per-frame size, so it is spread over about a tenth of the time.

| Profile | Pacing | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Dropped, server to client | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|
| `clean` | 0 | 0.07 (0.05 to 0.09) | 7.3 | 0 | 0 | 0 | 6.22/7.55 |
| | 0.25 | 0.07 (0.05 to 0.09) | 8 | 0 | 0 | 0 | 6.42/7.80 |
| `loss-1` | 0 | 0.35 (0.32 to 0.39) | 37.7 | 28 | 22.3 | 769 | 6.25/7.60 |
| | 0.25 | 0.34 (0.30 to 0.41) | 37 | 28 | 22 | 761 | 6.44/7.83 |
| `loss-1-bursts` | 0 | 2.35 (2.20 to 2.55) | 254 | 246.7 | 185.7 | 1623 | 6.30/7.59 |
| | 0.25 | 2.44 (2.29 to 2.59) | 263 | 257.3 | 186.3 | 1598 | 6.36/7.83 |
| `bottleneck` | 0 | 0.09 (0.06 to 0.11) | 9.7 | 0 | 0 | 0 | 8.78/10.55 |
| | 0.25 | 0.08 (0.05 to 0.11) | 8.7 | 0 | 0 | 0 | 8.74/10.47 |
| `shallow-queue` | 0 | 0.07 (0.05 to 0.10) | 7.7 | 0 | 0 | 0 | 8.54/10.02 |
| | 0.25 | 0.06 (0.06 to 0.07) | 7 | 0 | 0 | 0 | 8.44/10.04 |

### Adaptive parity on random loss

Parity fixed at 0.1 against bounds of 0.05 and 0.5, unpaced, fixed bitrate.

| Profile | Frames, parity | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Dropped, server to client | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|
| `clean` | natural, 0.1 | 0.07 (0.05 to 0.09) | 7.3 | 0 | 0 | 0 | 6.22/7.55 |
| | natural, 0.05 to 0.5 | 0.07 (0.06 to 0.09) | 7.7 | 0 | 0 | 0 | 6.24/7.52 |
| | padded, 0.1 | 0.06 (0.04 to 0.11) | 7 | 0 | 0 | 0 | 6.69/8.03 |
| | padded, 0.05 to 0.5 | 0.05 (0.03 to 0.06) | 5.7 | 0 | 0 | 0 | 6.70/8.00 |
| `loss-1` | natural, 0.1 | 0.35 (0.32 to 0.39) | 37.7 | 28 | 22.3 | 769 | 6.25/7.60 |
| | natural, 0.05 to 0.5 | 0.08 (0.06 to 0.09) | 9 | 0.3 | 0.3 | 935 | 6.34/7.57 |
| | padded, 0.1 | 0.10 (0.07 to 0.12) | 10.3 | 0 | 0 | 6912 | 6.84/8.12 |
| | padded, 0.05 to 0.5 | 0.06 (0.04 to 0.07) | 6.3 | 0.3 | 0.3 | 6807 | 6.80/8.09 |
| `loss-1-bursts` | natural, 0.1 | 2.35 (2.20 to 2.55) | 254 | 246.7 | 185.7 | 1623 | 6.30/7.59 |
| | natural, 0.05 to 0.5 | 1.91 (1.79 to 2.15) | 206.7 | 197.7 | 134.7 | 2071 | 6.38/7.54 |
| | padded, 0.1 | 4.45 (4.06 to 4.65) | 480.3 | 474 | 428 | 13723 | 6.74/8.09 |
| | padded, 0.05 to 0.5 | 3.90 (3.72 to 4.00) | 421.3 | 415 | 372 | 14048 | 6.68/8.10 |

With pacing 0.25 and adaptive bitrate as well, padded `loss-1-bursts` had 3.46% (3.30 to 3.66) with adaptive parity against 4.28% (3.91 to 4.57) with parity fixed at 0.1.

### Adaptive parity on queue loss

Padded frames. Parity is the median over each run's 5 s windows of the parity ratio for a frame of the bitrate's size at the reported loss.

| Profile | Parity, pacing, bitrate | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Dropped, server to client | Encoder Mbit/s per eye | Parity | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|---|
| `bottleneck` | 0.1, 0, fixed | 78.93 (76.03 to 80.54) | 8538 | 8534.3 | 5398.3 | 87407 | 50 | 0.10 | 16.91/19.96 |
| | 0.05 to 0.5, 0, fixed | 77.02 (76.77 to 77.17) | 8334 | 8326.7 | 5409 | 336244 | 50 | 0.50 | 16.92/19.66 |
| | 0.1, 0.25, fixed | 78.36 (78.14 to 78.60) | 8482 | 8476 | 5407.3 | 87599 | 50 | 0.10 | 19.93/22.16 |
| | 0.05 to 0.5, 0.25, fixed | 77.47 (77.05 to 78.24) | 8377.7 | 8372 | 5404 | 336021 | 50 | 0.50 | 18.62/20.76 |
| | 0.1, 0.25, adaptive | 1.89 (1.81 to 2.03) | 204 | 13 | 7.7 | 112 | 40.1 | 0.11 | 15.27/24.46 |
| | 0.05 to 0.5, 0.25, adaptive | 2.06 (1.94 to 2.15) | 222.7 | 9 | 5 | 117 | 41.7 | 0.06 | 15.79/25.07 |
| `shallow-queue` | 0.1, 0, fixed | no stream | 0 | 0 | 1762.7 | 37715 | 50 | 0.10 | - |
| | 0.05 to 0.5, 0, fixed | no stream | | | 7970 | 341485 | 50 | 0.50 | |
| | 0.1, 0.25, fixed | 0.04 (0.02 to 0.06) | 4.7 | 0 | 2 | 31 | 50 | 0.10 | 11.82/13.74 |
| | 0.05 to 0.5, 0.25, fixed | 40.97 (40.73 to 41.18) | 4427.3 | 4423 | 4247.7 | 217432 | 50 | 0.50 | 9.80/14.24 |
| | 0.1, 0.25, adaptive | 0.07 (0.06 to 0.08) | 7.7 | 0 | 2 | 31 | 49.2 | 0.10 | 11.79/13.66 |
| | 0.05 to 0.5, 0.25, adaptive | 0.08 (0.07 to 0.08) | 8.7 | 0 | 2 | 3452 | 49.4 | 0.05 | 11.99/13.49 |

In the unpaced `shallow-queue` runs with adaptive parity, the client showed 9 to 15 frames per eye in seeds 1 and 3 and none in seed 2, and stopped in each after 10 s without a frame.

### Adaptive bitrate

Every profile, unpaced, parity fixed at 0.1.

| Profile | Frames, bitrate | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Dropped, server to client | Encoder Mbit/s per eye | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|
| `clean` | natural, fixed | 0.07 (0.05 to 0.09) | 7.3 | 0 | 0 | 0 | 50 | 6.22/7.55 |
| | natural, adaptive | 0.07 (0.05 to 0.10) | 7.3 | 0 | 0 | 0 | 50 | 6.28/7.59 |
| | padded, fixed | 0.06 (0.04 to 0.11) | 7 | 0 | 0 | 0 | 50 | 6.69/8.03 |
| | padded, adaptive | 0.06 (0.06 to 0.06) | 6.7 | 0 | 0 | 0 | 50 | 6.68/7.96 |
| `loss-1` | natural, fixed | 0.35 (0.32 to 0.39) | 37.7 | 28 | 22.3 | 769 | 50 | 6.25/7.60 |
| | natural, adaptive | 0.33 (0.30 to 0.40) | 36 | 25.3 | 21 | 771 | 50 | 6.34/7.59 |
| | padded, fixed | 0.10 (0.07 to 0.12) | 10.3 | 0 | 0 | 6912 | 50 | 6.84/8.12 |
| | padded, adaptive | 0.06 (0.04 to 0.08) | 6.7 | 0 | 0 | 6912 | 50 | 6.83/8.07 |
| `loss-1-bursts` | natural, fixed | 2.35 (2.20 to 2.55) | 254 | 246.7 | 185.7 | 1623 | 50 | 6.30/7.59 |
| | natural, adaptive | 2.44 (2.32 to 2.61) | 263.7 | 256.3 | 183.3 | 1621 | 50 | 6.24/7.65 |
| | padded, fixed | 4.45 (4.06 to 4.65) | 480.3 | 474 | 428 | 13723 | 50 | 6.74/8.09 |
| | padded, adaptive | 4.45 (4.02 to 4.71) | 480.7 | 473.7 | 426.7 | 13723 | 50 | 6.73/8.07 |
| `bottleneck` | natural, fixed | 0.09 (0.06 to 0.11) | 9.7 | 0 | 0 | 0 | 50 | 8.78/10.55 |
| | natural, adaptive | 0.09 (0.05 to 0.12) | 9.3 | 0 | 0 | 0 | 50 | 8.79/10.52 |
| | padded, fixed | 78.93 (76.03 to 80.54) | 8538 | 8534.3 | 5398.3 | 87407 | 50 | 16.91/19.96 |
| | padded, adaptive | 1.57 (1.29 to 1.99) | 169.7 | 37 | 20 | 324 | 39.8 | 14.53/21.53 |
| `shallow-queue` | natural, fixed | 0.07 (0.05 to 0.10) | 7.7 | 0 | 0 | 0 | 50 | 8.54/10.02 |
| | natural, adaptive | 0.08 (0.06 to 0.12) | 8.7 | 0 | 0 | 0 | 50 | 8.57/10.06 |
| | padded, fixed | no stream | 0 | 0 | 1762.7 | 37715 | 50 | - |
| | padded, adaptive | 25.63 (1.38 to 38.22) | 2769 | 2758.7 | 1751.3 | 19587 | 33.9 | 9.49/11.76 |

### Padded `loss-1` with keyframe recovery

[phase2-baseline.md](phase2-baseline.md) could not establish keyframe recovery on padded `loss-1`, as five of its six runs were contended. It was measured again with the baseline's code, from an archive of commit `bc58f52` built with the same tools and build type, after the runs above. Both rows are unpaced with parity fixed at 0.1.

| Recovery | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|
| keyframe, `bc58f52` | 0.07 (0.06 to 0.09) | 7.3 | 0 | 0 | 6.80/8.08 |
| reference, `4faac57` | 0.10 (0.07 to 0.12) | 10.3 | 0 | 0 | 6.84/8.12 |

None of the keyframe runs counts as contended; their load average at the start was 1.11 to 2.51, the highest right after the build. Parity rebuilt 2,360 to 2,424 frames per eye in each run and no frame was lost, so neither scheme had a frame to recover, and the ranges overlap.

Every run is in [phase2-transport.json](phase2-transport.json), which holds the `summary.json` of each invocation under the name of its output directory, with the session's flags in `session_args`. The keyframe runs are under `keyframe-padded-loss-1`; the archive had no git history, so their `commit` field was filled in by hand.

## Defaults

- **Pacing 0.25.** Unpaced, the padded stream did not start on `shallow-queue`. At 0.25 each run lost the first keyframe of each eye, which the session sent again, and no frame after it; at 0.5 none was lost. On every other profile and setting the ranges at 0 and 0.25 overlapped; the largest difference in means was on padded `bottleneck` with adaptive bitrate, 1.57 against 1.89%. It costs 2.1 ms at p50 from commit to decoded with padded frames and 0.2 ms with natural ones; 0.5 costs 4.7 ms. No 5 s window fell under 80 fps at either share, so the encoder threads kept up with the spread.
- **Parity stays fixed at 0.1.** With bounds of 0.05 and 0.5, corrupted refreshes fell on random loss (natural `loss-1` from 0.35 to 0.08%, `loss-1-bursts` from 2.35 to 1.91% natural and from 4.45 to 3.90% padded). On queue loss with a fixed bitrate, the parity rose to the 0.5 bound and added its own load: paced padded frames on `shallow-queue` went from 0.04 to 41% corrupted, at 23% loss in every window. With `--adaptive-bitrate` as well, the median parity stayed at 0.05 to 0.06, and on `shallow-queue` and `bottleneck` the ranges with the same bounds overlapped those with fixed parity. So adaptive parity waits until adaptive bitrate becomes the default, and the two should be tested together on Wi-Fi.
- **Adaptive bitrate stays opt-in.** It cut padded `bottleneck` from 78.93 to 1.57%. On `clean`, `loss-1`, `loss-1-bursts` and natural `bottleneck` and `shallow-queue`, its ranges overlapped those of a fixed bitrate. Unpaced on padded `shallow-queue` it did not find the loss: the rate settled with 2.2 to 5.1% loss per window, under the 10% the controller acts on, and the delay gradient lowered it 0 times, as the 2 ms queue adds at most 2 ms of delay. architecture.md section 6 keeps it opt-in until it has been measured on Wi-Fi, which these runs do not replace.

## Observations

- On padded `bottleneck` with adaptive bitrate, the session's send rate ranged from 84 to 101 Mbit/s over the 5 s windows, the delay gradient lowered it 22.7 times per run, and the encoders ran at 39.8 Mbit/s per eye. The 170 frozen refreshes per run came mostly from frames that arrived late, since only 37 frames were missing; after the first second they came in groups of up to 6 refreshes every 2 to 3 s, about as often as the controller lowered the rate.
- Unpaced, a padded frame of both eyes is about 160 KB, three times what `shallow-queue` holds. Every frame lost more shards than its parity covered. The first keyframe was among them, so the client had nothing to decode. With adaptive bitrate the encoders ran at about 34 Mbit/s per eye, which let frames through, but the queue still overflowed: 1.38% corrupted in seed 1 and 37 to 38% in seeds 2 and 3.
- Adaptive parity treats loss from a full queue as it treats random loss. With a fixed bitrate, queue loss raises parity, the extra shards fill the queue further, and the loss stays high. On `bottleneck`, parity at 0.5 nearly quadrupled the drops (336,000 against 87,000) for the same 77 to 79% corrupted.
- On padded `loss-1` and `clean`, no run lost more than 3 frames, and every run of every setting had 0.02 to 0.12% corrupted.
- Pacing made no measurable difference on random loss or bursts. The relay draws those drops per datagram, whatever the send timing, so none was expected.

## Not covered

- The Steam Frame and real Wi-Fi. The architecture's reason for pacing is the Wi-Fi queue, which none of these profiles models; `shallow-queue` is a wired queue with a fixed rate.
- Parity bounds other than 0.05 to 0.5, pacing shares other than 0, 0.25 and 0.5, and adaptive parity on natural frames with pacing or adaptive bitrate.
- Game streams. Padded frames are all the same size; a game's vary, and keyframes are larger.
- Three runs per profile and setting; the ranges are the least and greatest of the three.
