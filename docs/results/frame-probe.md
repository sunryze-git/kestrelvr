# Steam Frame probe results

`kestrel-probe` 0.1.0 (built with `cargo xtask frame-build`) on a Steam Frame running SteamOS 0.5.10, kernel 7.2.0, with SteamVR (`steamvr.service`) active as the game-mode session. The headset was not worn, and the probe's OpenXR session is created and destroyed without running frames, so no session states beyond creation were observed. The full report is [frame-probe.json](frame-probe.json).

## How it ran

Over SSH, from a directory holding the binary, inside the Steam Linux Runtime 4 arm64 that Steam installed:

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-probe --json --decode --output frame-probe.json
```

The runtime is `steamrt4` 4.0.20261021.265997. No `PRESSURE_VESSEL_*` variable was set, and OpenXR was found without `PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES`. The relative `--output` path landed in the working directory. Run outside the runtime, the probe reports OpenXR as unavailable (`libopenxr_loader.so.1: cannot open shared object file`), and Vulkan, V4L2 and `--decode` give the same results as inside. Nothing needed fixing in the probe or the build.

## OpenXR

- Runtime: SteamVR/OpenXR 2.19.4, system `SteamVR/OpenXR : cv`, vendor 0x28de. It has 52 extensions, listed in the JSON.
- Present: `XR_KHR_convert_timespec_time`, `XR_KHR_vulkan_enable2` and `XR_KHR_vulkan_enable`, `XR_EXT_eye_gaze_interaction`, `XR_EXT_hand_tracking`, `XR_EXT_hand_tracking_data_source`, `XR_EXT_hand_interaction`, `XR_VALVE_frame_controller_interaction`, `XR_FB_display_refresh_rate`, `XR_FB_foveation` with `XR_FB_foveation_configuration` and `XR_FB_foveation_vulkan`, `XR_META_foveation_eye_tracked`, `XR_FB_space_warp`, `XR_EXT_frame_synthesis`, `XR_KHR_composition_layer_depth`, `XR_KHR_visibility_mask`, `XR_EXT_user_presence`, `XR_MND_headless`.
- Position and orientation tracking: both. Primary stereo only. Field of view is mutable.
- Recommended view size 1728x1728 per eye at 1 sample; maximum 8192x8192. Maximum swapchain 8192x8192, 16 layers.
- Blend modes: opaque and alpha blend.
- Refresh rates: 72 Hz only, current 72 Hz.

The probe lists extension names. It does not read the hand-tracking data sources, create actions, or enumerate the Frame controller's interaction profile path.

## Vulkan

- Device: Turnip Adreno (TM) 750, integrated GPU, Vulkan 1.4.363 (loader 1.4.363), Mesa 27.0.0-devel (git-4e819fcaa2).
- Supported device extensions: `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`, `VK_EXT_image_drm_format_modifier`, `VK_EXT_queue_family_foreign`, `VK_KHR_sampler_ycbcr_conversion`. The `samplerYcbcrConversion` feature is on.
- No `VK_KHR_video_queue`, so no Vulkan video decode. `vulkaninfo` also lists `VK_EXT_fragment_density_map`, `VK_EXT_fragment_density_map_offset`, `VK_QCOM_fragment_density_map_offset` and `VK_KHR_fragment_shading_rate`.

The probe checks extensions and features only. Whether Turnip imports an Iris dmabuf as an NV12 image has not been tried.

## V4L2

The decoder is `/dev/video22` (also `/dev/video-dec0`), `iris_decoder`, driver `iris_driver`, multi-planar M2M. The encoder is `/dev/video23`.

| OUTPUT | Frame sizes | CAPTURE formats |
|---|---|---|
| H.264, HEVC, VP9, AV1 | 96x96 to 8192x8192, step 1x1 | NV12, Q08C, P010, Q10C |

Q08C and Q10C are Qualcomm's compressed 8-bit and 10-bit formats. The probe enumerates what the driver offers and does not decode 10-bit, AV1 or H.264 streams.

## Hardware decode test

`--decode` decodes the bundled 2160x2160 H.265 Main clip and passed in each of three runs (inside the runtime twice, outside once):

| Check | Result |
|---|---|
| Pictures | 60 of 60, first after 14.5 to 15.3 ms |
| Decode time | median 1.83 ms, p95 1.89 to 1.97 ms, max 14.5 to 15.3 ms (the first picture) |
| Layout | NV12 2160x2160, modifier 0x0, luma stride 2176, chroma at offset 4734976 (2176 x 2176) |
| Pictures match libavcodec | 60, none differ |
| Resume after flush | 0 drained, first picture frame 30, 30 pictures |
| Corrupt frame 1 | keyframe requested at frame 1, no pictures before the keyframe, recovered at frame 30 |

## What it means for the client

- The OpenXR runtime is SteamVR's, so `XR_KHR_convert_timespec_time` and `XR_KHR_vulkan_enable2` are there and the client's two required extensions are met. Eye gaze and eye-tracked foveation extensions are available for later.
- The client should not assume more than 72 Hz. The client sends the rates from `XR_FB_display_refresh_rate` in `Hello`, which here is the single entry 72 Hz. session.md describes a fixed 90 Hz stream, which this headset does not offer.
- The runtime recommends 1728x1728 per eye, not the 2160x2160 in architecture.md. The probe does not show whether 2160x2160 is the panel size or a supported render size.
- The `v4l2` backend's assumptions held on a real driver: NV12 linear with chroma at stride times the coded height (2176 for a 2160 picture), pictures in order, one per access unit, damaged input flagged, flush and resume working. A decode takes under 2 ms at 2160x2160.
- The decoder lists P010, Q10C and AV1 on this kernel. Neither 10-bit nor AV1 has been decoded yet.
- The decoder link is still open at its last step: the dmabufs have modifier 0, which `VK_EXT_image_drm_format_modifier` can import as linear, but the probe has not created a Vulkan image from one.
