# Decoding

`kestrel-decode` defines the client `Decoder` trait ([architecture.md](architecture.md) section 7), the desktop backend, the Steam Frame backend and the Android backend.

## Trait and frame storage

`Decoder::decode` takes an `AccessUnit` (Annex B bytes, frame id, capture timestamp) and appends `DecodedFrame`s to a caller-owned `Vec`. Hardware decoders return frames on later calls, so each output carries the id and timestamp of the input it came from, plus when the decoder received the input and when the frame was ready (`decode_start`, `decode_end`), which the client reports as decode start and end times.

`FrameStorage` says where the pixels are:

| Variant | Backend | Contents |
|---|---|---|
| `Cpu` | `ffmpeg` | NV12 planes with their strides |
| `Dmabuf` | `v4l2` | fd, DRM fourcc, modifier, plane layout |
| `HardwareBuffer` | `mediacodec` | `AHardwareBuffer*` and a release guard |

`kestrel-client` passes a decoder a frame that is not a keyframe only if the frame it references is the last one it passed ([client.md](client.md)). After a loss, the server may answer with a frame that references an older one ([protocol.md](protocol.md) section 4.11). The frames in between never reach the decoder, so it sees an unbroken stream whose reference picture set names a picture further back in picture order count, and it needs no more picture buffers than the SPS declares. Every backend numbers its input itself, so a gap in frame ids is not a missing picture. libavcodec decodes such a stream without error ([encode.md](encode.md)). Whether Iris on the Frame or MediaCodec on the Quest does is not tested.

`DecodeError::NeedKeyframe` means the client should ask the server for an IDR, once. After it, a decoder discards input without error until an access unit with an IDR arrives (`contains_keyframe` checks this on the NAL headers). `Decoder::recycle` takes a finished frame back so the backend can reuse its buffers. `DecodeError::Backend` is for failures a new IDR does not fix.

A decoder does not write into a `Dmabuf` or `HardwareBuffer` again until the frame holding it is recycled or dropped. `kestrel-decode` exports `DRM_FORMAT_NV12`, `DRM_FORMAT_P010` and `DRM_FORMAT_MOD_LINEAR` for the fourcc and modifier fields.

## ffmpeg backend

Enabled with the `ffmpeg` cargo feature, off by default so the workspace builds without FFmpeg. The dev shell provides the libraries and the `ffmpeg` CLI.

- Binding: `ffmpeg-next` 9.1 with `ffmpeg-sys-next` 9.1 (WTFPL, which `deny.toml` now allows; it permits any use and is GPL compatible). nixpkgs ships FFmpeg 9.0.2 and `ffmpeg-next` 9.x tracks FFmpeg 9 (released November 2026). `rsmpeg` (MIT) last released in August 2025 against FFmpeg 8. FFmpeg is LGPL or GPL depending on build options, both compatible with GPL-3.0-or-later.
- Low latency: `AV_CODEC_FLAG_LOW_DELAY`, slice threading (frame threading would hold back `threads - 1` frames) with up to 8 threads.
- Each access unit must produce a picture. If it does not, or the decoder flags errors in the picture, or the bitstream is invalid, the backend flushes and returns `NeedKeyframe`.
- Output is 8-bit 4:2:0 only. Planar YUV is interleaved into NV12 on the CPU, into recycled buffers, and the conversion counts toward `decode_end`.
- VAAPI is not implemented. `ffmpeg-next` has no safe API for hardware device contexts, so it needs a `get_format` callback through `ffmpeg-sys-next`.

## v4l2 backend

Enabled with the `v4l2` cargo feature, on Linux only. `V4l2Decoder` drives a stateful V4L2 memory-to-memory decoder, the interface of the Frame's Iris hardware decoder, as the kernel's `Documentation/userspace-api/media/v4l/dev-decoder.rst` describes it. The behaviour follows WiVRn's `client/decoder/v4l2/v4l2_decoder.cpp`.

