# Quest 3 probe results

This is what a Quest 3 offers a KestrelVR client. The data comes from two runs of a small OpenXR probe APK, plus `adb` queries. The probe is not part of the repository. It is a NativeActivity built with:

- `android-activity` 0.6.0
- `openxr` 0.22
- `ash` 0.38
- the `ndk` 0.9 media bindings
- `mdns-sd` 0.22

It bundles the Khronos OpenXR loader 1.1.65 from Maven Central. It was packaged with cargo-apk 0.10.0 against NDK 27.3.13750724 and built at `opt-level` 2.

**Run 1** checked what the runtime and GPU offer. It did the following:

1. Created an instance and a Vulkan 1.1 device through the runtime.
2. Ran empty frames for 10 s.

**Run 2**, with `com.oculus.feature.PASSTHROUGH` added to the manifest, ran three parts:

1. **OpenXR.**
   - A Vulkan 1.3 device was created through the runtime.
   - A passthrough layer was shown for 25 s.
   - The trigger actions were bound only through `/interaction_profiles/oculus/touch_controller`, as `kestrel-client` binds them, and each trigger pull sent a haptic pulse.
   - It requested 120 Hz and then 90 Hz.
2. **mDNS.** It browsed the LAN for 8 s.
3. **Decoding.** It decoded 90-frame clips through MediaCodec into an ImageReader and imported the decoded buffers into Vulkan.

Both runs were on 2026-11-25 with the headset worn. In run 2 the wearer saw the room and felt each controller vibrate on a trigger pull.

## Headset

- Model `Quest 3`.
- Android 14, API level 34, build `UP1A.231005.007.A1`. The page size is 4 KiB (`getconf PAGESIZE`).
- The OpenXR runtime is `Oculus` 207.297.0. It reports system `Meta Quest 3` with vendor id 0x2833.
- Over USB the headset is 2833:5012. Its ADB interface is class ff/42/01, which systemd's uaccess rule covers, so `adb` worked on NixOS without a udev rule.

## Loader and session

- The loader asked both runtime brokers (`org.khronos.openxr.runtime_broker` and `system_runtime_broker`), and both returned no cursor. It then loaded the runtime from `/odm/etc/openxr/1/active_runtime.aarch64.json`.
- The manifest declared the `<queries>` provider for both broker authorities anyway.
- In both runs the session went through IDLE, READY, SYNCHRONIZED, VISIBLE and FOCUSED. After the exit request it went through STOPPING, IDLE and EXITING.
- The Khronos loader links only `libc`, `libdl`, `liblog`, `libandroid` and `libm`. The APK needs no `libc++_shared.so`.

## OpenXR

- There are 79 instance extensions. The client's two required extensions are present: `XR_KHR_convert_timespec_time` and `XR_KHR_vulkan_enable2`.
- Also present:
  - `XR_FB_display_refresh_rate`
  - `XR_FB_foveation`, `XR_FB_foveation_configuration` and `XR_FB_foveation_vulkan`
  - `XR_FB_space_warp` and `XR_EXT_frame_synthesis`
  - `XR_META_touch_controller_plus`
  - `XR_EXT_hand_tracking` and `XR_EXT_hand_tracking_data_source`
  - `XR_EXT_palm_pose`
  - `XR_EXT_user_presence`
  - `XR_EXT_local_floor`
  - `XR_KHR_composition_layer_depth`, `XR_KHR_composition_layer_cylinder` and `XR_KHR_composition_layer_equirect2`
  - `XR_KHR_visibility_mask`
  - `XR_META_recommended_layer_resolution`
  - `XR_META_virtual_keyboard`
- Not present: `XR_EXT_eye_gaze_interaction` and `XR_META_foveation_eye_tracked`.
- Recommended view size is 1680x1760 per eye at 1 sample. The panel is 2064x2208. The maximum view size and swapchain size are both 8192x8192, with 32 layers.
- Reference spaces are `LOCAL`, `VIEW` and `STAGE`.

