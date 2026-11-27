# Session

`kestrel-session` is the OpenXR runtime process of [architecture.md](architecture.md) section 4. It runs while `kestrel-server` runs, and headsets connect and disconnect under it one at a time ([Connections](#connections)). It is Monado's IPC service with KestrelVR's instance, HMD and compositor from `server/monado/`, linked with the Rust core in `crates/kestrel-session`, which encodes committed frames with `kestrel-encode` and sends them with `kestrel-transport`.

## Startup

1. Monado's `ipc_server_main` calls `xrt_instance_create`, which calls `start_session`. The Rust core creates the "KestrelVR headset" PipeWire sink and the "KestrelVR headset microphone" source ([Audio](#audio)), opens the key store ([security.md](security.md), "Keys on disk"), listens on the socket `kestrel-server` passed ([server.md](server.md#sessions)), or without the daemon on `--listen` or `KESTREL_LISTEN` (default `0.0.0.0:9770`, `kestrel_proto::DEFAULT_PORT`), creates a Vulkan 1.3 instance and device with `ash` (`vulkan.rs`) on a GPU with a graphics and compute family and an H.265 encode family, with the extensions Monado's compositor helpers load by their KHR names, reads the last headset's display from `display.json` in the key directory, and starts the event thread, which accepts headsets. It returns without waiting for one. The display gives Monado's eye size: the one the headset's `Hello` reported, rounded down to even numbers (1832x1920 if it reported none), at the headset's display rate (90 Hz if it named none). If the encoder cannot take that size at that rate and bitrate, the session uses the largest size it takes with both sides scaled by the same share ([Eye size](#eye-size)). Without the file, apps see 1832x1920 at 90 Hz.
2. `create_system` builds the HMD with that eye size and refresh rate and the last headset's fields of view and IPD ([Views](#views)), named after the last headset ([What apps see](#what-apps-see)), a left and a right controller (`controller.cpp`), and the system compositor: Monado's `comp_multi` on top of `kestrel::create_system_compositor` (`compositor.cpp`), a `comp_base` target.
3. The compositor calls `vulkan_device` for the instance and device `start_session` created. C++ passes the handles to `vk_init_from_given` and calls `start_encoders` with the main queue's mutex, which becomes the encoders' `QueueLock`. `start_encoders` starts one thread per eye. Each creates its encoder for the first headset. It also creates the VR View's node ([VR View](#vr-view)).
4. Monado creates its IPC socket, `$XDG_RUNTIME_DIR/monado_comp_ipc`, and apps can connect, with or without a headset. The socket path must stay under 108 bytes. It has Monado's own name because Steam's pressure-vessel shares only `monado_comp_ipc` and `wivrn/comp_ipc` into a game's container, so a Steam game reaches the session without launch options. A standalone Monado service cannot run beside a session. Before Monado starts, `main.cpp` removes a socket that refuses connections, which a killed session leaves behind.

The compositor offers apps only the colour formats the encoder reads (8-bit RGBA and BGRA, UNORM or sRGB) and the depth formats.

## Connections

The event thread accepts a headset on the transport server, streams to it until its connection ends, and then waits for the next. Monado and its apps keep running throughout. The thread checks for a headset every 20 ms and holds the server's lock only for the check, so that the link thread can turn pairing on and off in between.

Each headset's stream is set up from its own `Hello` and the settings in effect when it connects: kestrel-server's last `stream` message over the link ([server.md](server.md#link)), or else the command line.

- The eye size, fields of view and IPD are Monado's, whatever the headset reported, since Monado's HMD keeps the ones it was created with.
- The display rate is the one the headset names ([Display rate](#display-rate)), or Monado's if it names none.
- The codec is H.265, 10-bit where both sides support it, or AV1 where the headset asks for it and the GPU encodes it ([Bit depth](#bit-depth)).
- The bitrate starts at two thirds of a megabit per eye frame at that display rate unless `--bitrate` or kestrel-server's `bitrate` sets another: 60 Mbit/s per eye at 90 Hz and 80 Mbit/s at 120 Hz. Without either, a headset can ask for up to 200 Mbit/s per eye ([Settings from the headset](#settings-from-the-headset)).
- The foveation share is the one the headset asks for or the PC's ([Foveation](#foveation)), and the alpha band follows [Passthrough](#passthrough).

On a headset's first frame, each eye's encoder thread creates its encoder if the one it has was created with other settings: another picture size, codec, bit depth, alpha band, bitrate, frame rate or quality level. A headset that reconnects with the same settings keeps the encoders, and its first frame of each eye is an IDR picture.

The session saves each headset's display to `display.json` in the key directory once its stream starts: the eye size it reported, its display rate, whether it shows the room, its device name and vendor id, and its fields of view and IPD. The next start of the session creates Monado's system from it. If the headset's eye size, blend modes, name, vendor id, fields of view or IPD differ from those Monado's system has, the session logs `apps see another headset's display, name or views` and sends kestrel-server `display-changed`. The daemon then starts the session again once no app and no headset is connected ([server.md](server.md#sessions)).

A connection ends when the headset sends `Close`, when its link stays lost for the grace period, when another headset replaces it during the grace period (`Closed(Replaced)`, [protocol.md](protocol.md) section 4.8), and when kestrel-server sends `disconnect`. It also ends when an eye's encoder cannot be created. For `disconnect` and a failed encoder the session sends `Close` with `NORMAL` and the reason, which the headset shows. A headset that cannot decode H.265 is turned away the same way. When the session itself stops, it sends `STOPPED`, and the headset keeps trying to reconnect. Frames are no longer encoded, the controllers become untracked with inactive inputs, the head holds its last pose without the tracked flags, and the session reports `waiting`. Apps stay visible and focused, and their frames are dropped, as while a link is lost. Audio played into the sink is dropped and the microphone source plays silence.

## Threads

| Thread | Created by | Work |
|---|---|---|
| Main | Monado | IPC accept loop |
| Signals | `main.cpp` | Takes SIGTERM and SIGINT with `sigwait` and stops the session |
| One per app | Monado IPC | App requests, swapchain creation, head and controller pose queries, controller input updates and haptics |
| Multi Client Module | `comp_multi` | `predict_frame` and `layer_commit` of the target, which calls `submit_frame` |
| Waiter, one per app | `comp_multi` | Waits for the app's GPU work before its layers reach `layer_commit` |
| `kestrel-encode-left`, `kestrel-encode-right` | Rust core | Encode one eye, report that the GPU is done with the image, send the frame |
| `kestrel-events` | Rust core | Accepts headsets one after another and applies their transport events |
| `kestrel-audio-sink` and PipeWire's data thread | `kestrel-audio` | The sink's main loop, and handing each quantum to `kestrel-audio` |
| `kestrel-audio` | Rust core | Encodes the sink's audio and sends it |
| `kestrel-view` | `kestrel-view` | The VR View node's PipeWire main loop, which also copies each published frame into a PipeWire buffer |
| Accept, UDP receive, timer, control | `kestrel-transport` | The network session |

## Frame path

1. The app renders and calls `xrEndFrame`. `comp_multi`'s waiter thread waits on the app's timeline semaphore or fence on the CPU, then hands the layers to the multi thread, which calls `layer_commit` without a sync handle. The app's writes have completed at this point.
2. `layer_commit` raises the use count of every swapchain image the frame's layers read with `xrt_swapchain_inc_image_use`. If the frame is one projection layer the encoder can read in place, it calls `submit_frame` with each eye's swapchain image. Otherwise it composites the layers into one image per eye and calls `submit_frame` with those ([Layers](#layers)). `submit_frame` takes each eye's `VkImage`, array layer, format, extent, layout, view pose and FOV, and the predicted display time.
3. `submit_frame` hands each eye to its encoder thread and blocks until both `Encoder::encode` calls have returned. Each call submits the colour conversion to Monado's main queue under Monado's queue mutex and the encode to an encode queue, then waits for the GPU, so the images are no longer read when `submit_frame` returns.
4. `layer_commit` lowers the use counts. `xrWaitSwapchainImage` reaches `comp_swapchain`'s `wait_image`, which blocks while an image's use count is above zero, so an app that waits on an image the encoder or the compositor is reading blocks until the encode is done.
5. The encoder threads send the bitstreams. The frame metadata holds the display time converted to the headset's clock with the clock sync offset, the eye pose and FOV the frame was rendered for, the keyframe flag, for a client of version 1.2 or later the index of the frame that each other frame references, and with [foveation](#foveation) the warp.

Synchronization relies on three things:

- The waiter thread's CPU wait, so the encoder needs no semaphore from the app.
- Apps release images in `SHADER_READ_ONLY_OPTIMAL` to `VK_QUEUE_FAMILY_EXTERNAL` (`comp_vk_client.c`). The encoder reads them in that layout without an acquire barrier, as Monado's own compositor does.
- The use count is raised in `layer_commit`, after the app released the image. `comp_swapchain` hands images out in release order and `xrWaitFrame` keeps the app about a frame ahead of the compositor, so the app does not wait on the same image before the count is raised. Nothing enforces this for an app that runs further ahead.

A `hello_xr` run with the Khronos validation layer and synchronization validation on the session reported no errors.

## Layers

`comp_multi` passes `layer_commit` the layers of every visible app in z order: the primary app's first, then those of each overlay session (`XR_EXTX_overlay`) by its `sessionLayersPlacement`. Monado's IPC server makes overlay sessions visible and focused whether or not a primary app runs, and `comp_multi` asks for frames while any session is active, so an overlay streams on its own. `layer_commit` sends each frame down one of two paths.

### In place

The encoders read the app's swapchain images directly when the frame is a single projection layer that:

- has no colour scale and bias (`XR_KHR_composition_layer_color_scale_bias`) and no chroma key,
- is not flipped (`flip_y`, which OpenGL apps set),
- fills a swapchain image of the stream's eye size in each view.

Nothing is copied and the squasher is not used. The layer's alpha is ignored, as in the fast path of Monado's own compositor, which also requires the first condition. An alpha-blended frame is composited ([Passthrough](#passthrough)). `hello_xr` takes this path.

### Composited

Every other frame goes through `comp_render_cs_layers` in Monado's `comp_render_cs.c`, the compute layer squasher of Monado's own compositor. `LayerSquasher` (`squasher.cpp`) sets it up with `render_resources` and `render_compute` on the session's device. It draws the projection, quad, cylinder and equirect2 layers in order into two R8G8B8A8 images of the stream's eye size. It applies each layer's sub-image, eye visibility, colour scale and bias, and the `BLEND_TEXTURE_SOURCE_ALPHA` and `UNPREMULTIPLIED_ALPHA` flags. Layers in view space follow the head. Pixels that no layer covers are black, and a frame without layers streams as a black frame, which is what an app that submits no layers asks the headset to show. The session's Monado build leaves out cube and equirect1 layers, so apps cannot submit them.

If the frame has a projection layer, it is rendered for the views of the first one, so that layer is sampled without reprojection and any later projection layer is reprojected to those views. Otherwise it is rendered for the views the head device predicts for the display time ([Views](#views)), as Monado's compositor does. The frame metadata carries the views the frame was rendered for.

The squasher samples sRGB swapchains through sRGB views, blends in linear light and writes sRGB-encoded values. The encoder reads those through an R8G8B8A8_UNORM view and passes them through unchanged. The squasher reads UNORM swapchains as linear colour, as Monado's compositor does. A UNORM swapchain therefore looks darker in place than composited, because the in-place path passes its values to the encoder unchanged. A background of 30 in a UNORM swapchain came out as 96 composited.

The squasher records one command buffer and submits it to Monado's main queue under Monado's queue mutex, with a fence, and does not wait. The encoders' colour conversions go to the same queue after it and start with a barrier on all earlier writes, so they read the finished images. After `submit_frame` returns, `layer_commit` waits on the fence before it lowers the use counts. The fence has signaled by then unless the encoders skipped the frame because the link is down. The next frame reuses the two images, the command buffer and the uniform buffers.

With `XRT_COMPOSITOR_LOG=debug` the session logs the mean and largest CPU and GPU time of the composited frames every 5 s. The CPU time is spent recording and submitting the commands in `layer_commit` before `submit_frame`, so the telemetry's `commit_to_encode` does not include it. The GPU work runs on the main queue ahead of the colour conversions. Whatever of it is still running when an encoder thread starts adds to that eye's `encode_left` or `encode_right`.

## Events

- Head poses are converted to server time with the clock sync offset and go into the pose history with the velocities whose valid flags are set; samples before the first clock sync are dropped. `predicted_head_motion` interpolates poses and velocities within the history. Past the newest sample it extrapolates for at most 50 ms with that sample's velocities, and estimates a velocity the headset did not report from the two newest samples. Monado's space relations carry the reported velocities with their valid bits. Before any sample the head stands still at 1.6 m.
- Controller poses and buttons are converted to server time the same way and kept per hand ([Controllers](#controllers)).
- Audio playback reports go into the telemetry as `audio_latency` ([Audio](#audio)).
- `RecoveryRequested` queues the request for that eye's encoder thread, which answers it before the next frame: with a frame that references the frame the client names, if the encoder still holds it, otherwise with an IDR picture. The thread ignores a request whose first undecodable frame was sent before its last answer, or for a request that names no frame before its last IDR picture ([protocol.md](protocol.md) section 4.11). Each request is logged as `asked to recover`, and each answer that references a frame other than the one before it as `recovers from frame`. `Resumed` makes the next frame of both eyes an IDR picture.
- `SettingsRequested` is answered as [protocol.md](protocol.md) section 4.9 says ([Settings from the headset](#settings-from-the-headset)).
- `LinkLost` pauses encoding: `submit_frame` returns at once until `Resumed`.
- `FrameTimes` feedback goes into the telemetry and, with the frame's commit time, into the pacer. `DisplayTiming` feedback goes into the pacer, which also follows the display rate from it ([Display rate](#display-rate)).
- `Closed` ends the headset's connection, and the session waits for the next headset ([Connections](#connections)). After `Closed(Replaced)` the replacing headset is the next one.
- When Monado stops, on SIGTERM or SIGINT, its main loop exits and destroys the compositor, which calls `end_session`: the headset's connection closes and the headset receives `Close`, the encoder threads stop, and the Vulkan device is destroyed. If the transport server fails, the event thread sends the process SIGTERM.

Every bridge function catches panics and returns them as errors. The C++ layer catches `rust::Error` and logs it; `submit_frame` errors are logged once. `predicted_head_motion` and `predict_frame` log the error themselves and answer with the stationary head and a frame one 90 Hz period away.

### Apps

kestrel-server's last `app-list` message ([server.md](server.md#link)) and the number of apps connected to Monado go to the headset as `Apps` ([protocol.md](protocol.md) section 4.13). The event thread checks both after each event and at least every 500 ms, and sends `Apps` when one has changed. The transport sends the last one again when the headset resumes. At most 200 apps go to the headset, with names and the error cut to 120 bytes and apps with longer ids left out, so `Apps` stays within a control frame. `StartAppRequested` goes to kestrel-server as `start-app` if the list has the app. Without kestrel-server the session sends no `Apps`.

## Pacing

`comp_multi`'s thread asks the target for each frame's wake-up and display time, sleeps until the wake-up time and commits the app's layers. The target's `predict_frame` asks the Rust core's pacer (`pacing.rs`), which places frames so that both eyes are decoded just before the headset takes them:

- The client sends a display timing record for every frame it composes ([protocol.md](protocol.md) section 7): the predicted display time, the display period and the latch time, when it takes the newest decoded frames. The pacer converts the times with the clock sync offset and ignores records with a period outside 1 to 100 ms or a time more than a second from the server's clock. The wake-up time is at most four periods after the call. The display times form its grid. Of the last 90 records it keeps the earliest latch relative to its display time, so a late wake-up of the client's render loop does not move the deadline.
- For each frame whose eyes were both decoded, the pacer measures `submit_frame` to the later eye's decode end. That time covers both encodes (on RADV they share one encode queue and run one after the other), sending, the network, reassembly and decoding. Frames in which either eye is a keyframe are left out: keyframes are larger, and the client has already lost a frame when it asks for one. The estimate is the 90th percentile of the last 180 measured frames, or 8 ms until the first is measured.
- A margin is kept between the estimated decode end and the latch. It starts at 1 ms. When a measured frame's later eye is decoded after the latch of the display time the frame was rendered for, and the frame before it was not, the margin grows by 2 ms, up to 10 ms; a run of late frames, as a Wi-Fi stall makes, counts once. Each frame on time takes 1/64 of the margin above 1 ms away, so the extra margin halves in about 44 frames. The margin covers the slowest tenth of frames only while they keep arriving late, instead of for the 2 s a spike stays in the window.
- The next frame is the first display time on the grid whose latch is at least the estimate plus the margin away, and at least half a period after the previous frame. The compositor wakes the estimate plus the margin before that latch. Apps render for the display time, so head poses are predicted for when the headset shows the frame, and the frame metadata carries that time.

Frames decoded more than half a period before their display time wait in the client ([client.md](client.md#core-loop)), so an estimate that is too high costs latency, not frames. The latch and decode end are both headset times converted with the same offset, so a clock sync error cancels out. Until the client reports its timing, frames follow a grid at the stream's refresh rate that starts at the first prediction, with the latch at the display time.

## Display rate

The stream runs at the rate the headset's display refreshes at ([protocol.md](protocol.md) section 4.9). The session takes it from `Hello` field 10, or from field 7 if that field lists exactly one rate. Without either it streams at 90 Hz. The rate sets the encoders' frame rate, the per-frame size that pacing and `--pad-frames` work from, and the grid the pacer uses until the headset reports its timing.

During the stream the pacer reads the display period of every display timing record. When 10 records in a row show a rate more than 0.5 Hz from the current one, the session takes that rate:

- The event thread sends the headset `Settings` with the new rate and sends kestrel-server the stream's settings, which `StreamSettings` and `kestrel status` then show.
- Each encoder thread sets its rate control to the new frame rate before its next frame, without a keyframe ([encode.md](encode.md)).
- The compositor answers `xrGetDisplayRefreshRateFB` with the new rate and sends each app `XrEventDataDisplayRefreshRateChangedFB`.

Apps' frame timing follows the display period at once, because the pacer places frames on the headset's display times ([Pacing](#pacing)). `xrEnumerateDisplayRefreshRatesFB` lists the rate Monado's system was created with, since Monado hands each app the system's rates when it connects. A headset that connects at another rate than the last one changes the rate apps see in the same way. `xrRequestDisplayRefreshRateFB` changes nothing. The rate is set on the headset, and the stream follows it.

In one run on the RX 9070 XT, the headless client named 120 Hz in `Hello`, from the `refresh-millihertz` in its `stream-settings.json`. The session streamed at 120 Hz, created its encoders at 120 frames per second, and its second 5 s window counted 120.2 fps. `kestrel-probe`, run against the session, reported `120 Hz (current 120 Hz)`. In a second run, a client changed for the test switched its tick from 120 to 90 Hz 8 s after starting. The session logged the new rate, both encoders took 90 frames per second 3.6 ms later, and the next full 5 s window counted 90.0 fps. `hello_xr` received the change event (type 1000101000) 12 ms after the session took the rate, and `kestrel-probe`, started after the change, reported `120 Hz (current 90 Hz)`.

## Views

The HMD takes each eye's field of view and the IPD from `Hello` fields 14 and 15, which a headset of protocol 1.9 or later sends ([protocol.md](protocol.md) section 4.5).

- Each eye's field of view, which may be asymmetric, is what `xrLocateViews` reports for that eye. The session ignores the pair, with a warning, if an edge of either is a right angle or more from the view direction, or left is not left of right, or down is not below up, since OpenXR rejects such a view in a projection layer. Without them each eye has a symmetric 100° horizontal field of view and the vertical angles Monado's `u_device_setup_split_side_by_side` derives from it.
- The visibility mask from `xrGetVisibilityMaskKHR` is empty, so apps draw every pixel of each eye. Monado's default mask hides a triangle at each corner. Quest lenses show those corners, and the headset's reprojection brings more of the edge into view as the head turns.
- The IPD sets where `xrLocateViews` and the compositor's predicted views place the eyes. Monado's state tracker passes the HMD its fixed `OXR_DEBUG_IPD_MM` (63 by default) as the eye distance, so the HMD's `get_view_poses` uses the headset's instead. The session ignores an IPD outside 30 to 100 mm with a warning. Without one the eyes are 63 mm apart.

They come from the last headset's display in `display.json`, like the eye size ([Connections](#connections)).

## Eye size

`kestrel_encode::Limits::probe` reads what the GPU's H.265 encoder takes from `vkGetPhysicalDeviceVideoCapabilitiesKHR`: the smallest and largest coded size, the alignment a picture is padded to, the highest level and the most bitrate. `Limits::largest` scales both sides of the headset's eye size by the same share, in steps of 0.1%, until the padded size fits the coded sizes and a level up to the highest allows it at the stream's frame rate and `--bitrate`. The session logs the size it lowered to, streams it, and names it in `Settings` field 2, where the headset and `kestrel status` show it. Where the GPU encodes AV1, the session also rounds the eye size and the foveated picture size down to `Limits::picture_multiple`, 8 pixels across and 2 down on RADV, whatever the codec, because AV1 cannot crop and a later headset may ask for AV1 ([encode.md](encode.md#av1)). For a headset that gets an alpha band ([Passthrough](#passthrough)), it lowers the picture height further, to the tallest one whose height with the band is also such a multiple: with 16 down, 1632 rows become 1600, which the band makes 2016.

The display rate can rise mid-stream, so each encoder's level is the lowest that allows the eye size at 144 Hz, the Steam Frame's highest rate, or at the starting rate if that is higher. When no level up to the driver's highest allows that, the level is the driver's highest. The eye size is lowered only for the starting rate.

RADV in Mesa 26.3.1 on the RX 9070 XT lists coded sizes from 384x128 to 8192x4352, pads pictures to 64x16 and encodes up to level 6.1, which allows 2,139,095,040 luma samples a second. The largest square eye sizes that ask for 4320x4320 (200% of the Steam Frame's panel) are 4320x4320 at 90 Hz, 4206x4206 at 120 Hz and 3840x3840 at 144 Hz. An encoder created at each of those sizes started, and one 64 pixels larger on each side failed (`the_limits_say_which_sizes_an_encoder_takes` in `kestrel-encode`'s tests). With the headless client asking for 4320x4320 at 120 Hz and `hello_xr` rendering, the session logged the lowered size, created both encoders at 4206x4206 (coded 4224x4208), and the client's `Settings` named 4206x4206. Asked for 4320x4320 at 90 Hz, it streamed that size. The desktop client's software decoder took about 12 ms per eye at those sizes, so the client received 45 to 60 fps per eye. Whether the Frame's decoder takes sizes above 2488x2488 has not been tested.

## Foveation

With foveation on, the encoder warps each eye into a picture at a share of its width and height, and a band around where the eye looks keeps the eye image's resolution ([encode.md](encode.md#foveation)). The share is the one the headset asks for in `Hello` field 11 (protocol 1.6), or else `--foveation`, and at least 0.5. A headset before protocol 1.6 gets the whole eye. The share stays for the headset's connection. The next headset gets its own.

The band reaches 0.15 of the eye to each side of its center, or what the headset asks for in `Settings` field 12 (protocol 1.7), from 0.10 to 0.25 and at most a quarter of the share. A wider band would not fit in half of a side's encoded length around the middle of the eye.

The center is where a direction in the head's view space meets the image, through each frame's FOV. Monado's views look along the head, so the direction is the same in each eye's view, and it counts as far away, so both eyes' bands look along it. The direction is the headset's gaze while the session receives a tracked one: a headset of protocol 1.7 sends eye gaze records when both sides have the eye gaze bit in their tracking set, which the session always offers. Otherwise it is the fixed gaze the headset chose in `Settings` field 13, up to 15 degrees from straight ahead, and straight ahead by default. The center is then moved to the nearest position where the band's pixels map one to one onto encoded pixels, and held within the middle half of the image. Near an edge the band is narrowed on that side, so it stays inside the eye. Each frame's metadata carries the warp (protocol.md section 5.3), and `Settings` field 11 names the share. The session logs the picture size when it starts, and at debug level the left eye's band center once a second.

`src/gaze.rs` turns the gaze samples into each frame's direction, as angles right and up:

- A low-pass filter with a 30 ms time constant, after WiVRn's gaze filter ([research.md](research.md)), quiets tracker noise and the eye's small fixational movements. The band reaches about 20 degrees to each side, so the filter's lag hides inside it.
- The filtered gaze is predicted to the frame's display time at its filtered rate, for at most 50 ms and at most 0.7 rad/s, about the fastest smooth pursuit. A saccade is faster and lands within tens of milliseconds wherever it was aimed, so it is not extrapolated.
- A gaze more than 200 ms older than the frame's display time, which covers a blink, no longer counts. The frames then move to the fixed gaze, and back to the gaze when it returns, each with a 150 ms time constant, so the band never jumps from one to the other. Both eyes of a frame get the same direction.

In a foveated H.265 stream, each frame also carries a QP ramp around its band ([encode.md](encode.md#qp-ramp)): the band's blocks are coded `--qp-ramp` QP steps below rate control's QP, so more of a frame's bits go to where the eye looks. This needs a GPU with `VK_KHR_video_encode_quantization_map`, which the session enables where `kestrel_encode::takes_quantization_maps` finds it. A foveated AV1 stream gets a ramp of `--av1-qp-ramp`, which is 0 unless set. On a GPU without the extension, and in streams without foveation, frames have no ramp. If an encoder refuses the ramp although the GPU listed it, the session logs a warning and that eye streams without one.

The session logs when the band starts or stops following the gaze and tells kestrel-server, whose `StreamSettings` property shows it ([server.md](server.md#stream-settings)).

Without `--foveation` and without a share from the headset, the session encodes the whole eye. kestrel-server passes `medium` unless its `foveation` setting says otherwise, and the headset lobby asks for Medium unless the user chose another level ([server.md](server.md#settings), [lobby.md](lobby.md)). At 60 Mbit/s and 90 Hz, a share of 0.7 sharpened the center of text and blurred the edges of every clip ([results/foveation.md](results/foveation.md)). On a worn Frame, the wearer did not notice a share of 0.8 that followed the eyes ([results/frame-worn.md](results/frame-worn.md)).

## Bit depth

Before it listens, the session asks `kestrel_encode::Limits::probe` whether the GPU encodes H.265 Main 10 from P010 pictures ([encode.md](encode.md#bit-depth)), and puts H.265 10-bit in its codec set if it does. A headset that decodes and shows 10-bit puts it in its own ([client.md](client.md#10-bit-pictures)), so `Welcome`'s codec set holds it when both sides support it. The stream is then 10-bit unless the headset asks for 8-bit in `Hello` field 12, or leaves the choice to the PC and `--ten-bit` is off. The headset lobby always asks for one of the two ([lobby.md](lobby.md)). A headset that asks for 10-bit gets it whatever `--ten-bit` says. Each headset gets the codec chosen the same way from its own `Hello`. If its bit depth differs from the last headset's, each eye's encoder thread creates its encoder again in that bit depth before the headset's first frame ([Connections](#connections)). If that fails, the session ends the headset's connection and says why ([Connections](#connections)). Older headsets and PCs have no 10-bit codec, so they stream 8-bit.

The session also puts AV1 and AV1 10-bit in its codec set where `Limits::av1` and `Limits::av1_ten_bit` say the GPU encodes them, and enables `VK_KHR_video_encode_av1` on its device for them. It streams AV1 only to a headset that asks for it in `Hello` field 12. A headset that leaves the choice to the PC gets H.265 as above. A headset in another codec gets new encoders, as for another bit depth.

10-bit is on by default. On the RX 9070 XT it took the same GPU encode time as 8-bit, 0.011 ms more for the conversion, and cut banding in a dark gradient clip from a CAMBI of 6.87 to 0.49 at 60 Mbit/s, while text scored slightly higher VMAF at the same bitrate ([results/ten-bit.md](results/ten-bit.md)).

## Settings from the headset

The bitrate, bitrate mode, least bitrate, pacing and parity bounds a headset of protocol 1.4 or later asks for apply from the next frame: the encoder takes the new bitrate, the congestion controller keeps the send rate between the new least and most, and each FEC block gets parity within the new bounds. The bitrate a headset asks for is held to at most `--bitrate`, or without it to 200 Mbit/s per eye, the top of the headset lobby's stepper. The encoder's H.265 level is chosen for that most. A request above it gets the bitrate the stream started with, which is how the headset returns to the PC's default. The band and the fixed gaze of a headset of protocol 1.7 apply from the next frame too. The eye size and foveation share stay those the connection started with, since Monado's HMD and the encoders keep them. So does the codec ([Bit depth](#bit-depth)). The refresh rate follows the headset's display. The answer names the values in effect. The event thread logs each request with the settings now in effect, and sends those settings to kestrel-server, which shows them in its `StreamSettings` property ([server.md](server.md#stream-settings)). They also go there when a headset starts streaming.

## Controllers

Monado sees two Oculus Touch controllers (`XRT_DEVICE_TOUCH_CONTROLLER`), one per hand, with the inputs of `/interaction_profiles/oculus/touch_controller`: X, Y and menu on the left, A and B on the right, and squeeze, trigger, thumbstick, thumbrest, grip and aim on both. The profile has no menu button on the right, and its right `system` button may be reserved for the runtime, so the protocol's menu bit on the right hand is ignored. Apps that suggest bindings only for `/interaction_profiles/khr/simple_controller` get the trigger as select, the left menu button, grip, aim and haptics. The session advertises controller poses, buttons and axes, haptics, eye gaze and hand joints in `Welcome`.

- Grip and aim each have a pose history like the head's, so `predicted_controller_poses` interpolates and extrapolates them in the same way, for at most 50 ms. The headset reports the grip's velocity. The aim turns with the grip, and its linear velocity is the grip's plus the grip's angular velocity crossed with the offset from grip to aim, so it is known only when both grip velocities are. The pose flags come from the newest sample. Before the first sample nothing is valid, so apps see untracked controllers.
- `update_inputs`, which Monado calls when an app syncs its actions, copies the newest buttons and axes into the device's inputs with their sample time. Until the headset has sent any, the button inputs are inactive.
- `set_output` passes an app's vibration to `send_haptics`, which sends a haptics record unless the link is down or the headset did not agree to haptics. A vibration with amplitude 0, which is how Monado stops one, becomes a record with duration 0. Any other vibration with a duration of 0 or less gets duration -1 (`XR_MIN_HAPTIC_DURATION`), because Monado's state tracker treats such durations as the shortest vibration. `send_haptics` does not take the session lock, which `submit_frame` holds during an encode, so the app's `xrApplyHapticFeedback` does not wait for one.

With `RUST_LOG=kestrel_session::stream=debug` the session logs each change of a controller's buttons and axes and each vibration from an app.

### Hands

Each controller also has a conforming hand tracking input (`XRT_INPUT_HT_CONFORMING_LEFT` or `XRT_INPUT_HT_CONFORMING_RIGHT`), and Monado's system names the two controllers as its conforming hand trackers. Apps therefore get `XR_EXT_hand_tracking`, and through `XR_EXT_hand_tracking_data_source` the data source `XR_HAND_TRACKING_DATA_SOURCE_CONTROLLER_EXT`. Monado's system is created before a headset connects, so the hands are offered whether or not a headset sends hand joints.

- The hand joints a headset sends (protocol 1.10) are kept per hand, in the controller's grip space, with their time on the server's clock. A sample no newer than the last one is dropped.
- A Steam Frame's joints are moved from the Frame controller's grip to the grip of the Oculus Touch controller apps see. The session takes a headset whose runtime reports Valve's vendor id (`0x28de`) to be a Steam Frame. SteamVR's render models put the Frame's `openxr_grip` at 2.8 degrees about x and the Touch's at 20.6 degrees, with origins about 10 mm apart. xrizer finds the controller from the grip with the Touch's offset and places the hand it draws without finger tracking on it. The joints therefore turn by 17.8 degrees about x and move by about 10 mm, which keeps them on that hand.
- `get_hand_tracking` sets the hand pose to the grip predicted for the requested time, with the grip's flags, and each joint to the pose and radius the session holds for it, with its position and orientation valid and tracked. Monado's hand tracker places each joint relative to the hand pose, and the hand pose relative to the device's tracking origin in the app's space (`b_hand_tracker.cpp`), so the hand follows the grip's prediction while the fingers keep the shape the headset sampled.
- A hand is active while the `finger-tracking` setting is on, its newest joints have ACTIVE set and are at most 100 ms old, and the grip's position and orientation are valid. The setting is off by default and reaches a running session at once ([server.md](server.md#settings)). The session logs `finger tracking is on` or `finger tracking is off` when it changes.

OpenVR apps run through xrizer, which reports any located hand joints as `EVRSkeletalTrackingLevel::Full`. VRChat takes that as optical hand tracking and ignores controller gestures ([WiVRn #1130](https://github.com/WiVRn/WiVRn/pull/1130)). An xrizer that reads the data source and reports controller joints as `Partial` avoids this. xrizer also turns the OpenXR wrist into the OpenVR wrist bone with a fixed rotation that expects the wrist to face the way the palm does. SteamVR follows the OpenXR spec and points the wrist at the base of the middle finger's metacarpal, about 24 degrees to the side of the palm, so the whole hand turns by that much. An xrizer that first turns the wrist about its up axis to head along the palm avoids this. With the joints moved to the Touch grip and the wrist turned by the same angle, VRChat on a worn Steam Frame posed the hands where it draws them without finger tracking and kept controller gestures ([results](results/frame-hand-tracking.md#in-vrchat)).

## Passthrough

When the display Monado's system was created for shows the room, because that headset's `Hello` set the alpha-blend bit of its blend set (protocol 1.8), the HMD's blend modes and the system compositor's are `[OPAQUE, ALPHA_BLEND]`, so apps that take the first mode stay opaque. Without the bit apps get only `OPAQUE`. Each picture to a headset with the bit then carries an alpha band at half resolution below its colour, and the `Settings` after `SessionAccept` name it in field 14 ([passthrough.md](passthrough.md)). The session logs `apps can show the room; each picture carries its alpha at 1/2 resolution`.

`comp_multi` passes each frame's blend mode in `xrt_layer_frame_data::env_blend_mode`: the focused session's, or else the first visible one's, so an overlay that streams alone chooses it. A frame whose mode is `ALPHA_BLEND` always goes through the squasher, which writes colour premultiplied by alpha, the alpha of layers with `BLEND_TEXTURE_SOURCE_ALPHA`, 1 for other layers, and 0 where no layer covers a pixel. The encoder writes that alpha into the band, and the frame's metadata gets the alpha-blend flag. Other frames get a band of alpha 1.

A headset without the bit gets pictures without the band. Apps keep `ALPHA_BLEND` in their list, and that headset shows their frames opaque. A headset with the bit streams opaque while apps were offered only `OPAQUE`, and the session starts again for it once no app and no headset uses it ([Connections](#connections)).

## What apps see

| OpenXR query | Value |
|---|---|
| `xrGetSystemProperties` `systemName` | The device name from the last headset's `Hello`, which an OpenXR client fills with its runtime's system name: `SteamVR/OpenXR : cv` from the Steam Frame. `Monado: KestrelVR HMD` if the headset sent none or no headset's display is saved. |
| `xrGetSystemProperties` `vendorId` | The vendor id from the last headset's `Hello`: `0x28de` (Valve) from the Steam Frame. Monado's 42 if the headset sent none. |
| `xrGetInstanceProperties` `runtimeName` | Monado's, which holds the Monado revision in `server/monado/monado-rev`; version 0.1.0, the session's. |
| `xrGetCurrentInteractionProfile` | `/interaction_profiles/oculus/touch_controller` ([Controllers](#controllers)). |
| `XrSystemHandTrackingPropertiesEXT` `supportsHandTracking` | True. Each hand's joints are the ones the headset sends, with data source `CONTROLLER`. The hands are inactive while the `finger-tracking` setting is off or no current joints come ([Hands](#hands)). |
| `xrGetDisplayRefreshRateFB`, `XrFrameState` `predictedDisplayPeriod` | The headset's display rate and period ([Display rate](#display-rate)). |
| `xrEnumerateDisplayRefreshRatesFB` | The display rate Monado's system was created with. |
| `xrLocateViews` | The last headset's fields of view, and eye poses at its IPD ([Views](#views)). |
| `xrEnumerateEnvironmentBlendModes` | `[OPAQUE, ALPHA_BLEND]` when the last headset showed the room ([Passthrough](#passthrough)), else `[OPAQUE]`. |
| `XrSpaceVelocity` from `xrLocateSpace` | The head and grip velocities the headset reported and the aim's derived from the grip's; not valid where the headset reported none. |
| Head pose tracking flags | Position and orientation valid and tracked while a headset is reachable. Without one, valid but not tracked, at the last pose. |

Another headset that connects gets the same name, vendor id and eye size until the session starts again ([Connections](#connections)). `hello_xr` against a session streaming to the Frame logs `System Properties: Name=SteamVR/OpenXR : cv VendorId=10462`.

## Audio

At startup the session creates a PipeWire sink, "KestrelVR headset" (node `kestrelvr.headset`), with `kestrel-audio`'s `VirtualSink` ([audio.md](audio.md)). It stays until the session ends, through lost links, resumes and reconnects and while no headset is connected, and PipeWire removes it with the process. If PipeWire is not running, the session logs `audio output is off` and does not offer audio output. The sink does not become the default output; play into it by choosing it in the desktop's sound settings, or with `pw-play --target kestrelvr.headset`.

The `kestrel-audio` thread takes each quantum the sink receives. While the headset's link is up and it agreed to audio output, the thread encodes the quantum into 10 ms Opus packets and sends them with `ServerSession::send_audio`. Otherwise it skips the samples, so the timestamps keep counting time. The sink's callback copies each quantum into one of 64 buffers allocated at start and queues it without allocating or logging; a quantum that finds none free is dropped in the same way, and the thread logs the gap in capture times it leaves. The thread keeps the capture time of the last 500 packets to match the headset's playback reports. The CMake build links libpipewire-0.3, which it finds with pkg-config.

### Microphone

At startup the session also creates a PipeWire source, "KestrelVR headset microphone" (node `kestrelvr.microphone`), with `VirtualSource`, and offers headsets the microphone in `Welcome`. It plays silence until a headset sends its microphone, and stays while headsets come and go, like the sink. If PipeWire is not running, the session logs `the microphone is off` and does not offer it.

The microphone is off unless `--microphone` or `KESTREL_MICROPHONE` (`on`, `off`, `true` or `false`) says otherwise ([audio.md](audio.md#microphone)). The first `Settings` sets the microphone field for a headset that offered the microphone. While a session runs, kestrel-server's `microphone` link message overrides the start value, and the event thread sends the headset a `Settings` with the new value and logs `turned the headset's microphone on` or `off`.

The event thread pushes each microphone packet into a `Playout` with a 30 ms target, which the source plays from. The headset's capture reports, converted to server time with the clock sync, give the delay from the headset capturing a sample to the source playing it, `microphone_latency` in the 5 s timing summary. The summary also counts `microphone_packets`, and while the microphone is on a second line logs the buffer level, the rate correction against the headset's clock and the received, concealed, late and skipped packets and the underruns.

## VR View

`start_encoders` also creates the VR View's GPU pass and its PipeWire node, `kestrelvr.view` ([view.md](view.md)), which offers sizes up to Monado's eye size. If PipeWire is not running, the session logs `the VR View is off` and runs without the node.

While a consumer streams from the node and a frame is due at the rate it negotiated, `submit_frame` submits the view pass ([encode.md](encode.md#view)) before it hands the eyes to the encoder threads. The pass runs on Monado's main queue under its queue mutex. It reads the image of the eye the `view-eye` setting picks, before the foveation warp, the app's swapchain image in place or the squasher's image when composited, and writes the negotiated size to host-visible memory. After the encodes return, `submit_frame` waits up to 100 ms for the pass and publishes the frame, and the `kestrel-view` thread copies it into a PipeWire buffer. The encode returns early while no headset is connected, so the view also works then. Without a consumer, the view costs one atomic load per frame.

The eye is the left unless `--view-eye` or `KESTREL_VIEW_EYE` says `right`. While a session runs, kestrel-server's `view-eye` link message overrides the start value, and `submit_frame` reads it with one atomic load for each frame it captures. The crop centers on the chosen eye's straight-ahead point, from that eye's field of view.

A pass still running after 100 ms skips its frame, and the session logs `the VR View skipped a frame` the first time. No frame is captured until that pass completes. A pass that cannot be submitted logs `the VR View is off` and removes the node. The stream goes on in both cases.

`hello_xr` in place and the [layers test app](#layers-test-app) composited over it each gave a 1920x1080 frame of the 1792x1920 eye, scaled up, through `kestrel view snapshot`, with no headset connected.

## Stopping

`main.cpp` blocks SIGTERM and SIGINT in every thread before Monado starts, and its signal thread takes them with `sigwait`, so Monado's own handlers never run. A signal before Monado's main loop runs makes the loop stop as it starts, and the process exits with status 0. Once the main loop runs, a signal calls `ipc_server_stop`, and Monado asks the apps to exit, destroys the compositor and removes its IPC socket. Further signals while it stops change nothing.

## Running

Build as in [spikes/monado.md](spikes/monado.md). `kestrel-server` starts the session and pairs headsets ([server.md](server.md#running)). The session also runs on its own with a headset that has already paired. Start it first; the client and the app follow in either order:

```sh
nix develop --command build/session/kestrel-session
nix develop --command cargo run --release -p kestrel-client-linux -- 127.0.0.1:9770 --headless --frames 900 --snapshot /tmp
nix develop --command env XR_RUNTIME_JSON=$PWD/build/session/openxr_kestrel-dev.json hello_xr -g Vulkan2 -ff Hmd -vc Stereo
```

libpipewire finds the PipeWire socket in `$XDG_RUNTIME_DIR`. A session started with another `XDG_RUNTIME_DIR`, to keep its IPC socket apart, needs `PIPEWIRE_RUNTIME_DIR=/run/user/$UID` for its sink. Monado is built without libbsd, so it writes no pid file. A second session in the same `$XDG_RUNTIME_DIR` fails at start, when it cannot bind `monado_comp_ipc` (`Address already in use`). A session killed with SIGKILL leaves that socket behind; delete it before the next start. `--snapshot` saves the last decoded image of each eye as `left.ppm` and `right.ppm`. `hello_xr` quits on any input or EOF on stdin, so a scripted run keeps its stdin open, as in [spikes/monado.md](spikes/monado.md). Without `--frames`, the client streams until it is stopped.

| Flag | Environment | Effect |
|---|---|---|
| `--listen ADDR` | `KESTREL_LISTEN` | TCP address headsets connect to (default `0.0.0.0:9770`). UDP binds the same IP. |
| `--udp-port PORT` | `KESTREL_UDP_PORT` | UDP port to bind instead of a free one. |
| `--advertise-udp-port PORT` | `KESTREL_ADVERTISE_UDP_PORT` | Name this UDP port to headsets instead of the bound one, for port forwarding or relays. |
| `--name NAME` | `KESTREL_NAME` | Server name shown on the headset (default `kestrel-session`). |
| `--microphone` | `KESTREL_MICROPHONE` | Stream the headset's microphone to the `kestrelvr.microphone` source ([Microphone](#microphone)). Off by default. |
| `--view-eye left\|right` | `KESTREL_VIEW_EYE` | The headset eye the VR View shows ([VR View](#vr-view)). Left by default. |
| `--finger-tracking` | `KESTREL_FINGER_TRACKING` | Give apps hand tracking from the hand joints the headset sends with its controllers ([Hands](#hands)). kestrel-server's `finger-tracking` link message overrides it while the session runs. Off by default. |
| `--bitrate MBIT` | `KESTREL_BITRATE` | Each eye's bitrate in Mbit/s in fixed mode, or the most the congestion controller allows in adaptive mode. The default is two thirds of a megabit per frame at the display rate the stream starts at: 48, 60, 80 and 96 Mbit/s at 72, 90, 120 and 144 Hz. A frame then takes as long to send at every rate. With quality level 1 and a 2-frame buffer, text scored a VMAF 4K mean of 98.0 at 80 Mbit/s and 120 Hz ([results/encoder-quality.md](results/encoder-quality.md)). The bitrate stays when the display rate changes during the stream. A stream that starts at 72 Hz and switches to 120 Hz keeps 48 Mbit/s. With `--bitrate`, a headset can ask for no more than it. |
| `--bitrate-mode MODE` | `KESTREL_BITRATE_MODE` | `adaptive` (the default) sets each eye's encoder to the bitrate the congestion controller allows, between `--min-bitrate` and `--bitrate` ([architecture.md](architecture.md) section 6). `fixed` keeps it at `--bitrate`; the controller still runs and logs its rate. |
| `--min-bitrate MBIT` | `KESTREL_MIN_BITRATE` | Each eye's least bitrate in Mbit/s in adaptive mode (default 10). |
| `--pacing SHARE` | `KESTREL_PACING` | Share of the frame interval, 0 to 1, over which a frame of the bitrate's per-frame size is sent. A smaller frame takes proportionally less time and a larger one, such as a keyframe, the same time. 0 sends each frame at once. The default, 0.25, spreads a frame over 2.8 ms at 90 Hz; on the loopback harness it let the padded stream through a 50 KB queue that drops every unpaced frame ([results/phase2-transport.md](results/phase2-transport.md)). The encoder thread sends its eye's frame, so its encode time plus the spread must stay under the frame interval, or the next frame starts late. |
| `--min-parity RATIO`, `--max-parity RATIO` | `KESTREL_MIN_PARITY`, `KESTREL_MAX_PARITY` | Least and most parity shards per data shard. Between them each block gets the parity the loss the headset reports calls for; equal values fix it. Both are 0.1 by default: loss from a full queue raises the parity, which fills the queue further. With a fixed bitrate this kept a queue full ([results/phase2-transport.md](results/phase2-transport.md)); with adaptive bitrate and a most of 0.5, it held a 2 ms queue at about 6% loss in 2 of 6 runs ([results/phase2-adaptive-bitrate.md](results/phase2-adaptive-bitrate.md)). |
| `--pad-frames` | `KESTREL_PAD_FRAMES` | Pad every frame with a filler data NAL unit to the encoder bitrate's share of one frame, 83,333 bytes at 60 Mbit/s and 90 Hz, as RADV's CBR does before `kestrel-encode` removes it ([encode.md](encode.md)). `hello_xr` frames are about 6 KB at 2160x2160, while Beat Saber's averaged up to 79 KB over 5 s ([results/phase1-beatsaber.md](results/phase1-beatsaber.md)), and the number of shards per frame decides what loss and FEC do to it. Frames already larger, such as keyframes, are left as they are. |
| `--quality-level N` | `KESTREL_QUALITY_LEVEL` | The encoder's quality level, from 0 to one less than the driver offers. Higher levels take more GPU time per frame: on an RX 9070 XT 1.9, 2.3 to 2.5, 7.1 to 7.4 and 18.7 to 19.6 ms per eye at levels 0 to 3, at p50. Both eyes share RADV's one encode queue, so levels 2 and 3 take longer than a frame interval at 90 Hz. Level 1 raised text's VMAF 4K mean by about 0.35 over level 0 ([results/encoder-quality.md](results/encoder-quality.md)). The default is level 1 where both eyes' encode at level 1 takes at most half the frame interval, and level 0 otherwise, chosen from the size of the picture the encoder takes, the eye's or the smaller one [foveation](#foveation) encodes, and the display rate the stream starts at. The session estimates level 1 at 0.49 ns per pixel per eye: 2.25 to 2.27 ms in most runs at 2160x2160 (2.52 in one) and 3.55 ms at 2704x2704 at p50, the latter measured while other runs shared the GPU. Level 1 is then the default up to about 4.25 million pixels per eye at 120 Hz and 5.67 million at 90 Hz: 2160x2160 gets level 1 at 72 and 90 Hz and level 0 at 120 Hz. The other half of the interval is for the game, which renders on the same GPU. The estimate is below what a game session measured: at 2704x2704 and 120 Hz it puts an eye at 3.6 ms, and level 1 took 5.67 ms p50 and 8.41 ms p99 per eye in the session, which ran at 100.9 fps. At that ratio, 2160x2160 at 90 Hz would take about 65% of the frame interval for both eyes, so a game there may run better at `--quality-level 0`. The level stays when the display rate changes during the stream, since the encoder's session parameters were created for it. The default is never above the driver's highest level. |
| `--rate-control MODE` | `KESTREL_RATE_CONTROL` | `cbr`, the default, or `vbr`. With `vbr` each eye's bitrate is the encoder's average, and `--vbr-peak` times it the most ([encode.md](encode.md#stream)). |
| `--vbr-peak MULTIPLE` | `KESTREL_VBR_PEAK` | The most bitrate as a multiple of the average with `--rate-control vbr`, from 1 to 10 (default 2). |
| `--rate-buffer FRAMES` | `KESTREL_RATE_BUFFER` | The encoder's rate control buffer in frame intervals (default 2). A larger buffer lets single frames take more than their share of the bitrate, and so more time to send. At 50 Mbit/s and level 1, 2 frames raised the lowest frame's VMAF 4K from 89.5 to 94.1 on text at 120 Hz and added at most 0.11 ms to the p99 send time; 4 frames added little ([results/encoder-quality.md](results/encoder-quality.md)). |
| `--foveation SHARE` | `KESTREL_FOVEATION` | Encode each eye at this share of its width and height, from 0.5 to 1, through the foveation warp ([Foveation](#foveation)). `light` is 0.8, `medium` 0.75, `strong` 0.7, and `off`, the default, encodes the whole eye. At 60 Mbit/s and 90 Hz, 0.7 raised the VMAF 4K mean of text's central third from 99.26 to 99.88, cut the GPU encode time per eye from 2.39 to 1.29 ms at p50 and lowered the whole frame's VMAF 4K from 99.16 to 76.84 ([results/foveation.md](results/foveation.md)). A headset of protocol 1.6 or later can ask for another share. |
| `--qp-ramp OFFSET` | `KESTREL_QP_RAMP` | How far the QP of a foveated H.265 frame drops inside its full-resolution band, from 0 to 20 (default 8). The offset shrinks to 0 over a quarter of the picture past the band ([Foveation](#foveation)). 0 leaves every block to rate control. At 30 Mbit/s and a share of 0.75, 8 raised the VMAF 4K mean of text's central third from 99.01 to 99.78 and its lowest percentile from 95.83 to 98.53, for 0.04 ms more GPU encode time per eye ([results/qp-ramp.md](results/qp-ramp.md)). |
| `--av1-qp-ramp OFFSET` | `KESTREL_AV1_QP_RAMP` | The same for a foveated AV1 frame, from 0 to 20 (default 0, off). On text at 30 Mbit/s, 8 raised the center as it does in H.265. On a clip that needs less than the bitrate it raised the p99 P frame's send time from 13.1 to 30.9 ms ([results/qp-ramp.md](results/qp-ramp.md#av1)). |
| `--ten-bit on\|off` | `KESTREL_TEN_BIT` | Stream 10-bit to a headset that leaves the bit depth to the PC, where both sides support it ([Bit depth](#bit-depth)). On by default. |
| | `KESTREL_CONFIG_DIR` | Key store directory instead of `$XDG_CONFIG_HOME/kestrelvr`, which also holds `display.json`. Session and client may share one, since their files differ. |

`--bitrate`, `--bitrate-mode`, `--min-bitrate`, `--pacing`, `--min-parity` and `--max-parity` set what a stream starts with. A headset can change them during the stream ([Settings from the headset](#settings-from-the-headset)). Pacing and parity are rounded to thousandths, as the protocol carries them.

### Impaired links

`crates/kestrel-netsim/examples/relay.rs` puts a TCP and a UDP relay between the client and the session. The session binds a fixed UDP port so that the relay can be started first:

```sh
nix develop --command cargo run --release -p kestrel-netsim --example relay -- \
  --server-tcp 127.0.0.1:9770 --server-udp 127.0.0.1:9771 --seconds 60 --loss 0.01 --both-directions
nix develop --command build/session/kestrel-session --listen 127.0.0.1:9770 --udp-port 9771 --advertise-udp-port <port the relay printed>
nix develop --command target/release/kestrel-client <arguments the relay printed> --headless
```

The session names the relay's UDP port to the client, and the client names the relay's other UDP port to the session, so datagrams in both directions pass through the relay. `--both-directions` impairs both; without it, only datagrams from the session are impaired. `--profile NAME` impairs both directions as one of the named `kestrel-netsim` profiles does instead ([results/phase2-baseline.md](results/phase2-baseline.md)). The relay prints how many datagrams it forwarded and dropped in each direction. `--stall-ms 170 --stall-period-ms 270` holds every datagram for the first 170 ms of each 270 ms and then releases them at once, like the Wi-Fi stalls in [results/phase1-frame.md](results/phase1-frame.md).

### Layers test app

`crates/kestrel-session/examples/layers.rs` is an OpenXR app that submits a projection layer and two quads, or with `--overlay` the quads alone from an `XR_EXTX_overlay` session. Its images are fixed patterns, and it prints the views it located and the quads' poses, so a `--snapshot` of the stream shows whether each layer landed where the app put it. `--unorm` makes its swapchains R8G8B8A8_UNORM, `--alpha-blend` ends its frames with `ALPHA_BLEND` over a transparent projection background, and `--frames N` ends it after N frames. Run it in place of `hello_xr`:

```sh
nix develop --command env XR_RUNTIME_JSON=$PWD/build/session/openxr_kestrel-dev.json \
  cargo run --release -p kestrel-session --example layers -- --overlay
```

Started while `hello_xr` or a game runs, `--overlay` draws its quads on top of it.

WayVR's panels stream from the session, with WayVR alone and over a game. To run it:

1. Start the session with `XRT_COMPOSITOR_LOG=debug`, and connect a headset or the headless client with `--snapshot`.
2. Start a game or `hello_xr` with `XR_RUNTIME_JSON` set to the session's manifest, if WayVR should draw over it.
3. Start WayVR with the same `XR_RUNTIME_JSON`. `kestrel doctor` shows which runtime a program started without it would load.
4. The session logs `Client N connected` with WayVR's application name, and `Composited N frames` every 5 s while WayVR's panels are in the frame. Its panels show in the stream, over the game if one runs.

WayVR runs as an overlay over the primary app only if it enables `XR_EXTX_overlay`. Without the extension, WayVR is the primary app.

## Telemetry

Every 5 s the session logs p50 and p99 in milliseconds of each stage, frames per second and the bitrate of both eyes:

| Field | From | To |
|---|---|---|
| `commit_to_encode` | `submit_frame` called | Encoder thread starts the eye |
| `encode_left`, `encode_right` | Encode start | Bitstream ready |
| `gpu_encode` | GPU timestamps of the encode | |
| `send` | Bitstream ready | Last datagram sent |
| `commit_to_sent` | `submit_frame` called | Last datagram sent |
| `commit_to_received` | `submit_frame` called | Client reassembled the frame |
| `decode` | Client decode start | Client decode end |
| `commit_to_decoded` | `submit_frame` called | Client decode end |
| `commit_to_presented` | `submit_frame` called | Client composited the frame |
| `audio_latency` | The sink received a sample | The headset played it, from its playback reports, about one a second |

`audio_packets` counts the audio packets sent in the window. Client times are converted with the clock sync offset. Windows without frames or audio are not logged.

Every second the session also sends kestrel-server the same stages over that second, with both eyes' encodes as one, and the rates, loss, parity and recovery counts as a `telemetry` message on the link ([server.md](server.md#telemetry)). The event thread checks for a due second after each event and at least every 0.5 s, so a second can run up to 1.5 s when no feedback arrives; the rates use its real length.

A second line, `stream rate`, follows each window: `bitrate_mbit_per_s`, each eye's encoder bitrate averaged over the window's frames; `send_mbit_per_s`, the send rate the congestion controller allows, headers and parity included; `received_mbit_per_s`, the rate the client received over the last 0.5 s; `loss_percent`, the share of the server's datagrams lost over the last second; `parity`, the parity ratio of a frame of the bitrate's size at that loss; `decreases`, how often the delay gradient has lowered the send rate in this connection; and `causes`, how often each signal lowered it: `trend` for the delay gradient's trend line, `queue` for a one-way delay that stayed 10 ms above its least for 70 ms, and `loss` for loss above 10%. A decrease both delay signals called for counts for each. The controller runs in fixed mode too, but only adaptive mode applies its rate.

## Measurements

One run on an RX 9070 XT (RADV, Mesa 26.3.1): `hello_xr` against the session, and `kestrel-client --headless --motion --frames 2700` on the same machine, paired beforehand, which turns the head so that every frame changes. Each eye has 2701 frame records: 2699 presented and 2 superseded at startup. The session's second 5 s window:

| Stage | p50 | p99 |
|---|---|---|
| `submit_frame` to encode start | 0.01 ms | 0.02 ms |
| Encode, first eye on the queue | 1.60 ms | 3.10 ms |
| Encode, second eye on the queue | 3.05 ms | 3.10 ms |
| GPU encode | 1.45 ms | 1.46 ms |
| Send, including encryption | 0.04 ms | 0.09 ms |
| `submit_frame` to client reassembled | 1.79 ms | 3.17 ms |
| Client decode (libavcodec, software) | 2.05 ms | 2.65 ms |
| `submit_frame` to client decode end | 4.74 ms | 5.74 ms |

89.8 frames per second per eye, 8.0 Mbit/s for both eyes. From the client's records of all presented frames, decode end to present took 2.71 ms at p50 and 15.3 ms at p99. The tail comes from the first 2 s; after frame 450 it was 2.06 ms and 3.57 ms. The headless client presents at its own 90 Hz tick.

RADV exposes one encode queue, so the eyes share it and encode one after the other: whichever eye reaches the queue second waits for the first. The left and right rows swap from window to window.

With pacing, in ten 30 s runs through the netsim relay with and without 1% loss ([results/phase1-pacing.md](results/phase1-pacing.md)), 0.04 to 0.52% of each eye's frames were superseded per run. `submit_frame` to client composition took 8.55 to 10.34 ms at p50, and the client showed all but 0.07 to 0.8% of presented frames at the display time they were rendered for. Those runs used the 99th percentile; [results/phase1-pacing-loss.md](results/phase1-pacing-loss.md) compares it with the 90th percentile and margin on the same relay profiles.

### Controller run

One 30 s run: `hello_xr` against the session, and `kestrel-client --headless --motion --press-buttons --frames 2700` on the same machine. `hello_xr` reported its grab action bound to both Touch squeezes, its pose action to both grips and its vibrate action to both haptics, and the snapshots show its hand cubes at the client's grip poses. `hello_xr` vibrates a hand while its squeeze reads above 0.9. Each of the 8 squeezes after `hello_xr` reached the focused state made it vibrate that hand: the session received the app's first vibration 0.71 to 0.95 ms after the squeeze, and the client logged it one 11.1 ms tick after sampling the squeeze. All 332 vibrations fell within a squeeze of the same hand. 7 vibrations ended before the run did; Monado stopped each one 100 to 111 ms after the app's last call, and the client logged each stop. Both eyes decoded all 2700 frames, and in the 5 s windows at 90 fps `submit_frame` to client decode end took 4.9 to 5.7 ms at p50, with 7.8 to 9.1 Mbit/s for both eyes.

### Layers run

On the same machine at 2160x2160 per eye, with `XRT_COMPOSITOR_LOG=debug` and `kestrel-client --headless --snapshot`. Ranges span the session's 5 s windows.

| Run | GPU time, mean | GPU time, largest | CPU time, mean | CPU time, largest |
|---|---|---|---|---|
| `layers`: projection and two quads, 30 s | 0.160 to 0.161 ms | 0.174 ms | 0.047 to 0.058 ms | 0.618 ms in the first window, then up to 0.127 ms |
| `layers --overlay`: two quads, no primary app, 20 s | 0.125 to 0.126 ms | 0.139 ms | 0.042 to 0.045 ms | 0.628 ms in the first window, then up to 0.100 ms |

Both `layers` runs streamed at 90 fps per eye with no missing frames. The eye that reached the encode queue first took 2.14 to 2.19 ms at p50 and the other 4.00 to 4.02 ms, against 2.07 to 2.14 ms and 3.92 to 3.94 ms for `hello_xr` in place. Of a 10 s `hello_xr` run, 3 frames were composited. `hello_xr` submits no layers while its session is not yet visible, which probably accounts for them. The run did not record which frames they were. In the snapshots, the edges of both quads were within 1.5 pixels of where the app's printed views and poses put them in each eye, with and without the projection layer. The half-transparent quad showed as (189, 189, 65) over the left eye's (30, 30, 90) background, and blending at half alpha in linear light predicts (189, 189, 64). `layers --overlay`, started 4 s after `hello_xr`, drew its quads over `hello_xr`'s scene.

## Not done

- A second encode queue where the hardware has one is used, but on RADV both eyes share one, which costs about 1.5 ms per frame.
- There is no compositing pass of KestrelVR's own. Composited frames are written by Monado's squasher and then warped and converted by the encoder, two passes where section 5 of [architecture.md](architecture.md) plans one.
- UNORM swapchains look darker in place than composited ([Composited](#composited)).
- Cylinder and equirect2 layers have not been tested.
- A headset that asks for H.264 gets H.265.
- An eye size near the encoder's limit at the starting rate can exceed the driver's highest H.265 level when the display rate rises, as 4206x4206 does at 144 Hz. How the Steam Frame's decoder takes such a stream has not been tested.
- After the display rate changes, `xrEnumerateDisplayRefreshRatesFB` keeps listing the starting rate.
- An IPD change during the session, such as from the Quest 3's IPD wheel, does not reach the HMD. The eyes stay where the session's first `Hello` put them until the next session.
- The controllers have no `XR_EXT_palm_pose` or grip surface pose.
- Any headset whose runtime reports Valve's vendor id gets the Steam Frame's grip correction for its hand joints.
- OpenVR apps need a patched xrizer for controller hand joints ([Hands](#hands)).
- After `Error::Timeout` the encoder's GPU work may still read the image, but `layer_commit` releases it anyway. The same holds for a VR View pass still running after 100 ms.
- For an `ALPHA_BLEND` frame the VR View shows the frame's colour without the room, black where no layer covers the eye.
- The VR View pass's GPU time and its effect on the encoders have not been measured, and the view has not been run with a headset connected.
- The sink and the source are not made the defaults while a headset streams ([audio.md](audio.md#pipewire)).
- A session serves one headset at a time.
- While no headset is connected, apps keep rendering at the last display rate and their frames are dropped. Their sessions stay focused, since Monado's IPC server sets the session states.
- A headset whose display differs from Monado's streams at Monado's eye size until no app runs and the session starts again. A headset that connects for the first time after an install gets 1832x1920 until then.
- The eye size from `display.json` is lowered to what the encoder takes at that display's rate. A later headset at a higher rate gets the same size, which the encoder may not take; its eyes then send nothing.