- Binding: raw ioctls through `nix`, with the `videodev2.h` structures written out in `v4l2/ioctl.rs` and their sizes checked at compile time against the 7.3 kernel headers (identical on x86_64 and aarch64). `v4l2r` 0.0.8 would need a `videodev2.h` path for bindgen on NixOS and in the Frame cross-build and a `cargo-deny` license clarification, for about 15 ioctls. `kestrel-probe` already uses raw ioctls.
- Device: the first `/dev/video*` node that is a multi-planar M2M device with streaming I/O and lists the codec (`H264` or `HEVC`) among its OUTPUT formats, or the node in `V4l2Options::device`. The node is opened again after the check, so the decoder gets a fresh context.
- Setup: subscribe to `V4L2_EVENT_SOURCE_CHANGE`, set the OUTPUT format with a size hint (default 2160x2160) and buffers of at least 4 MiB, ask for display delay 0 (`V4L2_CID_MPEG_VIDEO_DEC_DISPLAY_DELAY_ENABLE` and `_DELAY`; the upstream Iris driver has neither control, so an error setting them is logged and ignored), allocate and mmap 4 OUTPUT buffers and start the OUTPUT queue.
- Input before the first keyframe is dropped without error, as in the ffmpeg backend. Each access unit is copied into a free OUTPUT buffer, with a sequence number in its timestamp that the driver copies to the CAPTURE buffer decoded from it.
- CAPTURE is set up when the source change event arrives, for H.264 as for H.265. WiVRn sets up CAPTURE before the first event for H.264 and replaces it at the event; the kernel interface does not need that. The format the driver proposes is kept if it is NV12 or P010, otherwise NV12 is requested. The visible size comes from `VIDIOC_G_SELECTION`. The decoder allocates `V4L2_CID_MIN_BUFFERS_FOR_CAPTURE` (4 if not reported) plus 8 buffers, exports each once with `VIDIOC_EXPBUF`, and checks that it holds the plane layout and that no two exports share an inode (`kestrel-client` tells buffers apart by inode, so a kernel that gives all dmabufs one inode fails setup with a `Backend` error).
- Frames are `FrameStorage::Dmabuf` with a duplicate of the buffer's fd, `DRM_FORMAT_NV12` (or `DRM_FORMAT_P010`), `DRM_FORMAT_MOD_LINEAR`, and two planes in one buffer: luma at offset 0 and chroma at stride times the coded height, both with the driver's `bytesperline`. Width and height are the visible size. Each frame carries a guard that sends its buffer index back to the decoder when the frame is dropped, so a buffer is requeued only once no frame holds it: at once by `recycle`, or at the decoder's next call for a frame dropped elsewhere. The 8 extra buffers cover what `kestrel-client` holds per eye: up to 4 frames waiting for their display time, the one on screen and one on its way back, plus one delivered before the frame it superseded is recycled, and one of margin. While the renderer holds more, pictures wait for a free buffer. A call that is waiting for one does not wake when the renderer drops a frame: it takes the buffer back when the device next wakes it or after the 40 ms wait.
- `decode` waits up to 40 ms for the picture of its access unit. When pictures come out only after more input is queued, the decoder stops waiting for them: each call then waits until the access units before the held ones are out. The next picture that comes out with no newer input queued resets this.
- `NeedKeyframe` is returned when the driver flags a CAPTURE buffer with `V4L2_BUF_FLAG_ERROR`, returns an empty picture, returns a later picture before an earlier one (the earlier one was dropped), or for an empty access unit. Frames returned by the same call are taken back, and pictures of input already queued are requeued unseen.
- `flush` sends `V4L2_DEC_CMD_STOP`, returns every picture until the buffer marked `V4L2_BUF_FLAG_LAST`, then sends `V4L2_DEC_CMD_START` and waits for a keyframe. It fails after 500 ms without the last buffer. A resolution change pending when the last buffer arrives is applied first and does not cancel the drain. Before CAPTURE is set up it restarts the OUTPUT queue instead.
- A source change in mid-stream is handled when the buffer marked last arrives: CAPTURE is stopped, its buffers freed and allocated again for the new format. Frames the renderer still holds keep their dmabufs, since the kernel orphans buffers that are still mapped or exported.
- An access unit larger than the OUTPUT buffer, a missing or unusable CAPTURE format, and ioctl failures are `Backend` errors.

## mediacodec backend

Enabled with the `mediacodec` cargo feature, on Android only. `MediaCodecDecoder` drives an `AMediaCodec` decoder in synchronous mode that renders into an `AImageReader`, the path the Quest 3 probe measured ([results/quest3-probe.md](results/quest3-probe.md)).