### Passthrough

- Without `com.oculus.feature.PASSTHROUGH` in the manifest:
  - The runtime does not offer `XR_FB_passthrough`.
  - The only blend mode is opaque.
- With the feature declared (`required="false"`, as WiVRn and ALVR declare it):
  - `XR_FB_passthrough` is offered, and the blend modes are opaque and alpha blend.
  - `xrCreatePassthroughFB` and `xrCreatePassthroughLayerFB` (purpose reconstruction) both succeeded with `IS_RUNNING_AT_CREATION`.
  - The room was visible behind the passthrough layer while the frames were submitted with the opaque blend mode.
  - No permission was needed.
- Meta documents the manifest requirement at https://developers.meta.com/horizon/documentation/native/android/mobile-passthrough/.

### Refresh rate

- The rates are 72, 80, 90 and 120 Hz.
- In run 2, the runtime switched to 90 Hz at session creation, then dropped to 72 Hz 27 ms after FOCUSED, without a request.
- A request for 120 Hz took effect 42 ms later. A request for 90 Hz took effect 25 ms later. Each change came with an `XrEventDataDisplayRefreshRateChangedFB` event.
- In run 1, which made no request, the rate stayed at 90 Hz while FOCUSED. An app cannot rely on the starting rate.

### Time

- `xrConvertTimespecTimeToTimeKHR` returned an `XrTime` equal to the `CLOCK_MONOTONIC` nanoseconds it was given.
- Converting back returned the same value.
- `CLOCK_BOOTTIME` was 86,948 s ahead of `CLOCK_MONOTONIC`.
- The first predicted display times were 17 to 28 ms after `xrConvertTimespecTimeToTimeKHR(now)`.

### Controllers

- With bindings suggested only for `/interaction_profiles/oculus/touch_controller`, the runtime bound the Touch Plus controllers to that profile for both hands.
- The probe saw 14 left and 20 right trigger pulls.
- Each `xrApplyHapticFeedback` (amplitude 1, 200 ms, unspecified frequency) returned `XR_SUCCESS` and was felt.

## Vulkan

- The OpenXR runtime's Vulkan requirement is API 1.0.0 to 1.2.0.
- A Vulkan 1.3 instance and device were nevertheless created through `xrCreateVulkanInstanceKHR` and `xrCreateVulkanDeviceKHR`, with `samplerYcbcrConversion`, `dynamicRendering` and `synchronization2` enabled. That device carried the session and 2395 frames with passthrough.
- The device is an Adreno (TM) 740 with Vulkan 1.3.295 and Qualcomm's driver, build `810c66ceb7`, dated 06/24/26. The vendor id is 0x5143.
- There are 137 device extensions. They include:
  - `VK_ANDROID_external_memory_android_hardware_buffer`
  - `VK_EXT_queue_family_foreign`
  - `VK_KHR_sampler_ycbcr_conversion`
  - `VK_KHR_dedicated_allocation`
  - `VK_KHR_multiview`
  - `VK_EXT_fragment_density_map`, `VK_EXT_fragment_density_map2` and `VK_QCOM_fragment_density_map_offset`

  `adb shell cmd gpu vkjson` lists no video extensions, so there is no Vulkan video decode.
- Queue family 0 has graphics, compute and transfer with 4 queues.
- Swapchain formats include `R8G8B8A8_SRGB` and `R8G8B8A8_UNORM`.

## Decoders

From `/vendor/etc/media_codecs.xml`, these are the hardware video decoders relevant to streaming:

| Codec | Name | Bitrate up to | Blocks per second up to | Low-latency feature |
|---|---|---|---|---|
| H.265 | `c2.qti.hevc.decoder` | 160 Mbit/s | 7,776,000 | no |
| H.265 | `c2.qti.hevc.decoder.low_latency` | 70 Mbit/s | 3,916,800 | yes |
| AV1 | `c2.qti.av1.decoder` | 160 Mbit/s | 7,776,000 | no |
| AV1 | `c2.qti.av1.decoder.low_latency` | 70 Mbit/s | 3,916,800 | yes |
| H.264 | `c2.qti.avc.decoder` | 220 Mbit/s | 7,776,000 | no |
| H.264 | `c2.qti.avc.decoder.low_latency` | 70 Mbit/s | 3,916,800 | yes |

- The decoders in the table accept 96x96 to 8192x8192 at up to 480 fps, with 16x16 blocks and up to 16 concurrent instances.
- There is also a multiview H.265 decoder, `c2.qti.mvhevc.decoder` (`video/x-mvhevc`), plus VP9 and Dolby Vision decoders.

### Decode test

The clips were 90 frames of ffmpeg's `testsrc2` with added noise, BT.709 limited range, no B-frames, one keyframe:

- 1680x1760 at about 21 Mbit/s: H.265 Main, H.265 Main 10, AV1 Main and H.264 High.
- 2064x2208 at about 28 Mbit/s: H.265 Main.

Each decoder rendered into an `AImageReader` with format `PRIVATE`, usage `GPU_SAMPLED_IMAGE`, and 4 images.

- **Serial tests** fed the next frame as soon as the previous picture arrived.
- **Paced tests** fed two decoders at once at a fixed rate.
- **Latency** is measured from `queueInputBuffer` to the picture acquired from the reader. The step from output buffer to acquired image took 0.1 to 0.2 ms in every test.

| Test | Component | Keys | Latency p50 / p95 / max (ms) | Most frames held |
|---|---|---|---|---|
| H.265 8-bit 1680x1760 | `hevc.decoder.low_latency` | Qualcomm | 4.08 / 4.88 / 8.79 | 1 |
| H.265 8-bit 1680x1760 | `hevc.decoder` | none | 4.08 / 4.99 / 6.09 | 1 |
| H.265 8-bit 1680x1760 | `hevc.decoder` | Qualcomm, `low-latency` | 4.19 / 4.78 / 6.28 | 1 |
| H.265 8-bit 1680x1760 | `hevc.decoder` | ALVR's: `operating-rate` max, `priority` 0, Qualcomm | 5.47 / 6.40 / 6.55 | 1 |
| H.265 8-bit 1680x1760 | platform's choice (`hevc.decoder`) | Qualcomm | 4.10 / 4.88 / 7.15 | 1 |
| H.265 10-bit 1680x1760 | `hevc.decoder.low_latency` | Qualcomm | 4.35 / 4.96 / 7.94 | 1 |
| AV1 8-bit 1680x1760 | `av1.decoder.low_latency` | Qualcomm | 4.16 / 5.61 / 6.94 | 1 |
| H.264 8-bit 1680x1760 | `avc.decoder.low_latency` | Qualcomm | 4.39 / 5.06 / 7.11 | 1 |
| H.265 8-bit 2064x2208 | `hevc.decoder.low_latency` | Qualcomm | 5.54 / 6.61 / 8.35 | 1 |

The Qualcomm key is `vendor.qti-ext-dec-low-latency.enable` = 1.

- No decoder held more than one frame in any serial test, with or without the low-latency component or keys.
- `low-latency` (`KEY_LOW_LATENCY`) and the Qualcomm key made no measurable difference to the default component.
- ALVR's `operating-rate` and `priority` settings made it about 1.4 ms slower.
- On every decoder, the codec service logged "Early nofity can't be enabled, either SWFences or picture order is disabled". The probe did not try the keys that message refers to.

Paced tests, two `hevc.decoder.low_latency` instances at once:

| Size and rate per decoder | Latency p50 per decoder (ms) | Pictures later than one interval |
|---|---|---|
| 1680x1760, 90 fps | 4.47 and 5.24 | 0 and 0 of 90 |
| 1680x1760, 120 fps | 5.63 and 4.53 | 1 and 0 of 90 |
| 2064x2208, 120 fps | 7.38 and 5.65 | 11 and 6 of 90 |

