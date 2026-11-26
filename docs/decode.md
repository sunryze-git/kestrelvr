# Decoding

`kestrel-decode` defines the client `Decoder` trait ([architecture.md](architecture.md) section 7), the desktop backend and the Steam Frame backend. The `mediacodec` backend is not written yet.

## Trait and frame storage

`Decoder::decode` takes an `AccessUnit` (Annex B bytes, frame id, capture timestamp) and appends `DecodedFrame`s to a caller-owned `Vec`. Hardware decoders return frames on later calls, so each output carries the id and timestamp of the input it came from, plus when the decoder received the input and when the frame was ready (`decode_start`, `decode_end`), which the client reports as decode start and end times.

A decoder opens for a `Codec`: `H264`, `H265`, or `H265Main10`, whose pictures come out as P010.

`FrameStorage` says where the pixels are:

| Variant | Backend | Contents |
|---|---|---|
| `Cpu` | `ffmpeg` | NV12 planes with their strides |
| `CpuP010` | `ffmpeg` | P010 planes with their strides, from a 10-bit stream |
| `Dmabuf` | `v4l2` | fd, DRM fourcc, modifier, plane layout |
| `HardwareBuffer` | `mediacodec` | `AHardwareBuffer*` and a release guard |

`kestrel-client` passes a decoder a frame that is not a keyframe only if the frame it references is the last one it passed ([client.md](client.md)). After a loss, the server may answer with a frame that references an older one ([protocol.md](protocol.md) section 4.11). The frames in between never reach the decoder, so it sees an unbroken stream whose reference picture set names a picture further back in picture order count, and it needs no more picture buffers than the SPS declares. Both backends number their input themselves, so a gap in frame ids is not a missing picture. libavcodec decodes such a stream without error ([encode.md](encode.md)). Whether Iris on the Frame does is not tested.

`DecodeError::NeedKeyframe` means the client should ask the server for an IDR, once. After it, a decoder discards input without error until an access unit with an IDR arrives (`contains_keyframe` checks this on the NAL headers). `Decoder::recycle` takes a finished frame back so the backend can reuse its buffers. `DecodeError::Backend` is for failures a new IDR does not fix.

A decoder does not write into a `Dmabuf` again until the frame holding it is recycled or dropped. `kestrel-decode` exports `DRM_FORMAT_NV12`, `DRM_FORMAT_P010` and `DRM_FORMAT_MOD_LINEAR` for the fourcc and modifier fields.

## ffmpeg backend

Enabled with the `ffmpeg` cargo feature, off by default so the workspace builds without FFmpeg. The dev shell provides the libraries and the `ffmpeg` CLI.

- Binding: `ffmpeg-next` 9.1 with `ffmpeg-sys-next` 9.1 (WTFPL, which `deny.toml` now allows; it permits any use and is GPL compatible). nixpkgs ships FFmpeg 9.0.2 and `ffmpeg-next` 9.x tracks FFmpeg 9 (released November 2026). `rsmpeg` (MIT) last released in August 2025 against FFmpeg 8. FFmpeg is LGPL or GPL depending on build options, both compatible with GPL-3.0-or-later.
- Low latency: `AV_CODEC_FLAG_LOW_DELAY`, slice threading (frame threading would hold back `threads - 1` frames) with up to 8 threads.
- Each access unit must produce a picture. If it does not, or the decoder flags errors in the picture, or the bitstream is invalid, the backend flushes and returns `NeedKeyframe`.
- Output is 4:2:0. 8-bit planar YUV is interleaved into NV12 on the CPU, and 10-bit planar YUV (`yuv420p10le`, from H.265 Main 10) into P010 with each sample moved to the top 10 bits, into recycled buffers. The conversion counts toward `decode_end`.
- `FfmpegDecoder::decodes_main_10` says whether libavcodec's H.265 decoder lists the Main 10 profile. The client reports 10-bit H.265 from it ([client.md](client.md)).
- VAAPI is not implemented. `ffmpeg-next` has no safe API for hardware device contexts, so it needs a `get_format` callback through `ffmpeg-sys-next`.

## v4l2 backend

