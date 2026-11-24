# Monado spike

Phase 0 spike from [architecture.md](../architecture.md) sections 4, 11 and 14: build the pinned Monado with a KestrelVR `xrt_instance`, link a Rust core through `cxx` and Corrosion, and run `hello_xr` against it.

Sources below are paths in Monado at commit `8b259763fdd23c46592fd4cdd30b4eea997d4b70` (the pin in [server/monado/monado-rev](../../server/monado/monado-rev), taken from WiVRn's `monado-rev`) and in WiVRn at commit `04837ba215b90fae63fa49d4166f54cd364e536b`. Line numbers refer to those commits.

## Components

| Piece | Where | Notes |
|---|---|---|
| CMake top level | `server/monado/CMakeLists.txt` | Fetches Monado and Corrosion (v0.6.1, pinned by commit) with `FetchContent`, configures Monado with `monado_set_options`, builds `kestrel-session` and the OpenXR runtime library `libopenxr_kestrel.so` |
| Instance | `server/monado/instance.cpp` | Implements `xrt_instance_create`. `create_system` builds a `b_system`, static system devices with one HMD, the legacy space overseer and Monado's null compositor |
| HMD | `server/monado/hmd.cpp` | Stereo HMD, 1832x1920 per eye. `get_tracked_pose` calls the Rust core |
| Session main | `server/monado/main.cpp` | Calls `ipc_server_main` |
| Rust core | `crates/kestrel-session` | `staticlib` with a `cxx` bridge: `start_session()` and `predicted_head_pose(at_timestamp_ns) -> Pose` |

The spike needs no Monado patches. The IPC socket, pid file and runtime library get KestrelVR names (`kestrel_comp_ipc`, `kestrel.pid`, `openxr_kestrel`) so the session does not collide with an installed Monado or WiVRn.

The compositor is Monado's null compositor (`src/xrt/compositor/null/null_compositor.c`). It is itself a `comp_base` target: it creates a `VkDevice`, accepts swapchains and frames from `comp_multi`, and drops them in `layer_commit`. The session has since replaced it with a target of the same structure that hands frames to the encoders ([session.md](../session.md)); Monado's build still needs the null compositor module enabled for `XRT_FEATURE_OPENXR`.

## Build and run

From the repository root:

```sh
nix develop --command cmake -S server/monado -B build/session -G Ninja -DCMAKE_BUILD_TYPE=RelWithDebInfo
nix develop --command cmake --build build/session
```

The first configure clones Monado from gitlab.freedesktop.org and Corrosion from GitHub, and the first build runs `cargo install cxxbridge-cmd` at the `cxx` version in `Cargo.lock`, unless a matching `cxxbridge` is on `PATH`. Both need network access. Corrosion is pinned by commit; `cxxbridge-cmd` is fetched from crates.io by version. Outputs:

- `build/session/kestrel-session`, the service
- `build/session/openxr_kestrel-dev.json`, a runtime manifest pointing at the build tree

Run the service, then `hello_xr` from `openxr-loader` in another shell:

```sh
nix develop --command build/session/kestrel-session
nix develop --command env XR_RUNTIME_JSON=$PWD/build/session/openxr_kestrel-dev.json hello_xr -g Vulkan2 -ff Hmd -vc Stereo -v
```

`hello_xr` quits on any input or EOF on stdin, so a scripted run must keep its stdin open, for example `(sleep 3; echo) | hello_xr ...`. The service stops on SIGINT or SIGTERM. Useful log variables: `RUST_LOG` for the Rust core, `XRT_COMPOSITOR_LOG=trace` for per-frame compositor calls, `XRT_COMPOSITOR_NULL_FPS` for the null compositor's frame rate (default 20).

An `xtask` was not added: the two commands above are the whole build. The `monado` CI job checks the C++ formatting and runs the `-Werror` build.

## Result

[monado-session.log](monado-session.log) (an excerpt: startup, supported semaphores, the first frame, shutdown) and [monado-hello_xr.log](monado-hello_xr.log) are from one run on an RX 9070 XT (RADV), with `RUST_LOG=kestrel_session=trace XRT_COMPOSITOR_LOG=trace` and `hello_xr` running for 3 seconds:

- `hello_xr` selects "Monado: KestrelVR HMD", creates a Vulkan session and two 1832x1920 swapchains, reaches `XR_SESSION_STATE_FOCUSED` and exits with status 0.
- The full service log, not committed, shows 61 `LAYER_COMMIT` frames (20 Hz for about 3 s), 236 swapchain acquire and release pairs from the app, and 180 head pose queries answered by the Rust core.
- The service shuts down cleanly on SIGTERM with status 0.

## Build dependencies

Required by Monado's top-level `CMakeLists.txt` for this configuration:

| Dependency | Why | nixpkgs |
|---|---|---|
| CMake 3.22 or newer (3.28 for `server/monado`) | build | `cmake` |
| Python 3 | code generation for IPC and bindings (line 82) | `python3` |
| Eigen 3 | math (line 101) | `eigen` |
| libudev | `find_package(udev REQUIRED)` on Linux (line 190), even with `XRT_HAVE_LIBUDEV` off | `systemdLibs` |
| `glslangValidator` | `cmake/SPIR-V.cmake` fails without it; the render shaders in `aux_render` are needed by `comp_util` | `glslang` |
| Vulkan headers and loader | `XRT_HAVE_VULKAN`, required by every compositor module | `vulkan-headers`, `vulkan-loader` |

cJSON, the OpenXR headers and nanopb are vendored in `src/external`. Optional dependencies (SDL2, OpenCV, libusb, GStreamer, D-Bus, systemd) are off, and no Monado device drivers are linked.

Monado options set through `monado_set_options` (`cmake/MonadoSetOptions.cmake`), which turns every other option off: `XRT_HAVE_VULKAN`, `XRT_MODULE_AUX_RENDER`, `XRT_MODULE_AUX_SHADERS`, `XRT_MODULE_COMPOSITOR`, `XRT_MODULE_COMPOSITOR_CLIENT`, `XRT_MODULE_COMPOSITOR_MULTI`, `XRT_MODULE_COMPOSITOR_NULL`, `XRT_MODULE_COMPOSITOR_UTIL`, `XRT_MODULE_IPC`, `XRT_MODULE_OPENXR_STATE_TRACKER`, `XRT_FEATURE_OPENXR`, `XRT_FEATURE_SERVICE`. Monado's OpenXR extension features keep their defaults.

Embedding problems, all handled in `server/monado/CMakeLists.txt`:

- `src/xrt/targets/libmonado/CMakeLists.txt` reads `CMAKE_PROJECT_VERSION`, so the top-level project needs a `VERSION`. Monado also reports that version as the OpenXR runtime version.
- `monado_set_options` lives in the Monado tree, so FetchContent downloads Monado with a non-existent `SOURCE_SUBDIR` and `add_subdirectory` runs after the options are set.
- Monado's `git describe` returns `HEAD-HASH-NOTFOUND` in a FetchContent checkout, so `GIT_DESC` is set to the pin.
- CMake's C++20 module scanner (`clang-scan-deps`) bypasses the Nix compiler wrapper and cannot find standard headers; scanning is off.

## Threading model

Threads that call into KestrelVR code, in the IPC service:

| Thread | Created at | Calls into the target |
|---|---|---|
| Main thread | `ipc_server_main_common`, `src/xrt/ipc/server/ipc_server_process.c:1124` | `xrt_instance_create` (line 357), then `xrt_instance_create_system` (line 857) before the main loop. The loop only accepts connections and polls (`ipc_server_mainloop_linux.c`) |
| One thread per app connection | `ipc_server_process.c:1110`, body `ipc_server_client_thread` in `ipc_server_per_client_thread.c:484` | Every IPC request from that app: device queries (`xrt_device_get_tracked_pose` at `ipc_server_handler.c:2107`, `xrt_device_get_view_poses` at line 2163, space locates at lines 702 to 828), and the native compositor's `create_swapchain`, `import_swapchain`, `import_fence`, `create_semaphore`, which `comp_multi` forwards directly (`src/xrt/compositor/multi/comp_multi_compositor.c:410-470`) |
| "Multi Client Module" | `comp_multi_system.c:889`, loop `multi_main_loop` at line 526 | All frame calls on the native compositor: `begin_session` and `end_session`, `predict_frame`, `mark_frame`, `begin_frame`, `layer_begin` and the `layer_*` calls, `layer_commit` (lines 526-625). One thread for all apps |
| "Multi Client Module: Waiter", one per app | `comp_multi_compositor.c:1049`, body `run_func` at line 242 | Waits on the app's fence or timeline semaphore (`xrt_compositor_fence_wait`, `xrt_compositor_semaphore_wait`), then moves the app's layers to the slot the multi thread picks up. Calls no target code besides the fence and semaphore objects the target created |

Consequences for KestrelVR:

- The HMD's `get_tracked_pose` runs concurrently on every app thread and on the multi thread (the null compositor calls `xrt_device_get_view_poses` in `layer_commit`, `null_compositor.c:479`). Everything the bridge exposes to devices must be thread-safe.
- Swapchain creation (on an app thread) and `layer_commit` (on the multi thread) can run at the same time on one `VkDevice`. Both submit to the main queue, so all queue use goes through the queue mutex (below).
- By the time the target's `layer_commit` runs, the Waiter thread has already waited for the app's GPU work, and `comp_multi` passes `XRT_GRAPHICS_SYNC_HANDLE_INVALID` (`comp_multi_system.c:594`). The target can read the swapchain images without further synchronization with the app.
- `comp_base` (`src/xrt/compositor/util/comp_base.c`) implements swapchains, fences, semaphores, layer accumulation and a default `wait_frame`. A target implements `begin_session`, `end_session`, `predict_frame`, `mark_frame`, `begin_frame`, `discard_frame`, `layer_commit` and `destroy` (`comp_base.h`). Pacing uses `u_pc` helpers; the null compositor's fake pacer shows the minimal version.

## Swapchains and sync between app and service

- Images are allocated by the service, on its own `VkDevice`: `comp_swapchain_create` calls `vk_ic_allocate` (`src/xrt/compositor/util/comp_swapchain.c:548`) with exportable memory of type `VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT` (`src/xrt/auxiliary/vk/vk_image_allocator.c:64`).
- The memory fds go back to the app in the reply to `swapchain_create` (`src/xrt/ipc/server/ipc_server_handler_swapchain.c:84-145`), sent with `SCM_RIGHTS` over the Unix socket (`src/xrt/ipc/shared/ipc_message_channel_unix.c:206`). The app imports them with `VkImportMemoryFdInfoKHR` (`src/xrt/auxiliary/vk/vk_helpers.c:470`). OPAQUE_FD only works when app and service use the same driver and GPU; the service reports its GPU's device UUID to the app (`client_vk_deviceUUID`, set in the null compositor's `compositor_init_vulkan`).
- Frame sync, chosen by the app-side Vulkan client compositor (`src/xrt/compositor/client/comp_vk_client.c`):
  1. If both sides can import and export timeline semaphores (lines 898-903), the service creates a timeline semaphore and exports it as `VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_OPAQUE_FD_BIT` (`comp_semaphore.c:82`, `vk_sync_objects.c:53`). The app signals a value per frame and commits with `layer_commit_with_semaphore`; the Waiter thread calls `vkWaitSemaphores` (`comp_semaphore.c:37`). The spike used this path: a 2 s run with `IPC_LOG=trace` dispatched `compositor_layer_sync_with_semaphore` once per frame (39 times). RADV reports opaque-fd timeline semaphores but not sync-fd ones (session log, "Supported semaphores").
  2. Otherwise the app exports a fence as `VK_EXTERNAL_FENCE_HANDLE_TYPE_SYNC_FD_BIT` (`vk_sync_objects.c:112`) and passes the fd with `layer_commit`; the service imports it temporarily (`vk_sync_objects.c:360`).
  3. Otherwise the app waits on the CPU before committing.
