# Encoder

`kestrel-encode` turns the compositor's RGB eye images into H.265 or AV1 with Vulkan Video ([architecture.md](architecture.md) sections 5 and 11). The session creates one `Encoder` per eye on a shared `Device`, which wraps Monado's instance, device and queues (`Device::from_raw`) and takes the caller's lock around every queue submission. `RawDevice` lists the encode queues, and `Encoder::new` takes the index of the queue to run on, so each eye can have its own where the hardware has several. `from_raw` also takes the `apiVersion` the instance was created with and rejects anything below 1.3. `Device::new` creates a device of its own for tests and tools.

## Pipeline

1. A compute pass samples the eye image (`R8G8B8A8` or `B8G8R8A8`, UNORM or sRGB) and writes NV12 straight into the encoder's input picture through `R8` and `R8G8` views of its two planes, or P010 through `R16` and `R16G16` views for a 10-bit stream ([Bit depth](#bit-depth)). With a foveation warp in `InputImage::foveation` the picture can be smaller than the image ([Foveation](#foveation)). With `Config::alpha_band` the pass also writes the image's alpha into rows below the picture, as protocol.md section 5.3 lays them out, or an opaque band where `InputImage::alpha` is false ([passthrough.md](passthrough.md)). `Config::encoded_height` includes the band. The picture is created with `MUTABLE_FORMAT` and `EXTENDED_USAGE` and shared concurrently between the compute and encode queue families.
2. The encode queue waits for the conversion on a timeline semaphore and encodes the picture.
3. `Encoder::encode` waits for the frame, reads the bitstream from host-visible memory and returns it with the frame type and timing (wall time of the call, GPU time of the conversion and of the encode).

Each call waits for its own frame, so one encoder holds one frame in flight. `Encoder` is `Send`, so each eye's encoder can run on its own thread.

`Encoder::encode` is `unsafe`: Vulkan cannot check the image and semaphore handles in `InputImage`, and its documentation lists what the caller guarantees. After `Error::Timeout` the GPU may still read the input image, so it must stay untouched until a later call succeeds or the encoder is dropped.

## Colour

Both bit depths are BT.709, full range. WiVRn uses full range on every encoder (`video_full_range_flag` in `server/encoder/video_encoder_vulkan_h265.cpp`, `AVCOL_RANGE_JPEG` for VA-API) and samples decoded frames with `VK_SAMPLER_YCBCR_RANGE_ITU_FULL` in both its MediaCodec and V4L2 decoders. Full range also keeps all 256 luma codes.

The SPS signals BT.709 primaries and matrix, the sRGB transfer function (13), full range, and chroma sample location 1: each chroma sample is the mean of a 2x2 luma block, so it sits at the block centre. The client's `VkSamplerYcbcrConversion` should use `VK_SAMPLER_YCBCR_MODEL_CONVERSION_YCBCR_709`, `VK_SAMPLER_YCBCR_RANGE_ITU_FULL` and `VK_CHROMA_LOCATION_MIDPOINT` in both directions.

sRGB input is decoded to linear by the sampler and re-encoded by the shader, so the encoded values match the stored sRGB bytes up to rounding.

## Shader

