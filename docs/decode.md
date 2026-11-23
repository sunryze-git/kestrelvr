# Decoding

`kestrel-decode` defines the client `Decoder` trait ([architecture.md](architecture.md) section 7) and the desktop backend. The `mediacodec` and `v4l2` backends are not written yet.

## Trait and frame storage

`Decoder::decode` takes an `AccessUnit` (Annex B bytes, frame id, capture timestamp) and appends `DecodedFrame`s to a caller-owned `Vec`. Hardware decoders return frames on later calls, so each output carries the id and timestamp of the input it came from, plus when the decoder received the input and when the frame was ready (`decode_start`, `decode_end`), which the client reports as decode start and end times.

`FrameStorage` says where the pixels are:

| Variant | Backend | Contents |
|---|---|---|
| `Cpu` | `ffmpeg` | NV12 planes with their strides |
| `Dmabuf` | `v4l2` | fd, DRM fourcc, modifier, plane layout |
| `HardwareBuffer` | `mediacodec` | `AHardwareBuffer*` and a release guard |

`DecodeError::NeedKeyframe` means the client should ask the server for an IDR, once. After it, a decoder discards input without error until an access unit with an IDR arrives (`contains_keyframe` checks this on the NAL headers). `Decoder::recycle` takes a finished frame back so the backend can reuse its buffers. `DecodeError::Backend` is for failures a new IDR does not fix.

## ffmpeg backend

Enabled with the `ffmpeg` cargo feature, off by default so the workspace builds without FFmpeg. The dev shell provides the libraries and the `ffmpeg` CLI.

- Binding: `ffmpeg-next` 9.1 with `ffmpeg-sys-next` 9.1 (WTFPL, which `deny.toml` now allows; it permits any use and is GPL compatible). nixpkgs ships FFmpeg 9.0.2 and `ffmpeg-next` 9.x tracks FFmpeg 9 (released November 2026). `rsmpeg` (MIT) last released in August 2025 against FFmpeg 8. FFmpeg is LGPL or GPL depending on build options, both compatible with GPL-3.0-or-later.
- Low latency: `AV_CODEC_FLAG_LOW_DELAY`, slice threading (frame threading would hold back `threads - 1` frames) with up to 8 threads.
- Each access unit must produce a picture. If it does not, or the decoder flags errors in the picture, or the bitstream is invalid, the backend flushes and returns `NeedKeyframe`.
- Output is 8-bit 4:2:0 only. Planar YUV is interleaved into NV12 on the CPU, into recycled buffers, and the conversion counts toward `decode_end`.
- VAAPI is not implemented. `ffmpeg-next` has no safe API for hardware device contexts, so it needs a `get_format` callback through `ffmpeg-sys-next`.

## Tests

Tests that need the `ffmpeg` CLI with `libx264` and `libx265` are `#[ignore]`d. Run them with:

```
cargo nextest run -p kestrel-decode --features ffmpeg --run-ignored all
```

They encode streams with `testsrc`, no B-frames and an IDR every 30 frames, split them at access unit delimiters, and check one frame out per access unit, dimensions, ids, timestamps, and recovery after missing, empty, picture-less or corrupt data, plus rejection of 4:4:4 input and buffer reuse. CI runs them.

`per_frame_decode_time_at_headset_resolution` prints decode time at 1832x1920 (software, Ryzen 7 7800X3D, up to 8 decoder threads, `ultrafast` streams, so a lower bound for real game content). Run it with `--no-capture`.