- Whether OPAQUE_FD memory and timeline semaphores behave the same on the NVIDIA proprietary driver is still unverified (architecture.md section 4).

## Vulkan from Rust with ash on Monado's device

Unreproduced: the results in this section come from a throwaway build whose code was not committed, so nothing here can be rebuilt from the repository. After `null_compositor_create_system`, C++ passed the handles from the compositor's `vk_bundle` to a Rust function through the bridge, and Rust loaded them with ash 0.38:

- Handles: `vk_bundle` (`src/xrt/auxiliary/vk/vk_helpers.h`) holds `vkGetInstanceProcAddr`, `instance`, `physical_device`, `device`, `main_queue` and `encode_queue` (`struct vk_bundle_queue`: `queue`, `family_index`, `index`, `mutex`). From the system compositor, the bundle is `((struct comp_base *)multi_system_compositor(xsysc)->xcn)->vk`. In a KestrelVR `comp_base` target the target owns the bundle directly.
- Loading: `ash::Entry::from_static_fn(StaticFn { get_instance_proc_addr })`, `ash::Instance::load(entry.static_fn(), instance)`, `ash::Device::load(instance.fp_v1_0(), device)`. No ash-side instance or device creation is needed.
- Queue lock: Monado guards each queue with an `os_mutex`, which wraps a `pthread_mutex_t` (`vk_queue_lock` and `vk_queue_unlock`, `vk_helpers.h:818-835`). Monado submits to the main queue from app threads (`comp_swapchain.c:286`, `vk_sync_objects.c:145`, `vk_cmd.c:86`). Passing `&queue->mutex.mutex` to Rust and calling `libc::pthread_mutex_lock` and `pthread_mutex_unlock` around `vkQueueSubmit` worked: an empty submit on the main queue and on the encode queue both returned `VK_SUCCESS`. WiVRn shares the same mutex from C++ (`server/compositor/compositor.cpp:729-731`, `server/utils/wivrn_vk_bundle.h`).
- Vulkan Video: with `VK_KHR_synchronization2`, `VK_KHR_video_queue`, `VK_KHR_video_encode_queue` and `VK_KHR_video_encode_h265` added to the optional device extensions that the compositor passes to `comp_vulkan_init_bundle`, Monado created an encode queue (family 3 on the RX 9070 XT; `src/xrt/auxiliary/vk/vk_bundle_init.c:969-978`). From Rust, `vkGetPhysicalDeviceVideoCapabilitiesKHR` reported H.265 Main encode up to 8192x4352 with CBR and VBR, and `vkCreateVideoSessionKHR` for 1832x1920 succeeded. No frames were encoded.

