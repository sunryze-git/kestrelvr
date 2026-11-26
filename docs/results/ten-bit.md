# 10-bit color

2026-11-26. This file compares H.265 Main 10 with Main on the RX 9070 XT: GPU time per eye, picture quality at the same bitrate, banding, and the bitrate 10-bit needs for the quality 8-bit reaches ([encode.md](../encode.md#bit-depth)). Every run's `summary.json`, with the run's name added, is in [ten-bit.json](ten-bit.json).

## Setup

- RX 9070 XT, Mesa 26.3.1 (RADV), kernel 7.3.5-zen1. No `kestrel-session` or SteamVR ran during the runs, which ran one at a time.
- The tool is `crates/kestrel-encode/examples/quality.rs`, built with `--release` with the encoder of `64814ca` ("Encode H.265 Main 10 from P010 pictures") and CAMBI scoring. It uploads each frame, converts it with the encoder's shader to NV12, or to P010 with `--ten-bit`, and encodes it as the session does for one eye. ffmpeg 9.0.2 (nixpkgs `ffmpeg-full`) decodes the stream, and libvmaf 3.0.0 scores every frame against the source converted to YUV 4:2:0 at 10 bits, BT.709 full range. The 8-bit runs use `--ten-bit-reference`, so ffmpeg converts their decoded frames to 10 bits and both bit depths are scored against the same reference. The 8-bit rounding of the conversion therefore counts against 8-bit.
- libvmaf runs `vmaf_4k_v0.6.1` (VMAF 4K), `vmaf_v0.6.1` (VMAF), luma PSNR on the 10-bit scale, SSIM and CAMBI, Netflix's banding index: 0 is no banding, and banding starts to be visible around 5. CAMBI also runs on the central third of each frame.
- 900 frames (10 s) of 2160x2160 at 90 Hz per run, CBR with a 2-frame buffer and quality level 1, the session's defaults. 60 Mbit/s is the session's default at 90 Hz. Each setting ran once.
- Clips: **text**, the text clip of [encoder-quality.md](encoder-quality.md#clips) at 90 fps, and **gradient**, made for this file with ffmpeg's `gradients` source: four dark blue-grey colours from `0x0c1018` to `0x3a4a6a` in a linear gradient that turns slowly, stored as 8-bit RGB in FFV1:

  ```sh
  ffmpeg -f lavfi -i "gradients=s=2160x2160:r=90:d=10:c0=0x0c1018:c1=0x2c3a52:c2=0x141c2c:c3=0x3a4a6a:nb_colors=4:speed=0.004:type=linear,format=rgb24" \
    -c:v ffv1 -level 3 -pix_fmt rgb24 gradient.mkv
  ```

- GPU encode is the encoder's timestamp query around one eye's encode, and convert the colour conversion pass. Mbit/s is the stream's size over the clip's length, with RADV's filler removed as the session removes it.

## Results

| Clip | Mbit/s target | Bits | Mbit/s | VMAF 4K mean / p1 | VMAF | PSNR-Y dB | CAMBI mean / max | CAMBI center | GPU encode ms p50 / p99 | Convert ms p50 |
|---|---|---|---|---|---|---|---|---|---|---|
| gradient | 60 | 8 | 1.99 | 99.97 / 99.85 | 96.63 | 58.72 | 6.87 / 7.96 | 20.68 | 2.31 / 2.32 | 0.017 |
| gradient | 60 | 10 | 0.76 | 99.09 / 98.58 | 95.33 | 59.93 | 0.49 / 1.52 | 1.57 | 2.32 / 2.33 | 0.028 |
| gradient | 20 | 8 | 1.83 | 99.97 / 99.85 | 96.63 | 58.72 | 6.87 / 7.95 | 20.67 | 2.28 / 2.30 | 0.017 |
| gradient | 20 | 10 | 0.75 | 98.92 / 97.84 | 95.12 | 60.35 | 0.85 / 2.23 | 2.13 | 2.30 / 2.30 | 0.028 |
| gradient | 8 | 8 | 1.58 | 99.97 / 99.85 | 96.62 | 58.71 | 6.87 / 7.96 | 20.67 | 2.28 / 2.29 | 0.017 |
| gradient | 8 | 10 | 0.77 | 98.89 / 97.65 | 95.08 | 59.50 | 1.28 / 3.45 | 1.82 | 2.29 / 2.30 | 0.028 |
| text | 60 | 8 | 61.20 | 99.18 / 96.34 | 97.80 | 42.57 | 0.07 / 0.53 | 0.01 | 2.25 / 2.27 | 0.017 |
| text | 60 | 10 | 61.10 | 99.30 / 96.46 | 97.97 | 42.67 | 0.20 / 0.53 | 0.00 | 2.25 / 2.27 | 0.028 |
| text | 50 | 10 | 50.98 | 98.98 / 95.60 | 97.54 | 41.60 | 0.20 / 0.57 | 0.00 | 2.25 / 2.27 | 0.028 |
| text | 40 | 10 | 40.78 | 98.59 / 94.72 | 97.02 | 40.49 | 0.22 / 0.56 | 0.00 | 2.25 / 2.27 | 0.028 |
| text | 30 | 8 | 30.60 | 97.91 / 93.45 | 96.14 | 39.22 | 0.13 / 0.90 | 0.00 | 2.25 / 2.27 | 0.017 |
| text | 30 | 10 | 30.62 | 98.05 / 93.56 | 96.32 | 39.29 | 0.21 / 0.56 | 0.00 | 2.25 / 2.27 | 0.028 |

- GPU encode time did not change with the bit depth: the same p50 and p99 within 0.02 ms on both clips. The conversion took 0.011 ms more per eye. The p99 P frame took the same time to send on text, 16.3 and 16.2 ms at 60 Mbit/s.
- On text at the same bitrate, 10-bit scored 0.12 to 0.14 higher VMAF 4K, 0.17 to 0.18 higher VMAF and 0.07 to 0.10 dB higher PSNR. SSIM was the same within 0.00001. CAMBI rose from 0.07 to 0.20 at 60 Mbit/s, far below visible banding. Interpolating between the 50 and 60 Mbit/s runs, 10-bit reaches 8-bit's VMAF 4K at 60 Mbit/s, 99.18, at about 56 Mbit/s, and its VMAF, 97.80, at about 56 Mbit/s too: about 7% less bitrate. That rests on one run per setting and a linear interpolation.
- On the gradient, 8-bit bands: CAMBI 6.87 on the whole frame and 20.7 in its center, the same at every bitrate. The stream used only 1.6 to 2.0 Mbit/s of any target. 10-bit kept CAMBI at 0.49 to 1.28 (1.6 to 2.1 in the center) on 0.75 Mbit/s, and PSNR rose by 0.8 to 1.6 dB. VMAF and VMAF 4K fell, by 1.3 to 1.5 and 0.9 to 1.1. VMAF does not model banding, and why it scored the 10-bit gradient lower was not investigated. The clip is 8-bit RGB, the compositor's eye images are 8-bit and the headset draws into 8-bit swapchains ([client.md](../client.md)), so CAMBI here scores the decoded video, and how a panel shows that video was not measured.

## Default

10-bit is on by default where both sides support it: the PC's `ten-bit` setting and `--ten-bit` are on, and the headset's 10-bit row is Automatic. On the PC it costs no encode time, 0.011 ms of conversion and nothing in send time, it does not lower quality on text, and it removes most of the banding 8-bit shows on dark gradients in the decoded video. A headset offers 10-bit only when its decoder and renderer handle it, so the default reaches only headsets where both were checked. A headset whose checks pass but whose decoder or renderer then fails on Main 10 frames reconnects for 8-bit ([client.md](../client.md#10-bit-pictures)). Decode time on a headset is not part of this comparison; the Steam Frame's is in [Steam Frame](#steam-frame).

## Steam Frame

Measured on 2026-11-26 on SteamOS 0.5.10 (build 20261118.6185655, kernel 7.2.0) with Turnip from Mesa 27.0.0-devel on the Adreno 750, at commit `b8324b2`.

- `samples_v4l2_main_10_pictures_like_uploaded_copies` passed ([frame.md](../frame.md#test-the-renderer-on-the-frame)). Iris reported Main 10 with P010 output and decoded the 60 pictures of `main10-test.h265` at 2160x2160 in 1.89 ms at the median and 1.94 to 1.99 ms at p95. Turnip imported the P010 dmabufs, and each matched its uploaded copy within 1 in every channel. All eight renderer tests passed.
- A stream from `kestrel-session` with `hello_xr` at 2704x2704 per eye and 120 Hz ran in H.265 10-bit. Iris gave 2752x2704 P010 pictures, coded 2816x2720 with stride 5632, in 12 CAPTURE buffers. The client received 120 frames a second per eye and reported 2.7 to 3.1 ms of decode time in each second. The 8-bit fallback did not trigger.
- Nobody wore the headset in these runs, so SteamVR kept the session `SYNCHRONIZED` and drew no frame. In a later worn run, 10-bit video looked good to the wearer ([frame-worn.md](frame-worn.md)).
