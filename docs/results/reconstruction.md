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

## Steam Frame

2026-11-27, Frame worn, SteamOS 0.5.10, H.265 10-bit at 2704x2704 per eye and 120 Hz, share 0.75, eye swapchains of 2704x2704. A test build switched the filter every 10 s and logged how long the renderer's draw of both eyes took, which includes waiting for the GPU. 1200 draws per setting.

| Filter | Draw, p50 / p90 / p99 ms |
|---|---|
| One sample | 6.68 / 6.83 / 7.02 |
| Catmull-Rom, 9 samples | 7.99 / 8.13 / 8.23 |
| Catmull-Rom without the 4 corner samples | 7.74 / 7.86 / 8.07 |
| The same, only where a pixel covers less than 0.8 of a texel | 7.66 / 7.78 / 7.90 |

- The refresh interval at 120 Hz is 8.3 ms. With the 9-sample filter the stream ran at about 117 fps, and the session measured 31.5 ms from commit to presented at p50, of which 12.5 ms were to the end of decoding. The headset's fan ran hard.
- The two cheaper forms saved 0.3 ms or less, so the filter keeps its 9 samples and the renderer drops it when draws do not fit the interval ([client.md](../client.md#foveation)).
- With that, the client logged the switch to one sample 1.4 s after the stream started. The session then measured 18.9 ms from commit to presented at p50, of which 8.5 ms were to the end of decoding, at 119.8 fps. The content was a nearly still scene at 0.1 Mbit/s.
- With the old client and 2160x2160 swapchains, the same eye size at 120 Hz took 23.0 ms to presented and 12.2 ms to decoded ([frame-worn.md](frame-worn.md)).

## Not measured

- The draw time at other eye sizes and refresh rates on the Frame, and on other headsets.
- How the periphery looks through the Frame's lenses with either filter.
- The tool filters each plane on its own. The headset's sampler filters chroma bilinearly to luma's size first, so its chroma differs slightly from the tool's.