Driving Vulkan from Rust with ash on Monado's device works, with these limits:

- The target must request the video extensions when it creates the device. Monado's `vk_bundle_init.c` enables the `synchronization2` and `videoMaintenance1` features when their extensions are on, but it creates a single encode queue and the null compositor asks for a Vulkan 1.0 instance (`null_compositor.c:198`). One encode queue per eye, or newer features, need the target to create the instance and device itself and hand them to Monado with `vk_init_from_given` (`vk_bundle_init.c:1242`), as WiVRn does (`server/compositor/compositor.cpp:699`). That can be done from Rust with ash, with C++ only calling `vk_init_from_given`.
- Every Rust submission must take the Monado queue mutex. The bridge has to expose it as a raw pointer whose lifetime the C++ side guarantees, which needs `unsafe` on the Rust side.
- ash 0.38 has the video extensions only as raw function pointer tables (`ash::khr::video_queue::Device::fp()`), so encoder code calls them through `unsafe` function pointers. ash master, which architecture.md section 11 plans to pin, adds AV1 encode and intra refresh.

For the open point in architecture.md section 11, these results point toward keeping the compositor stage and Vulkan Video encoding in Rust, pending a committed probe that reproduces them. Encoding real frames is untested.

## Size of the C++ layer

The spike's layer is 207 lines of C++ (`instance.cpp` 112, `hmd.cpp` 74, `hmd.h` 12, `main.cpp` 9) plus 82 lines of CMake. The bridge is 2 functions.

