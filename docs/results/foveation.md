# Fixed foveation

2026-11-26. This file measures what fixed foveation does to picture quality and encode time on the RX 9070 XT: each eye is warped into a smaller picture before the encoder and sampled back to its full size after decoding ([encode.md](../encode.md#foveation), protocol 1.6). Every run's `summary.json`, with the run's name added, is in [foveation.json](foveation.json).

## Setup

- RX 9070 XT, Mesa 26.3.1 (RADV), kernel 7.3.5-zen1. No `kestrel-session` or SteamVR ran during the runs.
- The tool is `crates/kestrel-encode/examples/quality.rs` with `--foveation SHARE --fovea BAND`, built with `--release`. It uploads each frame, warps and converts it with the encoder's shader at the picture size and encodes it as the session does for one eye. ffmpeg 9.0.2 (nixpkgs `ffmpeg-full`) decodes the stream, the tool samples each decoded frame back to 2160x2160 through the inverse warp with bilinear filtering, as the headset's renderer does, and libvmaf 3.0.0 scores it against the source converted to YUV 4:2:0. Without `--foveation` the stream is scored as decoded.
- libvmaf scores the whole frame and its central third, 720x720 pixels, about 35 degrees across at 2160/105 pixels per degree. The band at full resolution reaches 0.15 of the frame to each side of the center, 324 pixels, so the central third holds the band and a 36-pixel ring of the compressed part.
- 450 frames (5 s) at 90 Hz per run, CBR with a 2-frame buffer and quality level 1, the session's defaults. 60 Mbit/s is the session's default bitrate at 90 Hz, and 30 Mbit/s stands for a link that carries half of it. Each setting ran once.
- Share is the encoded picture's size over the eye's on each axis: 0.8 encodes 1728x1728, 0.7 encodes 1512x1512 and 0.6 encodes 1296x1296. `light` is 0.8 and `strong` is 0.7.
- GPU encode is the encoder's timestamp query around one eye's encode. Convert is the warp and colour conversion pass.

## Clips

Both are 2160x2160 FFV1 at 90 fps, made for this measurement from a still image moved along a synthetic head trace: slow drift as a sum of sinusoids, up to about 8 degrees, and a small tremor, resampled bilinearly with OpenCV.

- **text**: the first 450 lines of `docs/architecture.md`, wrapped at 100 columns and drawn by ffmpeg's `drawtext` in Noto Sans at 22 pixels on three pages on a dark background. The trace adds four head turns of 20 degrees in 0.6 s each, two of which fall in the first 5 s.
- **film**: frame 6001 of *Sintel* in 4K (`download.blender.org/demo/movies/Sintel_4k/tiff16/`), a warehouse with wooden crates and a cobbled floor, (c) copyright Blender Foundation, durian.blender.org, licensed CC BY 3.0, scaled by 1.4 with Lanczos filtering.

## Results

VMAF 4K is `vmaf_4k_v0.6.1`, VMAF is `vmaf_v0.6.1`. Mean and lowest-percentile (p1) over the frames.

| Clip | Mbit/s | Share | Band | VMAF 4K whole, mean / p1 | VMAF 4K center, mean / p1 | VMAF whole / center | PSNR-Y dB whole / center | GPU encode ms p50 / p99 | Convert ms p50 | Mbit/s sent |
|---|---|---|---|---|---|---|---|---|---|---|
| text | 60 | off | | 99.16 / 96.10 | 99.26 / 96.02 | 97.79 / 96.98 | 41.85 / 49.72 | 2.39 / 3.06 | 0.019 | 60.8 |
| text | 60 | 0.8 | 0.15 | 82.18 / 76.81 | 99.79 / 98.49 | 75.75 / 97.70 | 28.44 / 48.13 | 1.60 / 2.30 | 0.039 | 61.1 |
| text | 60 | 0.7 | 0.15 | 76.84 / 70.72 | 99.88 / 98.91 | 67.89 / 97.84 | 25.95 / 48.31 | 1.29 / 2.03 | 0.050 | 60.9 |
| text | 60 | 0.6 | 0.15 | 66.60 / 58.84 | 99.99 / 99.84 | 52.69 / 98.13 | 23.51 / 48.36 | 1.05 / 1.75 | 0.066 | 60.1 |
| text | 60 | 0.7 | 0.10 | 76.07 / 70.68 | 96.81 / 89.82 | 67.33 / 93.88 | 26.48 / 44.60 | 1.31 / 2.29 | 0.052 | 61.0 |
| text | 30 | off | | 97.89 / 93.13 | 98.13 / 93.01 | 96.11 / 95.49 | 38.64 / 47.48 | 2.38 / 3.12 | 0.019 | 30.4 |
| text | 30 | 0.7 | 0.15 | 75.38 / 68.54 | 99.02 / 96.40 | 65.72 / 96.62 | 25.82 / 47.05 | 1.29 / 1.93 | 0.050 | 30.5 |
| film | 60 | off | | 99.53 / 98.21 | 99.24 / 97.47 | 96.80 / 96.54 | 50.40 / 49.42 | 2.48 / 2.89 | 0.022 | 25.3 |
| film | 60 | 0.8 | 0.15 | 96.36 / 94.64 | 98.97 / 97.27 | 92.80 / 96.25 | 48.40 / 48.37 | 1.70 / 2.23 | 0.044 | 19.6 |
| film | 60 | 0.7 | 0.15 | 94.91 / 93.32 | 99.07 / 97.44 | 90.94 / 96.40 | 46.98 / 48.07 | 1.38 / 1.81 | 0.052 | 19.6 |
| film | 60 | 0.6 | 0.15 | 91.04 / 89.48 | 99.06 / 97.45 | 85.82 / 96.41 | 43.89 / 47.74 | 1.13 / 1.82 | 0.070 | 18.4 |
| film | 60 | 0.7 | 0.10 | 94.75 / 93.13 | 98.37 / 96.76 | 90.77 / 95.49 | 47.38 / 48.04 | 1.38 / 1.81 | 0.054 | 19.1 |
| film | 30 | off | | 99.50 / 98.41 | 99.14 / 97.40 | 96.71 / 96.38 | 50.67 / 49.63 | 2.45 / 3.13 | 0.022 | 22.4 |
| film | 30 | 0.7 | 0.15 | 95.13 / 93.68 | 99.33 / 98.00 | 91.21 / 96.65 | 47.69 / 49.60 | 1.37 / 2.02 | 0.053 | 19.4 |

## Findings

- The center of text gained. At 60 Mbit/s its VMAF 4K mean rose from 99.26 to 99.79, 99.88 and 99.99 at shares 0.8, 0.7 and 0.6, and its p1 from 96.02 to 98.49 and above. At 30 Mbit/s share 0.7 raised the mean from 98.13 to 99.02 and the p1 from 93.01 to 96.40.
- The center of the film clip did not gain at 60 Mbit/s: 98.97 to 99.07 against 99.24. The clip needs 25.3 Mbit/s unfoveated and RADV's CBR filler is dropped, so the bitrate was not the limit, and the encoder sent 18.4 to 19.6 Mbit/s instead of spending the bits saved. At 30 Mbit/s share 0.7 raised it from 99.14 to 99.33.
- A band of 0.10 instead of 0.15 left part of the central third compressed and lowered its score below the unfoveated one on both clips (96.81 on text, 98.37 on film).
- The whole frame lost a lot on text: VMAF 4K fell from 99.16 to 82.18 at share 0.8 and to 66.60 at 0.6. At the edges one encoded pixel covers 2.0, 3.1 and 5.4 eye pixels in each direction at shares 0.8, 0.7 and 0.6. On the film clip it fell from 99.53 to 96.36, 94.91 and 91.04. The score weighs every pixel of the eye image alike. Through the headset's lenses the edges are seen with less detail than the center, which this measurement does not model; how the loss looks in the headset has not been tested.
- At p50 one eye's GPU encode took 2.38 to 2.48 ms unfoveated, 1.60 to 1.70 ms at share 0.8, 1.29 to 1.38 ms at 0.7 and 1.05 to 1.13 ms at 0.6, over both clips and bitrates. The warp made the conversion pass 0.02 to 0.05 ms longer. Both eyes share RADV's one encode queue, so the second eye's wait shrinks by the same amount.
- Keyframes shrank with the picture, from 195,798 to 128,660 bytes on text at 0.7.

## Default

Foveation stays off by default in `kestrel-session`. kestrel-server passes `medium` ([session.md](../session.md#foveation)). At the default bitrate the center gained on text and lost slightly on the film clip, and the edges lost far more than the center gained on both. It is a choice for saving encode time, and possibly for links that cannot carry the default bitrate. At 30 Mbit/s share 0.7 raised the center of text from 98.13 to 99.02. The film clip's center rose by 0.19 at 30 Mbit/s, from one run per setting, and unfoveated that clip sent 22.4 of the 30 Mbit/s, so the gain did not come from bits the smaller picture freed. The session's `--foveation` and the headset lobby's Foveated encoding row turn it on ([session.md](../session.md#foveation)). The band reaches 0.15 of the eye to each side of the center, since 0.10 lowered the center's score.

## Not measured

- How foveation looks through the Frame's lenses, and whether a share loses detail a player notices at the edges.
- Game content rendered with parallax. Both clips move a still image.
- Eye-tracked foveation, which moves the band to where the eye looks.
