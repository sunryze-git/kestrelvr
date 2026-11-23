# H.265 encoder

`kestrel-encode` turns the compositor's RGB eye images into H.265 with Vulkan Video ([architecture.md](architecture.md) sections 5 and 11). The session is to create one `Encoder` per eye on a shared `Device`, which wraps Monado's instance, device and queues (`Device::from_raw`) and takes the caller's lock around every queue submission. `RawDevice` lists the encode queues, and `Encoder::new` takes the index of the queue to run on, so each eye can have its own where the hardware has several. `from_raw` also takes the `apiVersion` the instance was created with and rejects anything below 1.3. `Device::new` creates a device of its own for tests and tools.

## Pipeline

1. A compute pass samples the eye image (`R8G8B8A8` or `B8G8R8A8`, UNORM or sRGB) and writes NV12 straight into the encoder's input picture through `R8` and `R8G8` views of its two planes. The picture is created with `MUTABLE_FORMAT` and `EXTENDED_USAGE` and shared concurrently between the compute and encode queue families.
2. The encode queue waits for the conversion on a timeline semaphore and encodes the picture.
3. `Encoder::encode` waits for the frame, reads the bitstream from host-visible memory and returns it with the frame type and timing (wall time of the call, GPU time of the conversion and of the encode).

Each call waits for its own frame, so one encoder holds one frame in flight. `Encoder` is `Send`, so each eye's encoder can run on its own thread.

`Encoder::encode` is `unsafe`: Vulkan cannot check the image and semaphore handles in `InputImage`, and its documentation lists what the caller guarantees. After `Error::Timeout` the GPU may still read the input image, so it must stay untouched until a later call succeeds or the encoder is dropped.

## Colour

NV12 is BT.709, full range. WiVRn uses full range on every encoder (`video_full_range_flag` in `server/encoder/video_encoder_vulkan_h265.cpp`, `AVCOL_RANGE_JPEG` for VA-API) and samples decoded frames with `VK_SAMPLER_YCBCR_RANGE_ITU_FULL` in both its MediaCodec and V4L2 decoders, on the same headsets KestrelVR targets. Full range also keeps all 256 luma codes.

The SPS signals BT.709 primaries and matrix, the sRGB transfer function (13), full range, and chroma sample location 1: each chroma sample is the mean of a 2x2 luma block, so it sits at the block centre. The client's `VkSamplerYcbcrConversion` should use `VK_SAMPLER_YCBCR_MODEL_CONVERSION_YCBCR_709`, `VK_SAMPLER_YCBCR_RANGE_ITU_FULL` and `VK_CHROMA_LOCATION_MIDPOINT` in both directions.

sRGB input is decoded to linear by the sampler and re-encoded by the shader, so the encoded values match the stored sRGB bytes up to rounding.

## Shader

The GLSL source is `crates/kestrel-encode/src/shaders/rgb_to_nv12.comp`, and its SPIR-V is checked in next to it. The crate then builds with plain Cargo, without a shader compiler, outside the Nix shell too. The `spirv_matches_source` test compiles the source with `glslangValidator` from the dev shell and fails if the checked-in SPIR-V differs. Without `glslangValidator` it skips itself, unless the `CI` environment variable is set, where it fails. Regenerate it from the repository root with:

```sh
nix develop --command glslangValidator --target-env vulkan1.3 \
  -o crates/kestrel-encode/src/shaders/rgb_to_nv12.spv crates/kestrel-encode/src/shaders/rgb_to_nv12.comp
```

## Stream

- H.265 Main, 8-bit 4:2:0, high tier. The level is the lowest from 5 up that allows the coded size, frame rate and bitrate.
- The first frame and any frame after `request_idr` or an error is an IDR picture. Every other frame is a P picture that references the one before it. The GOP is infinite.
- CBR at the configured bitrate, with a virtual buffer of one frame interval rounded up to whole milliseconds (12 ms at 90 Hz).
- VPS, SPS and PPS come from `vkGetEncodedVideoSessionParametersKHR` and precede every IDR picture.
- Filler data NAL units are removed from the output (see below).

## RADV

Measured on an RX 9070 XT with Mesa 26.3.1:

- The input picture granularity is 64x16, so a 1832x1920 eye is coded as 1856x1920 and 2160x2160 as 2176x2160. The SPS conformance window crops the padding, which the shader fills by repeating the edge pixels.
- 64x64 CTBs only, transform blocks 4 to 32, level 6.1 at most, maximum bitrate 1 Gbit/s, one active reference picture, one encode queue. Both eyes share that queue.
- CBR pads every picture to the bitrate with filler data NAL units: `radv_video_enc.c` sets `enabled_filler_data` for all pictures. In the 1832x1920 test at 50 Mbit/s the stream was exactly 50.0 Mbit/s, and 89% of it was filler. The encoder drops filler, so the configured bitrate is an upper bound and frames are as small as the content allows.
- `VkQueueFamilyQueryResultStatusPropertiesKHR::queryResultStatusSupport` is reported as 64 rather than `VK_TRUE`, so the encoder tests it for nonzero.
- `VK_VALVE_video_encode_rgb_conversion` is exposed. It is not used yet: the encoder would read the compositor's RGB image directly, which then has to be created with the video profile and `VIDEO_ENCODE_SRC` usage. That belongs with the compositor's output image design.

## Measurements

From `cargo nextest run --release -p kestrel-encode --run-ignored only --no-capture --test-threads 1`, 270 frames of panning synthetic content at 90 Hz per size, RX 9070 XT, Mesa 26.3.1:

| | 1832x1920 | 2160x2160 |
|---|---|---|
| `encode` call, mean / p99 | 1.63 / 1.64 ms | 2.05 / 2.11 ms |
| GPU encode, mean | 1.46 ms | 1.89 ms |
| GPU colour conversion, mean | 0.01 ms | 0.02 ms |
| Bitrate at a 50 Mbit/s target, filler removed | 5.28 Mbit/s | 5.99 Mbit/s |
| PSNR, mean of all frames (lowest frame) | 52.6 dB (48.3 dB) | 52.4 dB (45.1 dB) |

The test content needs far less than 50 Mbit/s. At a 2 Mbit/s target the 1832x1920 stream came out at 1.99 Mbit/s with a mean PSNR of 35.3 dB, and no P frame exceeded 1.6 times the per-frame budget.

The conversion reads an image that was uploaded just before, so it is probably served from the GPU's cache; a compositor output written just before encoding should behave the same.

## Tests

The GPU tests in `crates/kestrel-encode/tests/encode.rs` are ignored by default, as they need a GPU with H.265 encode and the ffmpeg CLI. Run them in the dev shell:

```sh
nix develop --command cargo nextest run -p kestrel-encode --run-ignored only --no-capture --test-threads 1
```

`encodes_on_a_device_from_raw_handles` runs one through `Device::from_raw` with a counting `QueueLock` and checks that every submission took it. `encodes_both_eyes_at_once` encodes two streams on separate threads on one device. `rejects_what_the_device_cannot_use` covers a 1.0 instance version, an oversized picture and a missing encode queue. CI has no GPU, so these run by hand.

Each encoding test encodes moving content, checks the frame types and Annex B framing, decodes the stream with `ffmpeg` and `ffprobe` (frame count, size, profile, colour range), and compares every decoded frame with a CPU BT.709 conversion of the source using ffmpeg's `psnr` filter. Replacing the shader's BT.709 luma weights with BT.601 ones drops the mean PSNR to 29.5 dB, and limited range luma drops it to 34.0 dB; both fail the 40 dB threshold. The Vulkan validation layers report no errors on these tests.

## Not implemented

- GPUs whose drivers do not allow storage writes to the encode input picture need an intermediate image and a plane copy. WiVRn's code takes that path on NVIDIA. `Encoder::new` returns `Error::Unsupported` when the image format query rejects storage use; this is untested on other drivers.
- Clamping the bitrate to the driver maximum is not tested: on RADV the maximum (1 Gbit/s) is above what any H.265 level allows, so `Encoder::new` fails with `Unsupported` before encoding.
- Changing the bitrate while streaming, for congestion control (architecture.md section 6).
- Reference-frame recovery and intra refresh (phase 3).