The GLSL sources are in `crates/kestrel-encode/src/shaders/`, and their SPIR-V is checked in next to them: `rgb_to_nv12.spv` and `rgb_to_p010.spv` from `rgb_to_nv12.comp`, the second compiled with `TEN_BIT` defined, and `view_bgrx.spv` from `view_bgrx.comp` ([View](#view)). The crate then builds with plain Cargo, without a shader compiler, outside the Nix shell too. The `spirv_matches_source` tests compile each with `glslangValidator` from the dev shell and fail if the checked-in SPIR-V differs. Without `glslangValidator` they skip themselves, unless the `CI` environment variable is set, where they fail. Regenerate them from the repository root with:

```sh
nix develop --command glslangValidator --target-env vulkan1.3 \
  -o crates/kestrel-encode/src/shaders/rgb_to_nv12.spv crates/kestrel-encode/src/shaders/rgb_to_nv12.comp
nix develop --command glslangValidator --target-env vulkan1.3 -DTEN_BIT \
  -o crates/kestrel-encode/src/shaders/rgb_to_p010.spv crates/kestrel-encode/src/shaders/rgb_to_nv12.comp
nix develop --command glslangValidator --target-env vulkan1.3 \
  -o crates/kestrel-encode/src/shaders/view_bgrx.spv crates/kestrel-encode/src/shaders/view_bgrx.comp
```

## Bit depth

`Config::bit_depth` selects H.265 Main from NV12 pictures (`BitDepth::Eight`) or Main 10 from P010 pictures (`BitDepth::Ten`, `VK_FORMAT_G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16`). Main 10 uses the video profile with 10-bit luma and chroma and `STD_VIDEO_H265_PROFILE_IDC_MAIN_10`, and the SPS sets `bit_depth_luma_minus8` and `bit_depth_chroma_minus8` to 2. `Encoder::new` returns `Error::Unsupported` naming the profile when the driver lacks it, or the input format when the encoder does not take P010 pictures or the shader cannot write them. `Limits::probe` makes the same checks and reports the answer as `Limits::ten_bit`, so the session knows before a headset connects. It also requires that Main 10 has the same limits as Main, since the session sizes a stream from the Main limits.

The shader writes each 10-bit code through a 16-bit UNORM view as the code times 64, so the low 6 bits of each sample are zero as P010 requires. It rounds the code itself: luma is `round(1023 * Y')` and chroma `round(1023 * Pb + 512)`, as ITU-T H.273 defines full range at 10 bits. The 8-bit pass rounds the same way at 255 and 128.

RADV on the RX 9070 XT (Mesa 26.3.1) offers H.265 Main 10 encode with P010 input and DPB pictures, the same coded sizes, granularity, level and bitrate as Main, and storage use of the P010 input picture through `R16_UNORM` and `R16G16_UNORM` plane views. [results/ten-bit.md](results/ten-bit.md) compares the two bit depths.

## Foveation

`InputImage::foveation` resamples the eye image into the picture through a warp from `kestrel-foveation`. The picture's size is `Config`'s. On each axis the warp's `scale` must take the image's length to the picture's, or be 1 for a uniform scale, or `encode` returns `InvalidInput`. The warp is separable. On each axis a band around a center keeps one image pixel per picture pixel, and past it each side is compressed more toward its edge, so that the side ends at the same position in both images. With `scale` the picture's length over the image's, `fovea` the band's reach and `t` the distance past it, both as fractions of the image, a distance `d` from the center in the image lands at

```text
e = d / scale                                        for d <= fovea
e = fovea / scale + t / (scale * (1 + falloff * t))  for d > fovea, t = d - fovea
```

in the picture, where each side's `falloff` makes `e` reach the side's length at its edge. Each side keeps its band to at most half its encoded length. The inverse and the slope have closed forms, so the shader, the headset's renderer and the CPU paths share the same math, which `kestrel_foveation::Axis` implements and tests. Image pixel `p` of the band lands at `p - center * (image length - picture length)` in the picture. `Axis::aligned` moves a center to the nearest multiple of 1 / (image length - picture length), where that is a whole pixel, so that the band's pixels are copied. A band off that grid is blurred twice, in the picture and on the headset. The center moves by at most half a step. If the picture is fewer than 50 pixels shorter than the image, that can be more than 0.01 of the image, and then the center stays where it was.

The shader maps each picture pixel's center back into the image and averages the image over the pixel's footprint there: up to 8 by 8 bilinear samples spaced evenly across it, one where the footprint is a pixel or less. sRGB images are averaged in linear light. `Foveation::IDENTITY` scales the image uniformly to the picture, which the session sends a headset that cannot undo the warp. Without a warp the shader reads the image texel for texel, as before.

## QP ramp

With `Config::qp_ramp`, each frame can carry a `QpRamp` in `InputImage::qp_ramp`: a rectangle of the picture whose blocks are coded `most` QP steps below rate control's QP, and an offset that shrinks to 0 over `length` of the picture past the rectangle's edge. Rate control still holds the bitrate, so in a frame that needs all of it the rectangle gains what the other blocks give up. A frame that needs less than the bitrate loses nothing outside the rectangle. `QpRamp::around_band` puts the rectangle on the full-resolution band of a foveation warp, where the band lies in the picture. Blocks of the alpha band are coded as finely as the rectangle. In AV1 each QP step of `most` counts as 6 steps of the quantizer index.

The offsets go to the encoder through `VK_KHR_video_encode_quantization_map`, as a quantization delta map: an `R16_SINT` image with one texel per block, in linear tiling and host-visible memory, which the encoder writes before a frame whose ramp differs from the last one's. The session is created with `ALLOW_ENCODE_QUANTIZATION_DELTA_MAP` and its parameters with `QUANTIZATION_MAP_COMPATIBLE`, and every frame names the map, which holds zeros for a frame without a ramp. `takes_quantization_maps` says whether a GPU has the extension and its feature. `Device::new` enables them where it does, and a caller of `Device::from_raw` enables them and sets `RawDevice::quantization_map`. `Limits::qp_ramp` and `Limits::av1_qp_ramp` say whether the H.265 and AV1 encoders take a map at every bit depth they encode. `Encoder::new` returns `Error::Unsupported` for a `Config::qp_ramp` the device or codec cannot take.

## View

`ViewScaler` fills the VR View ([view.md](view.md)). It scales a rectangle of an eye image to an output size and writes the result to a `ViewBuffer` in host-visible memory as BGRx rows: B, G, R and 255 for each pixel, sRGB-encoded, `width * 4` bytes per row. The rectangle is a `ViewCrop` in fractions of the image. `ViewCrop::around` gives the largest one with the output's aspect ratio, centered on a point as closely as the image's edges allow.

The pass reads the same formats as the conversion. Each output pixel is the average of the image over its footprint: up to 4 by 4 bilinear samples spread across it, one where the footprint is a texel or less. sRGB images are averaged in linear light and re-encoded. UNORM images pass through as stored, which fits Monado's squasher images, UNORM images that hold sRGB values.

`ViewScaler::submit` creates a view of the image's layer, records the pass and submits it to the compute queue under its lock, with the conversion's barrier on earlier writes to that queue. It leaves the image's layout as it is. `ViewScaler::wait` waits on the pass's fence, then invalidates the buffer's memory if it is not host-coherent. `ViewBuffer` prefers host-cached memory, since the CPU reads every byte. A scaler has one pass in flight at a time. The pass's GPU time has not been measured.

## Stream

- H.265 Main or Main 10, 4:2:0, high tier. The level is the lowest from 5 up that allows the coded size, `Config::max_frame_rate` and the bitrate, or the driver's highest if none does.
- The first frame and any frame after `request_idr` or an error is an IDR picture. Every other frame is a P picture that references one earlier frame: the frame before it or, after `request_recovery(n)`, frame `n` if the encoder still holds it. If it does not, the frame is an IDR picture. The GOP is infinite.
- `EncodedFrame` carries the frame's number, counted from 0 for each encoder, and the number of the frame it references.
- The encoder keeps the reconstructed pictures of the last 15 frames in a DPB of 16 slots (the driver's `maxDpbSlots`, at most 16). A recovery frame drops the pictures after its reference, because a decoder that recovers from that reference never had them. A frame references a picture less than 128 frames back, half the range of the 8-bit POC LSB, so that a decoder that skipped the frames in between still derives the picture order count.
- The reference picture set of each P picture holds its reference alone, and the SPS declares a DPB of two pictures. A decoder that skips the frames between a reference and the recovery frame, as the client does ([client.md](client.md)), sees a stream in which every P picture references the picture decoded before it.
- Rate control follows `Config::rate_control`. The default is CBR at the configured bitrate with a virtual buffer of one frame interval rounded up to whole milliseconds (12 ms at 90 Hz). The session uses CBR with a buffer of two frame intervals and quality level 1, or level 0 where level 1 would take more than half the frame interval for both eyes, unless told otherwise ([session.md](session.md#running)). `RateControlMode::Vbr` makes the bitrate the average and `peak_percent` percent of it the most, and `buffer_frames` sets the virtual buffer in frame intervals. The buffer starts full. The stream's level is chosen for the most bitrate. `set_bitrate` changes the bitrate from the next frame on, up to the bitrate the encoder was created with. The next frame records a rate control command with the new bitrate and the same mode and buffer, without a reset, so the stream continues with P pictures. `set_frame_rate` changes the frame rate rate control plans for, and with it the virtual buffer, in the same way. The level stays the one chosen for `Config::max_frame_rate`, the highest rate it may set.
- `Config::quality_level` selects the driver's encode quality level. The session parameters are created for it, and the first frame's control command resets the session and sets the level, since a reset sets level 0 and encoding needs the level the parameters were created for. Rate control commands leave the level as it is. The encoder logs the settings `vkGetPhysicalDeviceVideoEncodeQualityLevelPropertiesKHR` prefers for the level at debug level and uses none of them, as the stream fixes each one (see [RADV](#radv)).
- VPS, SPS and PPS come from `vkGetEncodedVideoSessionParametersKHR` and precede every IDR picture.
- Filler data NAL units are removed from the output (see below).

## AV1

`Config::codec` selects H.265 or AV1. AV1 uses the Main profile at 8 or 10 bits, from the same NV12 or P010 pictures and conversion. It needs `VK_KHR_video_encode_av1` and its `videoEncodeAV1` feature on the device. `encodes_av1` says whether the GPU has both. `Device::new` enables them where it does, and a caller of `Device::from_raw` enables them and sets `RawDevice::av1`. `Limits::av1` and `Limits::av1_ten_bit` say whether the encoder takes each bit depth.

- Each frame is a temporal unit: a temporal delimiter OBU, the sequence header OBU from `vkGetEncodedVideoSessionParametersKHR` before a key frame, and the frame OBU the driver writes. Every OBU carries its size field. Padding OBUs are dropped.
- The level is the lowest high tier level from 5.0 up that allows the frame size, frame rate and peak bitrate (AV1 specification, annex A.3), up to the driver's highest, chosen as for H.265.
- AV1 cannot crop, so the encoder takes only pictures whose sides are multiples of its alignment: the coded picture alignment and the picture granularities, 8x2 on RADV. `Encoder::new` returns `Unsupported` for other sizes. `Limits::picture_multiple` gives the multiple, and the session rounds its sizes down to it ([session.md](session.md#eye-size)).
- Every frame refreshes all eight reference slots. An inter frame predicts from `LAST_FRAME` in slot 0 and takes its entropy coding state from that frame. A decoder that skipped the frames between a recovery frame and its reference therefore still holds the reference in every slot, so recovery works as for H.265. The stream has no order hints, so a recovery frame may reference any frame the encoder holds, without H.265's 128-frame limit.
- The sequence header turns every optional coding tool off, as AMD's own encoder does (`radeon_bs_av1_seq` in Mesa's `radeon_bitstream.c`). CDEF is off too, as in ffmpeg's `av1_vulkan`: RADV passes the frame's CDEF strengths to the hardware instead of choosing them. Without order hints, frames cannot use compound prediction, skip mode or motion field projection, and the encoder predicts from one reference only. RADV turns loop restoration off itself.
- BT.709 primaries and matrix, the sRGB transfer function and full range, as for H.265. AV1 cannot signal chroma at the centre of each 2x2 block, so the chroma sample position is left unknown.
- A frame larger than one tile allows, 2304 superblocks of 64x64 (`MAX_TILE_AREA`, AV1 section 3), is cut into uniformly spaced tile rows, and columns past 64 superblocks across. With `pTileInfo` null, RADV codes such a frame as one tile. libdav1d rejects that stream, and the Steam Frame's decoder returns no pictures for it at 10 bits: a 2704-pixel eye with its alpha band, coded at 2704x3396, is 43 by 54 superblocks. `encodes_an_av1_picture_larger_than_one_tile` decodes that size with libdav1d.
- Rate control, the quality level, `set_bitrate` and `set_frame_rate` work as for H.265.

## RADV

Measured on an RX 9070 XT with Mesa 26.3.1:

- The input picture granularity is 64x16, so a 1832x1920 eye is coded as 1856x1920 and 2160x2160 as 2176x2160. The SPS conformance window crops the padding, which the shader fills by repeating the edge pixels.
- 64x64 CTBs only, transform blocks 4 to 32, level 6.1 at most, maximum bitrate 1 Gbit/s, one active reference picture, one encode queue. Both eyes share that queue.
- CBR pads every picture to the bitrate with filler data NAL units: `radv_video_enc.c` sets `enabled_filler_data` for all pictures. In the 1832x1920 test at 50 Mbit/s the stream was exactly 50.0 Mbit/s, and 89% of it was filler. The encoder drops filler, so the configured bitrate is an upper bound and frames are as small as the content allows.
- AV1 on the same GPU: Main at 8 and 10 bits up to level 6.1, 9 DPB slots, `LAST_FRAME` as the only single reference, a coded picture alignment of 8x2, 64x64 superblocks and up to two tile columns. RADV writes the frame header from the picture info (`radv_enc_av1_obu_instruction`) and chooses the tiles when `pTileInfo` is null, as one tile even where AV1 needs more. The validation layers require `pSegmentation` to be null.
- `VkQueueFamilyQueryResultStatusPropertiesKHR::queryResultStatusSupport` is reported as 64 rather than `VK_TRUE`, so the encoder tests it for nonzero.
- `maxDpbSlots` is 17, and `maxActiveReferencePictures` and `maxPPictureL0ReferenceCount` are 1 (`vulkaninfo --show-video-props`). RADV takes the reference picture from the DPB slot in `RefPicList0[0]` (`radv_enc_params_hevc` in Mesa's `src/amd/vulkan/radv_video_enc.c`, tag `mesa-26.3.1`) and writes the slice header's short-term reference picture set from the application's `pShortTermRefPicSet` (`radv_enc_hevc_st_ref_pic_set`). The application therefore chooses which held picture a frame references, with short-term references only.
- `VK_KHR_video_encode_intra_refresh` is exposed with block, block-row and block-column modes, cycles of up to 256 frames and one active reference picture. For each frame RADV passes the firmware only the offset and size of the refresh region (`radv_enc_intra_refresh`). It does not read `VkVideoReferenceIntraRefreshInfoKHR`, which tells the implementation which regions of a reference picture are not refreshed yet, and Mesa's source does not show whether the VCN firmware keeps motion vectors in refreshed regions from pointing into unrefreshed ones.
- `VK_KHR_video_encode_quantization_map` is exposed for H.265 with delta maps of one `R16_SINT` texel per 64x64 block, in optimal, linear and DRM modifier tiling, and offsets from -51 to 51. On VCN 5, `radv_enc_qp_map_input` has the firmware copy the image into a buffer bound to the session, and `radv_enc_qp_map` passes that buffer as a delta map whatever the rate control mode. With CBR the stream kept its bitrate and the blocks with a negative offset gained quality ([results/qp-ramp.md](results/qp-ramp.md)). AV1 has the same maps with quantizer index offsets from -255 to 255, and the firmware writes the frame header's delta-Q parameters itself. With a map, AV1 frames of content below the bitrate grew past their share of it ([results/qp-ramp.md](results/qp-ramp.md#av1)).
- `VK_VALVE_video_encode_rgb_conversion` is exposed. It is not used yet: the encoder would read the compositor's RGB image directly, which then has to be created with the video profile and `VIDEO_ENCODE_SRC` usage. That belongs with the compositor's output image design.
- `maxQualityLevels` is 4. `radv_enc_op_preset` maps levels 1, 2 and 3 to VCN's balanced, quality and high quality presets, and level 0 to the speed preset on VCN 5, as on the RX 9070 XT. For every level the preferred settings are rate control mode `DEFAULT`, flags `ATTEMPT_HRD_COMPLIANCE`, a GOP and IDR period of 60, no B pictures, one sub-layer and one L0 reference (`radv_GetPhysicalDeviceVideoEncodeQualityLevelPropertiesKHR`, and the encoder's debug log). With `ATTEMPT_HRD_COMPLIANCE` a new rate control resets rate control state, which a bitrate change mid-stream should not do, so the encoder leaves it out. RADV reads none of the H.265 rate control flags.
- VBR is VCN's peak-constrained VBR (`radv_enc_rate_control_method`). RADV enables filler data for every picture in either mode. On a film clip at 50 Mbit/s, VBR streams ran at 78 to 98 Mbit/s, above a peak of 1.5 times the average ([results/encoder-quality.md](results/encoder-quality.md)).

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

`recovers_from_an_older_frame` encodes 90 frames at 2160x2160. Before frame 20 it asks to recover from frame 17, as after losing frames 18 and 19, and before frame 60 from frame 2, which the encoder no longer holds. Frame 20 references frame 17 and frame 60 is an IDR picture. ffmpeg decodes the stream without frames 18 and 19 with no error, at a mean PSNR of 52.2 dB, 48.0 dB for the lowest frame. The recovery frame is 11,749 bytes, the frame it references 4,924 and the two IDR frames 59,415 and 81,707; the content pans by 4 pixels per frame, so the recovery frame codes three frames of motion. With a reference picture set that names the previous frame instead of frame 17, the test fails: ffmpeg reports `Could not find ref with POC 19`.

`follows_a_bitrate_change_without_a_keyframe` encodes 270 frames at 1832x1920 and 50 Mbit/s, lowers the bitrate to 2 Mbit/s at frame 90 and raises it back at frame 180. Leaving out the first 10 frames after each change, the stream ran at 4.02, 1.33 and 3.94 Mbit/s, every frame after the first was a P picture, and ffmpeg decoded it without error at a mean PSNR of 52.8 dB. With `set_bitrate` doing nothing, the middle part ran at 3.83 Mbit/s and the test failed.

`follows_a_frame_rate_change_without_a_keyframe` encodes 180 frames at 1832x1920 and 2 Mbit/s, which the test content fills, and raises the frame rate from 90 to 120 at frame 90. Leaving out the first 10 frames after the start and the change, frames averaged 2690 bytes before the change and 2080 after, 0.773 of their size against the 0.75 that 90/120 predicts. Every frame after the first was a P picture, and ffmpeg decoded the stream without error. With `set_frame_rate` doing nothing, frames averaged 2755 bytes after the change and the test failed.

`keeps_the_quality_level_and_vbr_through_a_bitrate_change` encodes 270 frames of noise over moving bars at 1832x1920, which no streaming bitrate holds, three times: at the default settings, at quality level 3, and with VBR at a peak of 200% and a buffer of 2 frames. Each lowers the bitrate from 50 to 10 Mbit/s at frame 90 and raises it at frame 180. Leaving out the first 10 frames after lowering it, the GPU encode took 13.83 ms per frame at level 3 against 1.42 ms at level 0, and the largest VBR frame was 361,109 bytes against 14,904 bytes with CBR. ffmpeg decoded both streams without error. With the rate control command setting level 0, level 3 took 1.42 ms after the change, and with it setting CBR, the largest VBR frame was 14,642 bytes; the test failed both times.

In AV1, from the same tests:

| | 1832x1920, 50 Mbit/s | 2160x2160, 60 Mbit/s, level 1 | 2160x2160 10-bit, 50 Mbit/s |
|---|---|---|---|
| GPU encode, mean | 1.48 ms | 2.28 ms | 1.92 ms |
| Bitrate, padding removed | 15.9 Mbit/s | 19.7 Mbit/s | 10.2 Mbit/s |
| PSNR, mean of all frames (lowest frame) | 55.0 dB (44.0 dB) | 55.1 dB (44.2 dB) | 54.7 dB (44.2 dB) |

`recovers_from_an_older_frame_in_av1` repeats the recovery test in AV1. libdav1d decodes the stream without frames 18 and 19 at a mean PSNR of 53.0 dB, 43.7 dB for the lowest frame.

On the same 1832x1920 content, AV1 rate control fell short where the content needs far more than the bitrate. At a 2 Mbit/s target the stream ran at 2.86 Mbit/s with a mean PSNR of 27.3 dB, where H.265 held 1.98 Mbit/s at 35.5 dB. At 4 Mbit/s AV1 ran at 4.1 Mbit/s for 28.7 dB, and H.265 at 3.6 Mbit/s for 40.7 dB. At 10 Mbit/s, which the content needs less than, AV1 used 3.4 Mbit/s for 46.9 dB and H.265 4.0 Mbit/s for 45.8 dB. With every frame a key frame, AV1 reached 35.4 dB at 22.7 Mbit/s and H.265 33.6 dB at 22.2 Mbit/s, so the low-bitrate loss is in inter frames. In each of these runs U had the lowest PSNR of the three planes, in both codecs. `holds_a_constrained_bitrate` therefore has no AV1 counterpart.

The conversion reads an image that was uploaded just before, so it is probably served from the GPU's cache; a compositor output written just before encoding should behave the same.

## Tests

The GPU tests in `crates/kestrel-encode/tests/encode.rs` are ignored by default, as they need a GPU with H.265 and AV1 encode and the ffmpeg CLI. Run them in the dev shell:

```sh
nix develop --command cargo nextest run -p kestrel-encode --run-ignored only --no-capture --test-threads 1
```

`a_qp_ramp_moves_bits_to_its_region` encodes 1832x1920 at 2 Mbit/s with and without a ramp of 10 around the middle: the middle's PSNR rose from 35.9 to 44.5 dB and the top left corner's went from 36.4 to 36.8 dB, in streams of 253 and 256 kB. `a_qp_ramp_moves_bits_to_its_region_in_av1` does the same in AV1, where the middle rose from 27.4 to 34.3 dB and the stream grew from 362 to 514 kB, so it checks no size. `keeps_the_foveated_band_at_full_resolution` encodes a 2160x2160 eye at 1404x1404 with the band reaching 0.1 of the eye to each side of the center, and compares the band's 432x432 pixels in the decoded stream with the same pixels of the source: 51.7 dB mean PSNR, against the 40 dB threshold of the unwarped tests. `encodes_on_a_device_from_raw_handles` runs one through `Device::from_raw` with a counting `QueueLock` and checks that every submission took it. `encodes_both_eyes_at_once` encodes two streams on separate threads on one device. `rejects_what_the_device_cannot_use` covers a 1.0 instance version, an oversized picture and a missing encode queue. `encodes_steam_frame_eye_at_the_session_defaults` encodes a 2160x2160 eye at the session's defaults for 90 Hz: 60 Mbit/s, CBR with a 2-frame buffer and quality level 1. `the_limits_say_which_sizes_an_encoder_takes` checks that `Limits::ten_bit` reports Main 10, and creates an encoder at those settings for 144 Hz, at 96 Mbit/s and at 200 Mbit/s, the most the daemon's `bitrate` setting takes. `encodes_steam_frame_eye_in_main_10` and `keeps_the_foveated_band_in_main_10` repeat two of the tests in Main 10, compared at 10 bits with a 10-bit reference: 53.9 dB mean PSNR on the whole eye and 53.6 dB in the band. ffprobe must report the `Main 10` profile. `encodes_quest2_eye_in_av1`, `encodes_steam_frame_eye_in_av1_at_the_session_defaults` and `encodes_steam_frame_eye_in_av1_ten_bit` encode in AV1, and ffmpeg decodes them with libdav1d. `av1_takes_only_aligned_pictures` checks that an AV1 encoder takes 2160 pixels across and refuses 2164. `the_limits_say_which_sizes_an_encoder_takes` also checks that `Limits` reports AV1 at both bit depths. CI has no GPU, so these run by hand.

`crates/kestrel-encode/tests/view.rs` runs the view pass on a 64x48 pattern, uploaded as `R8G8B8A8_UNORM` and as `R8G8B8A8_SRGB`. A 30x22 crop at its own size must equal the source bytes. Scales to a half and a quarter must give each 2x2 or 4x4 block's mean, within 0.5 of a code for UNORM and within 1 for sRGB, where the mean is taken in linear light. A shader that takes one bilinear sample per pixel fails the quarter-size tests. Run them alone with `-E 'binary(view)'` added to the command above. With the Khronos validation layer (1.4.363) and synchronization validation they report nothing.

Each encoding test encodes moving content, checks the frame types and the Annex B or OBU framing, decodes the stream with `ffmpeg` and `ffprobe` (frame count, size, profile, colour range), and compares every decoded frame with a CPU BT.709 conversion of the source using ffmpeg's `psnr` filter. Replacing the shader's BT.709 luma weights with BT.601 ones drops the mean PSNR to 29.5 dB, and limited range luma drops it to 34.0 dB; both fail the 40 dB threshold. The Vulkan validation layers (1.4.363) report no errors on these tests, the AV1 ones included. Without the quality level in the session parameters, they report `VUID-vkCmdEncodeVideoKHR-None-08318` for the frames encoded at level 3.

## Picture quality

`crates/kestrel-encode/examples/quality.rs` encodes a lossless clip with the encoder as the session does: upload, conversion to NV12 or P010 and Vulkan Video encode. It records each frame's size and GPU times, decodes the stream with ffmpeg and scores every frame with libvmaf against the clip converted to YUV 4:2:0 the way the conversion shader does it, with the same function the GPU tests use. The scores then measure compression alone. Its documentation comment lists the options and outputs. The dev shell's ffmpeg has no libvmaf, so it runs with nixpkgs' `ffmpeg-full`. [results/encoder-quality.md](results/encoder-quality.md) has its scores for the quality levels, rate control modes, buffers and bitrates. With `--foveation` it encodes through the warp, samples each decoded frame back to the source's size through the inverse with the headset's Catmull-Rom filter, and scores the whole frame and its central third ([results/foveation.md](results/foveation.md), which used a bilinear filter). With `--qp-ramp` it encodes with a QP ramp around the frame's center ([results/qp-ramp.md](results/qp-ramp.md)). With `--ten-bit` it encodes Main 10 and scores against a 10-bit reference. `--ten-bit-reference` scores an 8-bit stream against the same 10-bit reference, so the two bit depths can be compared. Besides VMAF, PSNR and SSIM, libvmaf reports CAMBI, its banding index ([results/ten-bit.md](results/ten-bit.md)).

## Not implemented

- GPUs whose drivers do not allow storage writes to the encode input picture need an intermediate image and a plane copy. WiVRn's code takes that path on NVIDIA. `Encoder::new` returns `Error::Unsupported` when the image format query rejects storage use; this is untested on other drivers.
- Clamping the bitrate to the driver maximum is not tested: on RADV the maximum (1 Gbit/s) is above what any H.265 level allows, so `Encoder::new` fails with `Unsupported` before encoding.
- Intra refresh. It spreads the cost of a keyframe over a cycle of frames. The client decodes no frame whose reference is missing ([client.md](client.md)), so after a loss it would show nothing new until a cycle ends, which is longer than waiting for one IDR picture. Whether RADV's refreshed regions avoid unrefreshed ones is not known (see [RADV](#radv)).