Both eyes at the recommended size fit at 120 fps. Both eyes at the panel size and 120 fps need 4,272,480 blocks per second, above the 3,916,800 the low-latency component lists. There, 7 to 12% of pictures took longer than the 8.3 ms interval.

### Hardware buffers in Vulkan

- **8-bit:** every 8-bit decoder (H.265, AV1, H.264) produced the same buffer description:
  - AHardwareBuffer format 0x7FA30C06, a Qualcomm vendor format.
  - Usage includes `GPU_SAMPLED_IMAGE` and vendor bits.
  - Row stride 1792 at 1680 wide, and 2176 at 2064 wide.
- **10-bit H.265:** format 0x7FA30C09 with stride 1728.

The buffer formats' exact layout (UBWC compression or not) is unverified.

`vkGetAndroidHardwareBufferPropertiesANDROID` reported:

| | 8-bit | 10-bit |
|---|---|---|
| Vulkan format | `UNDEFINED` | `UNDEFINED` |
| External format | 0x1fa | 0x28e |
| Allocation at 1680x1760 | 4,784,128 bytes | 6,127,616 bytes |
| Memory types | `0b10` | `0b10` |
| Suggested model and range | BT.709, narrow | BT.709, narrow |
| Suggested chroma offsets | midpoint | midpoint |
| YCbCr linear filter | yes | yes |

- With each external format, the probe created a full import, every step of it succeeding for 8-bit and 10-bit alike:
  - a YCbCr conversion (BT.709, full range, linear chroma filter)
  - an image with `ExternalFormatANDROID`
  - a dedicated memory allocation importing the buffer
  - a view
  - a sampler
- The suggested range matched the clips' limited range. The KestrelVR encoder writes full range (`docs/encode.md`), so the client sets the range itself.

## mDNS

- Without a Wi-Fi multicast lock, `mdns-sd` 0.22 found and resolved the PC's `_wivrn._tcp` record, which Avahi publishes, 0.1 s after browsing started.
- It reported the record's IPv4 and IPv6 addresses on `wlan0`.
- The app was in the foreground with the screen on.
- Whether discovery keeps working in the background or with the display off was not checked.

## What it means for the client

- **Packaging.** A Nix-built NativeActivity APK with the Khronos loader reaches FOCUSED. The manifest needs `com.oculus.feature.PASSTHROUGH` for the lobby's passthrough.
- **Vulkan 1.3 works through the runtime,** so `crates/kestrel-client/src/xr/gpu.rs` needs no fallback to 1.2 on this headset.
- **Zero-copy decode works.**
  - MediaCodec output imports into Vulkan through an external format, for 8-bit and 10-bit.
  - The renderer's NV12 sampler with a fixed `VkFormat` (`crates/kestrel-client/src/xr/renderer.rs`) needs a path that builds the conversion, sampler and pipeline from the buffer's external format.
- **Decode latency is about 4 ms** at the recommended eye size with any of the low-latency settings or none.
- **Decoder capacity.** Two decoders at once keep up at 90 and 120 fps at that size. At the full panel size and 120 fps they fall behind on some frames.
- **The runtime picks the starting refresh rate and can change it unasked.** The stream follows the headset's rate (protocol 1.5, `docs/session.md`). A rate the user chooses has to be requested after FOCUSED, or again when `XrEventDataDisplayRefreshRateChangedFB` reports a rate the client did not ask for. Requests take effect within about 40 ms.
- **The clock base needs no conversion.** `XrTime` is `CLOCK_MONOTONIC` in nanoseconds, the base `kestrel-transport` uses (`crates/kestrel-transport/src/time.rs`).
- **The existing controller bindings work** on Touch Plus without the `XR_META_touch_controller_plus` profile, and haptics arrive.
- **mDNS discovery works without JNI** for a multicast lock, at least in the foreground.