For comparison, WiVRn's equivalent pieces: `target_instance_wivrn.cpp` 106 lines, `driver/wivrn_hmd.cpp` 264, `driver/wivrn_controller.cpp` 1100, `driver/wivrn_session.cpp` 1448 (system devices, roles, network), `compositor/compositor.cpp` 836 (the `comp_base` target). WiVRn's server is about 23,500 lines of C++ in total, most of it encoding, networking and the layer squasher. KestrelVR puts encoding and networking in Rust and uses Monado's layer squasher.

Estimate for KestrelVR's layer at phase 1: instance and session main about 150 lines, HMD about 150, two controllers with the Touch binding profile about 500, a `comp_base` target that only paces frames and hands committed images and their poses to Rust about 600, bridge glue about 200. Roughly 1,500 to 2,000 lines, if device creation and queue sharing stay as above.

## Open items

- The controllers, and the compositor and frame submission that replaced the spike's null compositor, are described in [session.md](../session.md).
- `openxr_kestrel-dev.json` points at `libmonado.so`, which is not built because nothing needs it yet.
- The IPC server creates its own listening socket and refuses to start while another service holds `kestrel.pid` in the runtime directory (`u_process_create_if_not_running`, `ipc_server_process.c:331`). When `kestrel-server` spawns sessions it will want to own the socket. WiVRn patches Monado to accept a listening socket from its parent (`patches/monado/0002-Use-extern-socket-fd.patch`); Monado's alternative is systemd socket activation, which needs `XRT_HAVE_SYSTEMD` (`get_systemd_socket` in `ipc_server_mainloop_linux.c`).
- No `clang-tidy` config yet; the C++ is formatted with the repository `.clang-format` and built with `-Wall -Wextra -Werror`. The `monado` CI job checks the format and builds it.