Enabled with the `v4l2` cargo feature, on Linux only. `V4l2Decoder` drives a stateful V4L2 memory-to-memory decoder, the interface of the Frame's Iris hardware decoder, as the kernel's `Documentation/userspace-api/media/v4l/dev-decoder.rst` describes it. The behaviour follows WiVRn's `client/decoder/v4l2/v4l2_decoder.cpp`.

- Binding: raw ioctls through `nix`, with the `videodev2.h` structures written out in `v4l2/ioctl.rs` and their sizes checked at compile time against the 7.3 kernel headers (identical on x86_64 and aarch64). `v4l2r` 0.0.8 would need a `videodev2.h` path for bindgen on NixOS and in the Frame cross-build and a `cargo-deny` license clarification, for about 15 ioctls. `kestrel-probe` already uses raw ioctls.
- Device: the first `/dev/video*` node that is a multi-planar M2M device with streaming I/O and lists the codec (`H264` or `HEVC`) among its OUTPUT formats, or the node in `V4l2Options::device`. The node is opened again after the check, so the decoder gets a fresh context.
- Setup: subscribe to `V4L2_EVENT_SOURCE_CHANGE`, set the OUTPUT format with a size hint (default 2160x2160) and buffers of at least 4 MiB, ask for display delay 0 (`V4L2_CID_MPEG_VIDEO_DEC_DISPLAY_DELAY_ENABLE` and `_DELAY`; the upstream Iris driver has neither control, so an error setting them is logged and ignored), allocate and mmap 4 OUTPUT buffers and start the OUTPUT queue.
- Input before the first keyframe is dropped without error, as in the ffmpeg backend. Each access unit is copied into a free OUTPUT buffer, with a sequence number in its timestamp that the driver copies to the CAPTURE buffer decoded from it.
- CAPTURE is set up when the source change event arrives, for H.264 as for H.265. WiVRn sets up CAPTURE before the first event for H.264 and replaces it at the event; the kernel interface does not need that. For `Codec::H265Main10`, the stream `kestrel-client` opens for H.265 10-bit, CAPTURE must be P010: a driver that proposes another format is asked for P010, and one that keeps NV12 or another format fails setup with a `Backend` error, which makes the client fall back to 8-bit ([client.md](client.md#10-bit-pictures)). For other codecs the format the driver proposes is kept if it is NV12 or P010, otherwise NV12 is requested, and P010 if the driver does not switch to NV12, as it may refuse for a 10-bit stream. The visible size comes from `VIDIOC_G_SELECTION`. The decoder allocates `V4L2_CID_MIN_BUFFERS_FOR_CAPTURE` (4 if not reported) plus 8 buffers, exports each once with `VIDIOC_EXPBUF`, and checks that it holds the plane layout and that no two exports share an inode (`kestrel-client` tells buffers apart by inode, so a kernel that gives all dmabufs one inode fails setup with a `Backend` error).
- Frames are `FrameStorage::Dmabuf` with a duplicate of the buffer's fd, `DRM_FORMAT_NV12` (or `DRM_FORMAT_P010`), `DRM_FORMAT_MOD_LINEAR`, and two planes in one buffer: luma at offset 0 and chroma at stride times the coded height, both with the driver's `bytesperline`. Width and height are the visible size. Each frame carries a guard that sends its buffer index back to the decoder when the frame is dropped, so a buffer is requeued only once no frame holds it: at once by `recycle`, or at the decoder's next call for a frame dropped elsewhere. The 8 extra buffers cover what `kestrel-client` holds per eye: up to 4 frames waiting for their display time, the one on screen and one on its way back, plus one delivered before the frame it superseded is recycled, and one of margin. While the renderer holds more, pictures wait for a free buffer. A call that is waiting for one does not wake when the renderer drops a frame: it takes the buffer back when the device next wakes it or after the 40 ms wait.
- `decode` waits up to 40 ms for the picture of its access unit. When pictures come out only after more input is queued, the decoder stops waiting for them: each call then waits until the access units before the held ones are out. The next picture that comes out with no newer input queued resets this.
- `NeedKeyframe` is returned when the driver flags a CAPTURE buffer with `V4L2_BUF_FLAG_ERROR`, returns an empty picture, returns a later picture before an earlier one (the earlier one was dropped), or for an empty access unit. Frames returned by the same call are taken back, and pictures of input already queued are requeued unseen.
- `flush` sends `V4L2_DEC_CMD_STOP`, returns every picture until the buffer marked `V4L2_BUF_FLAG_LAST`, then sends `V4L2_DEC_CMD_START` and waits for a keyframe. It fails after 500 ms without the last buffer. A resolution change pending when the last buffer arrives is applied first and does not cancel the drain. Before CAPTURE is set up it restarts the OUTPUT queue instead.
- A source change in mid-stream is handled when the buffer marked last arrives: CAPTURE is stopped, its buffers freed and allocated again for the new format. Frames the renderer still holds keep their dmabufs, since the kernel orphans buffers that are still mapped or exported.
- An access unit larger than the OUTPUT buffer, a missing or unusable CAPTURE format, and ioctl failures are `Backend` errors.
- `V4l2Decoder::decodes_main_10` opens the device `open` would pick for H.265, sets its OUTPUT format to HEVC and says whether `VIDIOC_QUERYMENU` lists `V4L2_MPEG_VIDEO_HEVC_PROFILE_MAIN_10` in `V4L2_CID_MPEG_VIDEO_HEVC_PROFILE` and the CAPTURE queue offers P010. Both are needed: the profile menu says which streams the hardware decodes, and P010 is the only 10-bit output the renderer samples.

## Tests

Tests that need the `ffmpeg` CLI with `libx264` and `libx265` are `#[ignore]`d. Run them with:

```
cargo nextest run -p kestrel-decode --features ffmpeg --run-ignored all
```

They encode streams with `testsrc`, no B-frames and an IDR every 30 frames, split them at access unit delimiters, and check one frame out per access unit, dimensions, ids, timestamps, and recovery after missing, empty, picture-less or corrupt data, plus rejection of 4:4:4 input and buffer reuse. `h265_main_10_comes_out_as_p010` decodes a libx265 Main 10 stream and compares the P010 planes, shifted back down, with ffmpeg's own `yuv420p10le` decode of the same picture, sample for sample. CI runs them.

`per_frame_decode_time_at_headset_resolution` prints decode time at 1832x1920 (software, Ryzen 7 7800X3D, up to 8 decoder threads, `ultrafast` streams, so a lower bound for real game content). Run it with `--no-capture`.

The `v4l2` backend's state machine runs against a simulated device in `v4l2/fake.rs`, with plain `cargo test --features v4l2`. The fake follows the kernel interface: input waits for a keyframe to raise the source change, pictures need queued CAPTURE buffers, a drain ends with a buffer marked last, and it panics on buffers queued twice or allocated while streaming. Marker bytes in the input make it flag a picture as corrupt or produce none, and it can hold pictures back or change resolution at the next keyframe. The tests cover setup, dropping input before the first keyframe, the dmabuf layout, one frame per call, buffers coming back when their frames are dropped and staying held while 96 newer frames come out, `NeedKeyframe` for corrupt, missing and empty pictures, no `NeedKeyframe` for a gap in frame ids before a recovery frame, held pictures, flush with and without CAPTURE, resolution change, CAPTURE format choice including P010 and a driver that refuses NV12, the Main 10 check with and without the profile and P010, and undersized buffers. Request codes and the sequence round trip through the timestamp are checked against the kernel headers.

`kestrel-probe --decode` on a Frame ([results/frame-probe.md](results/frame-probe.md)) confirmed the backend against the Iris driver: 60 of 60 pictures, identical to libavcodec, NV12 linear with chroma at stride times the coded height (2176 for 2160), 1.8 ms median decode, flagged corrupt input, and flush and resume.

The Frame client decodes with this backend ([results/frame-client.md](results/frame-client.md)). Streaming 1728x1728 from `kestrel-session`, Iris reported a coded size of 1792x1728 with stride 1792, the driver's minimum plus 8 gave 12 CAPTURE buffers, both eyes decoded every frame at 1.2 ms median, and Iris rejected the display delay controls with `EINVAL`. Its dmabufs import into Vulkan on Turnip and sample the same as a CPU copy ([client.md](client.md#openxr)). Iris decodes H.265 Main 10 into P010 ([results/ten-bit.md](results/ten-bit.md#steam-frame)). Not yet tested: H.264 and AV1 input, and whether Iris lets CAPTURE buffers be freed while frames still hold their dmabufs.
