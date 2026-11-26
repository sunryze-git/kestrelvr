# Encoder picture quality

2026-11-25. This file measures what the encoder's quality level, rate control mode, rate control buffer and bitrate do to picture quality, GPU time and frame sizes on the RX 9070 XT. The options are those of `Config` in `kestrel-encode` and the session flags `--quality-level`, `--rate-control`, `--vbr-peak` and `--rate-buffer` ([encode.md](../encode.md), [session.md](../session.md)). Every run's `summary.json`, with the run's name added, is in [encoder-quality.json](encoder-quality.json).

## Setup

- RX 9070 XT, Mesa 26.3.1 (RADV), kernel 7.3.5-zen1.
- The tool is `crates/kestrel-encode/examples/quality.rs` ([encode.md](../encode.md#picture-quality)), built with `--release` from the sources of `35d6989`. It uploads each source frame, converts it to NV12 with the encoder's shader and encodes it with Vulkan Video, as the session does for one eye. ffmpeg 9.0.2 (nixpkgs `ffmpeg-full`) decodes the stream, and libvmaf 3.0.0 scores every frame against the source converted to YUV 4:2:0, BT.709 full range, by the CPU function the GPU tests use. The scores therefore measure compression alone.
- libvmaf runs two models: `vmaf_4k_v0.6.1` (VMAF 4K in the tables) and `vmaf_v0.6.1` (VMAF), plus luma PSNR and SSIM. The tables give the mean, the 1st percentile (p1) and the lowest frame (min).
- Each clip is 10 s of 2160x2160 frames at 120 and at 90 fps, stored as FFV1, so 1200 or 900 frames per run.
- GPU encode is the encoder's timestamp query around one eye's encode. The conversion took 0.014 to 0.032 ms per frame at p50.
- Send time is a P frame's bits divided by the configured bitrate: how long the frame takes on a link that carries exactly that bitrate. A frame interval is 8.3 ms at 120 Hz and 11.1 ms at 90 Hz.
- Mbit/s is the stream's size over the clip's length. The encoder removes RADV's filler data, so this is what the session would send.
- Each setting ran once. 152 runs in three phases, from the plans of `/tmp/kvr-quality/scripts`: A (48 runs: levels 0 to 3 with CBR and a 1-frame buffer, and with VBR 2x and a 2-frame buffer, at 50 Mbit/s), B (56 runs: buffers of 1, 2 and 4 frames and VBR peaks of 1.5x and 2x at 50 Mbit/s) and C (48 runs: bitrates from 20 to 120 Mbit/s and the 2704x2704 clip). A and B ran one run at a time. C ran four at a time, so its GPU times were measured on a shared GPU and are left out of the tables. Frame sizes and scores come from the stream and are not timed. Text and game runs in phases A and B that differ only in the VBR peak produced the same size for every frame, so the encoder's output repeated from run to run.
- Before and after each run the sweep checked for a running `kestrel-session`, Steam game or clip render. Only four phase C runs list one, and those matches are probably the other three sweeps' own `pgrep` commands, whose command lines contain the patterns.
- An independent check: the tool's run of text at 120 Hz, 50 Mbit/s, level 0, CBR with a 1-frame buffer scored a VMAF 4K mean of 96.18. ffmpeg alone, with its own BT.709 full-range conversion of the source and the same stream, scored 96.17 with the frames aligned and 61.94 with the stream shifted by one frame. The stream was 61,396,140 bytes over 1200 frames, 49.1 Mbit/s.

## Clips

- **text**: three pages captured by headless Chromium 158 at 2 device pixels per CSS pixel: a terminal with `git log --stat` output, this repository's architecture document styled as a code-hosting page, and a game inventory menu. They hang in a world-locked layout on a dark background, viewed along a synthetic head trace at 2160/105 pixels per degree, about 20.6, and resampled bilinearly. The trace drifts slowly as a sum of sinusoids, has a small tremor, and makes four head turns of about 20 degrees in 0.6 s each. The turns peak near 55 degrees per second. The 2704x2704 version shows the same layout at 2704/2160 times the pixel density.
- **detail**: 10 s from 0:28 of *Tears of Steel* in 4K (`tearsofsteel_4k.mov` from `download.blender.org/demo/movies/ToS/`), (CC) Blender Foundation, mango.blender.org, licensed CC BY 3.0. The centre square of the 3840x1714 frames is scaled by 1.35 with Lanczos filtering. Each output frame shows the film's current 24 fps frame, moved by the head trace at a quarter of its amplitude and without the turns.
- **game**: a three.js r170 scene rendered frame by frame in headless Chromium 158 through ANGLE on Vulkan (RADV): a paved street with crates, fences, lamp posts with cables, signs and building facades, soft shadows, MSAA, fog and a HUD overlay. The camera has a 100 degree field of view, walks forward at 0.6 units per second and turns along the full head trace.

## Quality level

50 Mbit/s, CBR with a 1-frame buffer. Phase A.

| Clip | Hz | Level | VMAF 4K mean / p1 / min | VMAF mean | PSNR-Y dB | GPU encode ms p50 / p99 | p99 P frame send ms | Mbit/s |
|---|---|---|---|---|---|---|---|---|
| text | 120 | 0 | 96.18 / 93.83 / 86.39 | 93.90 | 37.39 | 1.85 / 2.33 | 9.3 | 49.1 |
| text | 120 | 1 | 96.54 / 94.31 / 89.51 | 94.37 | 37.60 | 2.25 / 2.83 | 9.5 | 49.1 |
| text | 120 | 2 | 97.31 / 95.20 / 89.88 | 95.37 | 38.09 | 7.43 / 7.89 | 9.5 | 49.2 |
| text | 120 | 3 | 97.47 / 95.37 / 90.13 | 95.59 | 38.30 | 19.41 / 19.64 | 9.4 | 49.2 |
| text | 90 | 0 | 97.45 / 95.24 / 91.23 | 95.84 | 38.60 | 1.86 / 2.62 | 12.8 | 49.1 |
| text | 90 | 1 | 97.79 / 95.63 / 93.77 | 96.28 | 38.88 | 2.26 / 2.96 | 13.0 | 49.1 |
| text | 90 | 2 | 98.38 / 96.56 / 93.90 | 97.02 | 39.49 | 7.13 / 7.88 | 12.9 | 49.1 |
| text | 90 | 3 | 98.53 / 96.65 / 94.12 | 97.22 | 39.77 | 19.64 / 20.07 | 12.9 | 49.1 |
| detail | 120 | 0 | 98.00 / 96.30 / 93.42 | 94.83 | 44.71 | 1.87 / 2.51 | 15.5 | 51.4 |
| detail | 120 | 1 | 98.03 / 96.37 / 93.47 | 94.87 | 44.70 | 2.52 / 3.00 | 15.8 | 51.5 |
| detail | 120 | 2 | 98.30 / 96.69 / 93.67 | 95.22 | 44.93 | 7.42 / 7.84 | 15.7 | 51.6 |
| detail | 120 | 3 | 98.39 / 96.82 / 93.66 | 95.34 | 45.00 | 18.65 / 19.19 | 15.6 | 51.5 |
| detail | 90 | 0 | 98.23 / 96.80 / 95.55 | 95.18 | 45.02 | 1.87 / 1.89 | 21.2 | 51.2 |
| detail | 90 | 1 | 98.26 / 96.87 / 95.48 | 95.23 | 45.01 | 2.26 / 2.81 | 21.2 | 51.3 |
| detail | 90 | 2 | 98.51 / 97.16 / 95.67 | 95.56 | 45.25 | 7.14 / 7.74 | 21.1 | 51.5 |
| detail | 90 | 3 | 98.61 / 97.30 / 95.70 | 95.68 | 45.33 | 18.77 / 19.50 | 21.2 | 51.4 |
| game | 120 | 0 | 99.33 / 98.35 / 90.91 | 97.71 | 43.27 | 1.86 / 1.87 | 8.2 | 46.4 |
| game | 120 | 1 | 99.36 / 98.38 / 91.62 | 97.74 | 43.43 | 2.27 / 2.27 | 8.3 | 46.3 |
| game | 120 | 2 | 99.57 / 98.79 / 92.43 | 98.03 | 44.00 | 7.14 / 7.14 | 8.2 | 46.4 |
| game | 120 | 3 | 99.64 / 98.89 / 92.98 | 98.14 | 44.23 | 19.45 / 19.52 | 8.3 | 46.4 |
| game | 90 | 0 | 99.75 / 98.94 / 93.80 | 98.57 | 44.40 | 1.86 / 1.88 | 11.0 | 46.7 |
| game | 90 | 1 | 99.78 / 98.97 / 94.57 | 98.61 | 44.58 | 2.27 / 2.28 | 11.0 | 46.5 |
| game | 90 | 2 | 99.91 / 99.31 / 94.97 | 98.85 | 45.26 | 7.14 / 7.14 | 11.0 | 46.7 |
| game | 90 | 3 | 99.93 / 99.37 / 95.47 | 98.91 | 45.51 | 19.38 / 19.47 | 11.0 | 46.7 |

## Rate control

50 Mbit/s, quality level 1. VBR 1.5x and 2x set the peak to 1.5 and 2 times the bitrate. The buffer is the rate control buffer in frame intervals. Phases A and B.

| Clip | Hz | Rate control | Buffer | VMAF 4K mean / p1 / min | PSNR-Y dB | P frame bytes p50 / p99 / max | p99 P frame send ms | Mbit/s |
|---|---|---|---|---|---|---|---|---|
| text | 120 | CBR | 1 | 96.54 / 94.31 / 89.51 | 37.60 | 51,181 / 59,260 / 65,543 | 9.5 | 49.1 |
| text | 120 | CBR | 2 | 96.57 / 94.40 / 94.07 | 37.62 | 51,365 / 59,219 / 65,662 | 9.5 | 49.4 |
| text | 120 | CBR | 4 | 96.60 / 94.37 / 94.11 | 37.65 | 51,702 / 59,735 / 65,511 | 9.6 | 49.6 |
| text | 120 | VBR 1.5x | 1 | 96.81 / 93.83 / 93.26 | 37.94 | 50,638 / 117,791 / 151,795 | 18.8 | 51.9 |
| text | 120 | VBR 1.5x | 2 | 96.81 / 94.00 / 93.12 | 37.95 | 50,700 / 115,724 / 151,576 | 18.5 | 52.0 |
| text | 120 | VBR 1.5x | 4 | 96.84 / 93.74 / 93.25 | 37.99 | 51,089 / 118,196 / 135,644 | 18.9 | 52.5 |
| text | 120 | VBR 2x | 1 | 96.81 / 93.83 / 93.26 | 37.94 | 50,638 / 117,791 / 151,795 | 18.8 | 51.9 |
| text | 120 | VBR 2x | 2 | 96.81 / 94.00 / 93.12 | 37.95 | 50,700 / 115,724 / 151,576 | 18.5 | 52.0 |
| text | 120 | VBR 2x | 4 | 96.84 / 93.74 / 93.25 | 37.99 | 51,089 / 118,196 / 135,644 | 18.9 | 52.5 |
| text | 90 | CBR | 1 | 97.79 / 95.63 / 93.77 | 38.88 | 68,114 / 81,553 / 91,978 | 13.0 | 49.1 |
| text | 90 | CBR | 2 | 97.81 / 95.60 / 95.27 | 38.91 | 68,349 / 81,070 / 89,901 | 13.0 | 49.3 |
| text | 90 | CBR | 4 | 97.83 / 95.64 / 95.26 | 38.94 | 68,644 / 81,524 / 99,051 | 13.0 | 49.6 |
| text | 90 | VBR 1.5x | 1 | 97.98 / 95.20 / 94.40 | 39.24 | 69,490 / 136,767 / 154,207 | 21.9 | 52.0 |
| text | 90 | VBR 1.5x | 2 | 97.98 / 95.31 / 94.47 | 39.25 | 68,926 / 138,565 / 158,545 | 22.2 | 52.1 |
| text | 90 | VBR 1.5x | 4 | 98.00 / 95.26 / 94.41 | 39.29 | 70,969 / 135,358 / 160,393 | 21.7 | 52.6 |
| text | 90 | VBR 2x | 1 | 97.98 / 95.20 / 94.40 | 39.24 | 69,490 / 136,767 / 154,207 | 21.9 | 52.0 |
| text | 90 | VBR 2x | 2 | 97.98 / 95.31 / 94.47 | 39.25 | 68,926 / 138,565 / 158,545 | 22.2 | 52.1 |
| text | 90 | VBR 2x | 4 | 98.00 / 95.26 / 94.41 | 39.29 | 70,969 / 135,358 / 160,393 | 21.7 | 52.6 |
| detail | 120 | CBR | 1 | 98.03 / 96.37 / 93.47 | 44.70 | 51,191 / 98,508 / 108,269 | 15.8 | 51.5 |
| detail | 120 | CBR | 2 | 98.04 / 96.37 / 94.80 | 44.71 | 51,108 / 97,980 / 108,868 | 15.7 | 51.5 |
| detail | 120 | CBR | 4 | 98.04 / 96.41 / 94.79 | 44.71 | 50,639 / 98,394 / 110,353 | 15.7 | 51.6 |
| detail | 120 | VBR 1.5x | 1 | 99.39 / 98.06 / 97.51 | 48.33 | 17,095 / 531,452 / 603,380 | 85.0 | 97.8 |
| detail | 120 | VBR 1.5x | 2 | 99.18 / 97.44 / 96.46 | 47.79 | 15,852 / 517,598 / 571,851 | 82.8 | 96.3 |
| detail | 120 | VBR 1.5x | 4 | 99.18 / 97.44 / 96.46 | 47.79 | 15,852 / 517,598 / 571,851 | 82.8 | 96.3 |
| detail | 120 | VBR 2x | 1 | 99.12 / 98.02 / 97.60 | 47.47 | 15,884 / 484,088 / 552,175 | 77.5 | 90.5 |
| detail | 120 | VBR 2x | 2 | 98.81 / 97.64 / 97.49 | 46.67 | 13,105 / 432,539 / 518,795 | 69.2 | 91.0 |
| detail | 120 | VBR 2x | 4 | 98.81 / 97.64 / 97.49 | 46.67 | 13,105 / 432,539 / 518,795 | 69.2 | 91.0 |
| detail | 90 | CBR | 1 | 98.26 / 96.87 / 95.48 | 45.01 | 68,572 / 132,750 / 151,731 | 21.2 | 51.3 |
| detail | 90 | CBR | 2 | 98.27 / 96.90 / 95.82 | 45.01 | 68,641 / 132,497 / 149,660 | 21.2 | 51.3 |
| detail | 90 | CBR | 4 | 98.26 / 96.90 / 95.82 | 45.01 | 68,666 / 132,321 / 149,397 | 21.2 | 51.4 |
| detail | 90 | VBR 1.5x | 1 | 99.40 / 97.59 / 96.69 | 48.28 | 26,568 / 611,251 / 652,448 | 97.8 | 93.7 |
| detail | 90 | VBR 1.5x | 2 | 99.43 / 97.22 / 96.63 | 48.38 | 25,801 / 606,882 / 650,633 | 97.1 | 94.5 |
| detail | 90 | VBR 1.5x | 4 | 99.48 / 97.88 / 97.11 | 48.53 | 25,163 / 614,305 / 652,307 | 98.3 | 96.7 |
| detail | 90 | VBR 2x | 1 | 99.29 / 97.12 / 96.61 | 48.01 | 36,242 / 597,119 / 686,644 | 95.5 | 91.9 |
| detail | 90 | VBR 2x | 2 | 99.33 / 97.02 / 96.57 | 48.13 | 36,489 / 614,345 / 701,010 | 98.3 | 93.1 |
| detail | 90 | VBR 2x | 4 | 99.42 / 97.50 / 96.99 | 48.32 | 36,268 / 623,265 / 685,941 | 99.7 | 96.5 |
| game | 120 | CBR | 1 | 99.36 / 98.38 / 91.62 | 43.43 | 48,148 / 52,029 / 66,186 | 8.3 | 46.3 |
| game | 120 | CBR | 2 | 99.38 / 98.42 / 95.68 | 43.45 | 48,409 / 52,001 / 65,348 | 8.3 | 46.5 |
| game | 120 | CBR | 4 | 99.40 / 98.51 / 96.56 | 43.49 | 48,925 / 52,510 / 64,346 | 8.4 | 47.0 |
| game | 120 | VBR 1.5x | 1 | 99.55 / 98.55 / 98.29 | 44.22 | 51,360 / 153,179 / 178,643 | 24.5 | 51.6 |
| game | 120 | VBR 1.5x | 2 | 99.57 / 98.64 / 98.25 | 44.26 | 51,399 / 157,769 / 180,632 | 25.2 | 51.9 |
| game | 120 | VBR 1.5x | 4 | 99.57 / 98.61 / 98.49 | 44.27 | 51,687 / 152,958 / 180,207 | 24.5 | 52.0 |
| game | 120 | VBR 2x | 1 | 99.55 / 98.55 / 98.29 | 44.22 | 51,360 / 153,179 / 178,643 | 24.5 | 51.6 |
| game | 120 | VBR 2x | 2 | 99.57 / 98.64 / 98.25 | 44.26 | 51,399 / 157,769 / 180,632 | 25.2 | 51.9 |
| game | 120 | VBR 2x | 4 | 99.57 / 98.61 / 98.49 | 44.27 | 51,687 / 152,958 / 180,207 | 24.5 | 52.0 |
| game | 90 | CBR | 1 | 99.78 / 98.97 / 94.57 | 44.58 | 64,556 / 68,590 / 86,874 | 11.0 | 46.5 |
| game | 90 | CBR | 2 | 99.79 / 98.99 / 96.95 | 44.61 | 64,706 / 69,246 / 73,240 | 11.1 | 46.7 |
| game | 90 | CBR | 4 | 99.79 / 99.01 / 96.95 | 44.65 | 65,234 / 69,867 / 81,910 | 11.2 | 47.1 |
| game | 90 | VBR 1.5x | 1 | 99.89 / 99.14 / 98.81 | 45.55 | 72,543 / 120,876 / 130,141 | 19.3 | 53.9 |
| game | 90 | VBR 1.5x | 2 | 99.89 / 99.14 / 98.82 | 45.56 | 72,588 / 121,368 / 132,653 | 19.4 | 54.0 |
| game | 90 | VBR 1.5x | 4 | 99.90 / 99.17 / 98.83 | 45.61 | 73,197 / 121,713 / 128,701 | 19.5 | 54.5 |
| game | 90 | VBR 2x | 1 | 99.89 / 99.14 / 98.81 | 45.55 | 72,543 / 120,876 / 130,141 | 19.3 | 53.9 |
| game | 90 | VBR 2x | 2 | 99.89 / 99.14 / 98.82 | 45.56 | 72,588 / 121,368 / 132,653 | 19.4 | 54.0 |
| game | 90 | VBR 2x | 4 | 99.90 / 99.17 / 98.83 | 45.61 | 73,197 / 121,713 / 128,701 | 19.5 | 54.5 |


## Bitrate

CBR at quality level 0 with a 1-frame buffer, the session's current default, and at level 1 with a 2-frame buffer. The send time and stream columns give both, level 0 first. 20, 40 and 48 Mbit/s ran on text alone, 48 at 120 Hz alone. Phase C apart from 50 Mbit/s, so no GPU times.

| Clip | Hz | Mbit/s | Level 0, 1 frame: VMAF 4K mean / p1 / min | Level 1, 2 frames: VMAF 4K mean / p1 / min | p99 P frame send ms | Stream Mbit/s |
|---|---|---|---|---|---|---|
| text | 120 | 20 | 93.05 / 90.23 / 67.63 | 93.58 / 90.90 / 77.48 | 9.6 / 9.9 | 19.6 / 19.7 |
| text | 120 | 30 | 94.47 / 91.93 / 76.55 | 94.91 / 92.37 / 85.89 | 9.6 / 9.8 | 29.5 / 29.6 |
| text | 120 | 40 | 95.45 / 93.09 / 82.28 | 95.85 / 93.55 / 91.68 | 9.4 / 9.7 | 39.3 / 39.5 |
| text | 120 | 48 | 96.05 / 93.71 / 85.81 | 96.44 / 94.26 / 93.96 | 9.5 / 9.7 | 47.2 / 47.4 |
| text | 120 | 50 | 96.18 / 93.83 / 86.39 | 96.57 / 94.40 / 94.07 | 9.3 / 9.5 | 49.1 / 49.4 |
| text | 120 | 80 | 97.68 / 95.52 / 93.45 | 98.00 / 95.99 / 95.79 | 9.4 / 9.5 | 78.6 / 79.0 |
| text | 120 | 120 | 98.86 / 96.99 / 96.67 | 99.09 / 97.44 / 97.19 | 9.4 / 9.4 | 118.0 / 118.6 |
| text | 90 | 20 | 94.50 / 91.87 / 73.82 | 94.99 / 92.46 / 83.89 | 13.4 / 13.9 | 19.6 / 19.7 |
| text | 90 | 30 | 95.85 / 93.42 / 82.28 | 96.30 / 93.93 / 91.96 | 13.1 / 13.1 | 29.4 / 29.6 |
| text | 90 | 40 | 96.77 / 94.37 / 87.63 | 97.17 / 94.88 / 94.56 | 12.8 / 13.1 | 39.2 / 39.4 |
| text | 90 | 50 | 97.45 / 95.24 / 91.23 | 97.81 / 95.60 / 95.27 | 12.8 / 13.0 | 49.1 / 49.3 |
| text | 90 | 80 | 98.79 / 96.98 / 95.89 | 99.06 / 97.26 / 97.04 | 12.8 / 12.8 | 78.6 / 79.0 |
| text | 90 | 120 | 99.68 / 98.39 / 97.77 | 99.83 / 98.70 / 98.48 | 12.7 / 12.7 | 117.7 / 118.3 |
| detail | 120 | 30 | 97.25 / 95.06 / 87.73 | 97.27 / 95.07 / 92.97 | 15.2 / 14.2 | 29.8 / 30.0 |
| detail | 120 | 50 | 98.00 / 96.30 / 93.42 | 98.04 / 96.37 / 94.80 | 15.5 / 15.7 | 51.4 / 51.5 |
| detail | 120 | 80 | 98.62 / 97.23 / 96.13 | 98.61 / 97.25 / 96.20 | 15.2 / 14.7 | 81.7 / 81.5 |
| detail | 120 | 120 | 99.32 / 98.13 / 97.53 | 99.33 / 98.12 / 97.60 | 22.3 / 20.9 | 116.6 / 118.4 |
| detail | 90 | 30 | 97.54 / 95.61 / 91.51 | 97.56 / 95.69 / 93.88 | 21.6 / 21.8 | 31.1 / 31.2 |
| detail | 90 | 50 | 98.23 / 96.80 / 95.55 | 98.27 / 96.90 / 95.82 | 21.2 / 21.2 | 51.2 / 51.3 |
| detail | 90 | 80 | 98.87 / 97.60 / 96.86 | 98.88 / 97.68 / 96.98 | 20.1 / 20.2 | 81.8 / 82.1 |
| detail | 90 | 120 | 99.55 / 98.61 / 98.30 | 99.58 / 98.69 / 98.24 | 28.5 / 28.5 | 115.8 / 117.4 |
| game | 120 | 30 | 98.51 / 97.26 / 83.52 | 98.59 / 97.24 / 90.35 | 8.2 / 8.2 | 27.9 / 28.0 |
| game | 120 | 50 | 99.33 / 98.35 / 90.91 | 99.38 / 98.42 / 95.68 | 8.2 / 8.3 | 46.4 / 46.5 |
| game | 120 | 80 | 99.82 / 99.28 / 95.01 | 99.87 / 99.37 / 97.38 | 8.2 / 8.2 | 74.9 / 74.9 |
| game | 120 | 120 | 99.98 / 99.77 / 97.28 | 100.00 / 99.90 / 97.91 | 8.2 / 8.3 | 111.1 / 111.3 |
| game | 90 | 30 | 99.16 / 97.94 / 88.29 | 99.22 / 98.05 / 93.94 | 11.0 / 11.0 | 27.9 / 28.0 |
| game | 90 | 50 | 99.75 / 98.94 / 93.80 | 99.79 / 98.99 / 96.95 | 11.0 / 11.1 | 46.7 / 46.7 |
| game | 90 | 80 | 99.97 / 99.69 / 96.79 | 99.99 / 99.84 / 97.71 | 11.0 / 11.2 | 74.4 / 74.9 |
| game | 90 | 120 | 100.00 / 100.00 / 98.02 | 100.00 / 100.00 / 98.50 | 11.0 / 11.0 | 112.7 / 112.7 |


## 2704x2704

Text at 120 Hz and 48 Mbit/s, CBR. Each eye size is scored against the text clip rendered at that size. Phase C.

| Eye | Level, buffer | Bits per pixel | VMAF 4K mean / p1 / min | VMAF mean / p1 / min | PSNR-Y dB | Stream Mbit/s |
|---|---|---|---|---|---|---|
| 2160x2160 | 0, 1 frame | 0.086 | 96.05 / 93.71 / 85.81 | 93.73 / 90.00 / 77.90 | 37.23 | 47.2 |
| 2160x2160 | 1, 2 frames | 0.086 | 96.44 / 94.26 / 93.96 | 94.25 / 90.75 / 89.64 | 37.45 | 47.4 |
| 2704x2704 | 0, 1 frame | 0.055 | 96.89 / 94.89 / 80.40 | 95.05 / 91.50 / 70.26 | 38.18 | 46.9 |
| 2704x2704 | 1, 2 frames | 0.055 | 97.19 / 95.20 / 90.39 | 95.45 / 91.91 / 84.37 | 38.31 | 47.1 |

## Findings

- Quality level 1 raised text's VMAF 4K mean by 0.36 at 120 Hz and 0.34 at 90 Hz, and its p1 by 0.48 and 0.39. On text GPU encode went from 1.85 to 2.25 ms per eye at p50, and on detail and game by 0.39 to 0.65 ms. On detail and game the mean rose by 0.03 or less.
- Level 2 raised text's mean over level 0 by 1.13 at 120 Hz and 0.93 at 90 Hz and took 7.1 to 7.4 ms per eye. On text level 3 added 0.15 to 0.16 more over level 2 and took 18.7 to 19.6 ms. Both eyes share RADV's one encode queue, so a frame of both eyes needs twice that: 14 to 15 ms at level 2, against frame intervals of 8.3 ms at 120 Hz and 11.1 ms at 90 Hz. Levels 2 and 3 are too slow at both rates. Level 1 needs 4.5 to 5.0 ms for both eyes.
- A 2-frame CBR buffer raised text's lowest frame at 120 Hz from 86.39 to 91.99 at level 0 and from 89.51 to 94.07 at level 1. At 90 Hz it went from 91.23 to 94.62 and from 93.77 to 95.27, and on game at level 1 from 91.62 to 95.68 at 120 Hz. The mean changed by 0.03 or less, the stream grew by up to 0.24 Mbit/s, and the p99 P frame send time by at most 0.11 ms in any clip. A 4-frame buffer added little more.
- On text, VBR raised the mean by 0.31 at level 0 and 0.27 at level 1 over CBR with a 1-frame buffer at 120 Hz, and lowered p1 from 93.83 to 93.53 and from 94.31 to 93.83. Its p99 P frame send time was 17.4 to 18.9 ms against 9.3 to 9.6 ms with CBR at 120 Hz, and 20.5 to 22.2 ms against 12.8 to 13.1 ms at 90 Hz. On game at 120 Hz it tripled, from 8.3 ms to 24.5 to 25.2 ms.
- VBR did not hold the average on detail. At 50 Mbit/s every detail VBR stream ran at 78.1 to 97.8 Mbit/s, above the 75 Mbit/s that a 1.5x peak allows, and its p99 P frame took 58 to 100 ms to send.
- On text and game, VBR peaks of 1.5x and 2x produced the same size for every frame in all 18 pairs of runs. That suggests RADV does not pass `maxBitrate` to VCN, which was not checked in Mesa's source. On detail all 6 pairs differed, so the peak reaches the firmware at least in some cases.
- On detail CBR kept the average within 4% of the bitrate, but at 50 Mbit/s its p99 P frame took 15.5 ms to send at 120 Hz and 21.2 ms at 90 Hz, about 1.9 frame intervals. A larger buffer did not change that.
- With level 1 and a 2-frame buffer, text reached a VMAF 4K mean of 98.00 at 80 Mbit/s per eye at 120 Hz. At 90 Hz it scored 97.81 at 50 Mbit/s and 99.06 at 80. It reached 99.09 at 120 Mbit/s at 120 Hz. The sweep has no points between 50, 80 and 120 Mbit/s. Detail and game scored 98 or more at 50 Mbit/s.
- The 2704x2704 and 2160x2160 runs are each scored against a reference of their own size. Their scores do not say which looks better on the Frame's 2160x2160 panel, so they cannot be compared to choose an eye size.
- VMAF's models were trained for TV viewing: `vmaf_v0.6.1` for 1080p at three screen heights, about 57 pixels per degree, and `vmaf_4k_v0.6.1` for 4K at 1.5 screen heights, about 59. A 2160x2160 eye over about 105 degrees has about 20.6 pixels per degree, so each pixel covers nearly three times the angle and artefacts are larger to the eye. A VMAF of 95 is therefore probably below indistinguishable from the source in a headset. This is an inference from the models' viewing conditions and was not measured.

## Recommendation

- Make quality level 1 and CBR with a 2-frame buffer the defaults. Together they cost 0.4 to 0.65 ms of GPU time per eye and no send time, and they raise the lowest text frame by 4 to 8 VMAF 4K points at 50 Mbit/s. Keep VBR opt-in: it doubles or triples the p99 send time, and on detail it overshot the average by up to 96%.
- Raise the bitrate ceiling, the `--bitrate` default that adaptive bitrate grows back to. Text needs about 80 Mbit/s per eye at 120 Hz for a VMAF 4K of 98, against 50 Mbit/s now. Whether the Frame's Wi-Fi carries 160 Mbit/s for both eyes was not measured here. Adaptive bitrate lowers the rate on a link that does not.

This branch leaves the defaults in the code unchanged for the maintainer to decide.

## Not covered

- Other GPUs and drivers. RADV maps quality levels to VCN presets by VCN version.
- Viewing on the headset. Every score compares decoded frames with the source; no person looked at a stream on the Frame.
- Real games and real head motion. The clips are synthetic and the head trace is the same for text and game.
- Repeated runs. Each setting ran once.
- Bitrates between the swept points, and 20, 40 and 48 Mbit/s on detail and game.
- GPU times of phase C, which ran four at a time.
- Pacing, FEC and loss. Send time assumes a link at exactly the bitrate.