- Binding: `ndk` 0.9 with the `media` and `nativewindow` features and API level 28, the version `android-activity` already brings in. ALVR decodes through the same crate.
- Component: `c2.qti.avc.decoder.low_latency` or `c2.qti.hevc.decoder.low_latency` when the device has it, otherwise the platform's choice for `video/avc` or `video/hevc`. The decoder logs the component it got.
- Format: the MIME type, the size in `MediaCodecOptions` (default 1680x1760, the Quest 3 runtime's recommended eye size), `max-input-size` of at least 4 MiB, and `vendor.qti-ext-dec-low-latency.enable` = 1. It sets no `operating-rate` or `priority`, which made decoding about 1.4 ms slower on the Quest 3.
- Reader: format `PRIVATE`, usage `GPU_SAMPLED_IMAGE | CPU_READ_NEVER | CPU_WRITE_NEVER`, up to 8 images acquired at once, the same budget for frames the renderer holds as the `v4l2` backend's 8 extra buffers. While the renderer holds 8, pictures wait in the reader.
- Input before the first keyframe is dropped without error. Each access unit is copied into a free input buffer with its own presentation time, a counter starting at 1 microsecond.
- Each output buffer whose presentation time matches a queued access unit is released with `render` set, so its picture reaches the reader with that time in nanoseconds. The decoder matches acquired images to access units by it. Other output buffers are released without rendering, and images that match nothing go back to the reader at once.
- Frames are `FrameStorage::HardwareBuffer` with the image's `AHardwareBuffer`. Width and height come from the image's crop rectangle. A crop rectangle that does not start at the buffer's top left fails with a `DeviceError`, since the renderer draws from the top left. The frame's guard holds the `AImage` and a reference to the reader. Dropping the frame deletes the image, which returns its buffer to the reader, and the reader is deleted only after the decoder and every frame are gone.
- `decode` waits up to 40 ms for the picture of its access unit, checking the reader at least every 0.5 ms because a picture reaching it does not wake a blocked `AMediaCodec_dequeueOutputBuffer`. A decoder that holds pictures back is handled as in the `v4l2` backend.
- `NeedKeyframe` is returned when the decoder outputs an empty buffer for an access unit, outputs a later access unit before an earlier one (the earlier one was dropped), when an earlier rendered picture never reaches the reader, or for an empty access unit. Frames returned by the same call are dropped, and pictures of input already queued go back to the reader unseen.
- `flush` queues an empty input buffer marked end of stream, returns every picture before it, then calls `AMediaCodec_flush` and waits for a keyframe. It fails after 500 ms without the end of stream. With nothing queued it only calls `AMediaCodec_flush`.
- An access unit larger than the input buffer is a `Backend` error. The `ndk` crate does not expose a dequeued input buffer's index, so the buffer goes back to the decoder empty instead of being kept for the next access unit. Failing `MediaCodec` and `AImageReader` calls are `Backend` errors.
- Not tested on a headset: the backend as a whole, the server's reference-recovery frames, a size change in mid-stream, and whether a crop rectangle with a nonzero origin occurs.

## Tests

Tests that need the `ffmpeg` CLI with `libx264` and `libx265` are `#[ignore]`d. Run them with:

```
cargo nextest run -p kestrel-decode --features ffmpeg --run-ignored all
```

They encode streams with `testsrc`, no B-frames and an IDR every 30 frames, split them at access unit delimiters, and check one frame out per access unit, dimensions, ids, timestamps, and recovery after missing, empty, picture-less or corrupt data, plus rejection of 4:4:4 input and buffer reuse. CI runs them.

`per_frame_decode_time_at_headset_resolution` prints decode time at 1832x1920 (software, Ryzen 7 7800X3D, up to 8 decoder threads, `ultrafast` streams, so a lower bound for real game content). Run it with `--no-capture`.

The `v4l2` backend's state machine runs against a simulated device in `v4l2/fake.rs`, with plain `cargo test --features v4l2`. The fake follows the kernel interface: input waits for a keyframe to raise the source change, pictures need queued CAPTURE buffers, a drain ends with a buffer marked last, and it panics on buffers queued twice or allocated while streaming. Marker bytes in the input make it flag a picture as corrupt or produce none, and it can hold pictures back or change resolution at the next keyframe. The tests cover setup, dropping input before the first keyframe, the dmabuf layout, one frame per call, buffers coming back when their frames are dropped and staying held while 96 newer frames come out, `NeedKeyframe` for corrupt, missing and empty pictures, no `NeedKeyframe` for a gap in frame ids before a recovery frame, held pictures, flush with and without CAPTURE, resolution change, CAPTURE format choice including P010, and undersized buffers. Request codes and the sequence round trip through the timestamp are checked against the kernel headers.

`kestrel-probe --decode` on a Frame ([results/frame-probe.md](results/frame-probe.md)) confirmed the backend against the Iris driver: 60 of 60 pictures, identical to libavcodec, NV12 linear with chroma at stride times the coded height (2176 for 2160), 1.8 ms median decode, flagged corrupt input, and flush and resume.

The Frame client decodes with this backend ([results/frame-client.md](results/frame-client.md)). Streaming 1728x1728 from `kestrel-session`, Iris reported a coded size of 1792x1728 with stride 1792, the driver's minimum plus 8 gave 12 CAPTURE buffers, both eyes decoded every frame at 1.2 ms median, and Iris rejected the display delay controls with `EINVAL`. Its dmabufs import into Vulkan on Turnip and sample the same as a CPU copy ([client.md](client.md#openxr)). Not yet tested: H.264, 10-bit and AV1 input, and whether Iris lets CAPTURE buffers be freed while frames still hold their dmabufs.

The `mediacodec` backend's state machine runs against a simulated codec and image reader in `mediacodec/fake.rs`. The state machine and its tests build on every platform, so plain `cargo test` runs them without the feature. The fake takes input only into free input buffers, drops input until a keyframe after start and after a flush, sends rendered pictures to the reader with their presentation time in nanoseconds, and hands out a limited number of images at once. Marker bytes in the input make it output no buffer, an empty buffer, or a picture that never reaches the reader, and it can hold pictures back. The tests cover dropping input before the first keyframe, the hardware buffer frame, one frame per call, the decoder's own presentation times across a gap in frame ids, images going back when their frames are dropped, pictures waiting while the renderer holds every image, `NeedKeyframe` for missing, empty and lost pictures and empty access units, images of discarded input going back to the reader, held pictures, flush with and without pending input, oversized access units and a decoder that keeps its input buffers.
