# Reconstruction filter

2026-11-27. This file compares two filters for sampling a foveated picture back to the eye's size: the bilinear filter the headset used and a Catmull-Rom filter over 4 by 4 texels ([client.md](../client.md#foveation)). Every run's `summary.json`, with the run's name and filter added, is in [reconstruction.json](reconstruction.json).

## Setup

- RX 9070 XT, Mesa 26.3.1 (RADV), kernel 7.3.5-zen1. The Steam client was open and idle.
- The tool is `crates/kestrel-encode/examples/quality.rs` with `--foveation SHARE --fovea 0.15`, built with `--release` from `e199902` with this change. It samples each decoded frame back to 2160x2160 on the CPU and libvmaf 3.0.0 scores the result against the source. For the bilinear runs a switch, since removed, made it filter bilinearly.
- The clips are the text and film clips of [foveation.md](foveation.md), the first 300 frames, at 90 Hz and 60 Mbit/s, CBR with a 2-frame buffer and quality level 1. The encoder is deterministic, so both filters sampled the same stream.
- Share 0.75 encodes 1620x1620 and 0.6 encodes 1296x1296. The center is the frame's central third, which holds the band.
- Each setting ran once.

## Results

| Clip | Share | Filter | VMAF 4K whole, mean / p1 | VMAF 4K center, mean | VMAF whole, mean | PSNR-Y whole dB |
|---|---|---|---|---|---|---|
| text | 0.75 | bilinear | 79.09 / 74.02 | 99.79 | 71.19 | 26.86 |
| text | 0.75 | Catmull-Rom | 84.91 / 80.22 | 99.81 | 79.08 | 28.02 |
| text | 0.6 | bilinear | 65.39 / 58.69 | 99.99 | 50.93 | 23.16 |
| text | 0.6 | Catmull-Rom | 71.50 / 64.59 | 99.99 | 59.02 | 23.51 |
| film | 0.75 | bilinear | 95.60 / 94.12 | 98.84 | 91.69 | 47.78 |
| film | 0.75 | Catmull-Rom | 97.08 / 95.66 | 98.85 | 93.58 | 48.01 |
| film | 0.6 | bilinear | 90.74 / 89.37 | 98.78 | 85.30 | 43.89 |
| film | 0.6 | Catmull-Rom | 93.90 / 92.56 | 98.79 | 89.42 | 44.90 |

## Findings

- Catmull-Rom raised the whole frame's VMAF 4K mean by 5.8 on text at a share of 0.75 and by 6.1 at 0.6. On film it raised it by 1.5 and 3.2.
- The center changed by 0.02 or less. The band's texels are copied, and both filters return a texel unchanged at its center.

## Not measured

- The filter's cost on the headset's GPU. The shader takes 9 samples per pixel outside the band and 1 inside it.
- How the periphery looks through the Frame's lenses with either filter.
- The tool filters each plane on its own. The headset's sampler filters chroma bilinearly to luma's size first, so its chroma differs slightly from the tool's.
