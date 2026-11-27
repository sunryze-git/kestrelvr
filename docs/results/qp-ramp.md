# QP ramp

2026-11-27. This file measures what a QP ramp does to picture quality, encode time and frame sizes on the RX 9070 XT: the blocks of a rectangle around the frame's center are coded below rate control's QP, and the offset shrinks to 0 past the rectangle ([encode.md](../encode.md#qp-ramp)). Every run's `summary.json`, with the run's name added, is in [qp-ramp.json](qp-ramp.json).

## Setup

- RX 9070 XT, Mesa 26.3.1 (RADV), kernel 7.3.5-zen1. The Steam client was open and idle. No `kestrel-session` ran.
- The tool is `crates/kestrel-encode/examples/quality.rs` with `--qp-ramp OFFSET`, built with `--release` from `e199902` with this change. ffmpeg 9.0.2 (nixpkgs `ffmpeg-full`) decodes the stream and libvmaf 3.0.0 scores it, as in [foveation.md](foveation.md). Foveated frames are sampled back to 2160x2160 with the headset's Catmull-Rom filter ([reconstruction.md](reconstruction.md)).
- The clips are the text and film clips of [foveation.md](foveation.md): 2160x2160 at 90 fps, the first 300 frames.
- CBR with a 2-frame buffer and quality level 1, at 30 and 60 Mbit/s. 8-bit. H.265, except in the [AV1](#av1) section.
- Share 0.75 encodes 1620x1620 through the warp, with the band 0.15 of the eye to each side of the center. The ramp's rectangle is that band in the picture. Without foveation the rectangle reaches 0.15 of the frame to each side of the center. The offset shrinks to 0 over a quarter of the picture.
- The center is the frame's central third, 720x720 pixels, which holds the band.
- GPU encode is the encoder's timestamp query around one eye's encode. Send time is a P frame's bits over the bitrate. Each setting ran once.

## Results

VMAF 4K is `vmaf_4k_v0.6.1`. Mean and lowest percentile (p1) over the frames.

| Clip | Mbit/s | Share | Ramp | VMAF 4K center, mean / p1 | VMAF 4K whole, mean / p1 | PSNR-Y center dB | GPU encode ms p50 | p99 P frame send ms | Mbit/s sent |
|---|---|---|---|---|---|---|---|---|---|
| text | 30 | 0.75 | 0 | 99.01 / 95.83 | 83.34 / 77.65 | 49.06 | 1.34 | 13.6 | 30.3 |
| text | 30 | 0.75 | 4 | 99.50 / 97.49 | 83.30 / 77.79 | 49.75 | 1.37 | 13.9 | 30.4 |
| text | 30 | 0.75 | 8 | 99.78 / 98.53 | 83.20 / 77.71 | 50.23 | 1.38 | 13.9 | 30.4 |
| text | 30 | off | 0 | 98.22 / 93.01 | 97.62 / 93.07 | 49.09 | 2.24 | 15.6 | 30.5 |
| text | 30 | off | 4 | 99.01 / 95.55 | 97.76 / 93.35 | 50.57 | 2.30 | 15.6 | 30.3 |
| text | 30 | off | 8 | 99.51 / 97.13 | 97.80 / 93.45 | 51.97 | 2.30 | 15.8 | 30.2 |
| text | 60 | 0.75 | 0 | 99.81 / 98.69 | 84.91 / 80.22 | 50.26 | 1.35 | 14.4 | 60.4 |
| text | 60 | 0.75 | 4 | 99.95 / 99.38 | 84.88 / 80.26 | 50.62 | 1.38 | 14.2 | 60.6 |
| text | 60 | 0.75 | 8 | 99.99 / 99.79 | 84.83 / 80.32 | 50.82 | 1.38 | 14.2 | 60.6 |
| text | 60 | off | 0 | 99.22 / 96.02 | 98.98 / 95.98 | 51.07 | 2.24 | 15.2 | 60.9 |
| text | 60 | off | 4 | 99.69 / 97.90 | 99.07 / 96.14 | 52.72 | 2.31 | 15.3 | 60.6 |
| text | 60 | off | 8 | 99.91 / 99.00 | 99.12 / 96.28 | 54.30 | 2.31 | 15.4 | 60.4 |
| film | 30 | 0.75 | 0 | 99.17 / 97.94 | 97.41 / 95.98 | 49.67 | 1.37 | 12.4 | 19.2 |
| film | 30 | 0.75 | 4 | 99.20 / 97.98 | 97.42 / 96.03 | 49.65 | 1.40 | 12.6 | 19.3 |
| film | 30 | 0.75 | 8 | 99.23 / 98.17 | 97.43 / 96.09 | 49.67 | 1.40 | 11.3 | 19.4 |
| film | 30 | off | 0 | 98.95 / 97.53 | 99.40 / 98.26 | 49.63 | 2.26 | 13.3 | 21.8 |
| film | 30 | off | 4 | 99.11 / 98.26 | 99.45 / 98.45 | 49.76 | 2.33 | 14.0 | 22.1 |
| film | 30 | off | 8 | 99.12 / 98.19 | 99.46 / 98.55 | 49.76 | 2.33 | 15.1 | 22.1 |
| film | 60 | 0.75 | 0 | 98.85 / 97.37 | 97.08 / 95.66 | 48.22 | 1.39 | 8.4 | 19.2 |
| film | 60 | 0.75 | 4 | 98.84 / 97.34 | 97.08 / 95.58 | 48.23 | 1.42 | 10.8 | 19.3 |
| film | 60 | 0.75 | 8 | 98.89 / 97.42 | 97.12 / 95.66 | 48.48 | 1.42 | 10.6 | 19.4 |
| film | 60 | off | 0 | 99.02 / 97.39 | 99.42 / 98.19 | 49.44 | 2.31 | 16.3 | 24.5 |
| film | 60 | off | 4 | 99.19 / 97.88 | 99.48 / 98.29 | 49.43 | 2.37 | 14.6 | 25.0 |
| film | 60 | off | 8 | 99.18 / 97.75 | 99.48 / 98.33 | 49.45 | 2.37 | 15.9 | 24.9 |

## Findings

- On text, which fills the bitrate, a ramp of 8 raised the center's VMAF 4K mean from 99.01 to 99.78 at 30 Mbit/s with foveation, and its p1 from 95.83 to 98.53. Without foveation the mean went from 98.22 to 99.51 and the p1 from 93.01 to 97.13. At 60 Mbit/s with foveation the p1 went from 98.69 to 99.79.
- The whole frame's mean changed by 0.14 or less on text with foveation, and rose by 0.14 to 0.18 without it.
- The film clip needs about 20 of the 30 Mbit/s. Its scores moved by 0.17 or less in the center and 0.06 or less over the whole frame, and its stream grew by at most 0.5 Mbit/s.
- The stream stayed within 0.5 Mbit/s of the unramped one on text.
- GPU encode took 0.03 to 0.07 ms longer per eye at p50 with a ramp.
- The p99 P frame send time changed by 0.3 ms or less on text. On film the largest frames grew in two of the four settings: at 60 Mbit/s with foveation it went from 8.4 to 10.6 ms, and at 30 Mbit/s without foveation from 13.3 to 15.1 ms. A frame interval is 11.1 ms.
- An earlier form of the ramp raised the QP outside the rectangle by up to 8 and left the rectangle at rate control's QP. It gave text the same center scores. On film at 30 Mbit/s with foveation it lowered the whole frame's mean from 97.41 to 97.18 and the stream from 19.2 to 16.4 Mbit/s, because blocks were coded more coarsely although bitrate was left over. Its runs are not in the JSON file.

## AV1

The same runs in AV1 with `--av1`, at 30 Mbit/s. AV1 cannot encode 1620 pixels across, so the share is 0.8, 1728x1728. A QP step of the ramp counts as 6 steps of AV1's quantizer index.

| Clip | Share | Ramp | VMAF 4K center, mean / p1 | VMAF 4K whole, mean / p1 | GPU encode ms p50 | p99 P frame send ms | Mbit/s sent |
|---|---|---|---|---|---|---|---|
| text | 0.8 | 0 | 99.23 / 97.28 | 85.82 / 81.32 | 1.48 | 17.4 | 30.9 |
| text | 0.8 | 4 | 99.62 / 98.30 | 85.84 / 81.56 | 1.51 | 17.6 | 30.9 |
| text | 0.8 | 8 | 99.81 / 98.95 | 85.81 / 81.66 | 1.51 | 16.8 | 30.8 |
| text | 0.8 | 12 | 99.92 / 99.43 | 85.73 / 81.46 | 1.51 | 17.1 | 30.8 |
| text | off | 0 | 98.52 / 94.57 | 98.11 / 94.94 | 2.26 | 23.9 | 31.2 |
| text | off | 4 | 99.15 / 96.60 | 98.22 / 95.31 | 2.32 | 23.4 | 31.2 |
| text | off | 8 | 99.59 / 98.03 | 98.29 / 95.52 | 2.32 | 23.5 | 31.2 |
| text | off | 12 | 99.82 / 98.94 | 98.30 / 95.59 | 2.32 | 23.2 | 31.2 |
| film | 0.8 | 0 | 98.46 / 96.02 | 97.14 / 94.60 | 1.49 | 13.1 | 18.1 |
| film | 0.8 | 4 | 99.11 / 97.34 | 97.04 / 95.17 | 1.52 | 19.2 | 24.3 |
| film | 0.8 | 8 | 98.90 / 97.50 | 96.79 / 94.49 | 1.52 | 30.9 | 24.5 |
| film | 0.8 | 12 | 98.98 / 97.39 | 96.69 / 93.96 | 1.52 | 40.6 | 25.7 |

- On text a ramp of 8 raised the center's mean from 99.23 to 99.81 with foveation and from 98.52 to 99.59 without it, about what it did in H.265. The stream's size and its p99 send time stayed.
- On film the ramp made the large frames larger. Without a ramp every other frame of the film stream was already more than twice the median frame. With a ramp of 8 the p99 P frame went from 50 to 116 kB, 13.1 to 30.9 ms of send time, and the stream from 18.1 to 24.5 Mbit/s. A frame's share of 30 Mbit/s at 90 Hz is 42 kB. The whole frame's mean fell from 97.14 to 96.79.
- At 2 Mbit/s on the GPU test's content, an AV1 stream with a ramp of 10 was 514 kB a second against 362 kB without one. H.265 held 253 and 256 kB.

## Default

The session uses a ramp of 8 on foveated H.265 streams ([session.md](../session.md#foveation)). It gave text most of the gain measured here, and the film clip lost nothing. AV1 streams get a ramp only with `--av1-qp-ramp`, since RADV's AV1 rate control let frames grow past their share of the bitrate with one.

## Not measured

- How the ramp looks in the headset, with the band following the eyes.
- Ramps above 8 in this form, and other lengths than a quarter of the picture.
- Game content, 10-bit and 120 Hz.
- AV1 at 60 Mbit/s, at other shares, and with another count of quantizer index steps per QP step.
- Repeated runs.
