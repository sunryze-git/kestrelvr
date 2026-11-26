# AV1 decode on the Steam Frame, 2026-11-26

Whether the Frame's Iris decoder takes AV1, and how `kestrel-decode` decodes it.

| | |
|---|---|
| PC | RX 9070 XT, RADV, ffmpeg 9.0.2 |
| Headset | Steam Frame, SteamOS 0.5.10 (build 20261118.6185655, kernel 7.2.0), Iris on `/dev/video22` |

## Driver

- The OUTPUT queue lists `AV01`. `V4L2_CID_MPEG_VIDEO_AV1_PROFILE` lists only Main, which covers 8-bit and 10-bit 4:2:0. `V4L2_CID_MPEG_VIDEO_AV1_LEVEL` goes up to 6.1.
- With AV1 input set, the CAPTURE queue offers NV12, Q08C, P010 and Q10C. For a 10-bit stream Iris proposes Q10C at 2304x2160 and switches to P010 when asked: coded 2176x2176, stride 4352.
- The ffmpeg and GStreamer builds on SteamOS have no V4L2 AV1 decoder. The first tests therefore used a small C program, not in the repository, that drives the stateful decoder interface the way `kestrel-decode` does: one temporal unit in, then a wait for its picture.

## Clips

60 frames of the `testsrc` lavfi source at 2160x2160 and 90 Hz, with a keyframe every 30 frames, in 8-bit and 10-bit. They were encoded with libaom (`-usage realtime -lag-in-frames 0`) and with ffmpeg's `av1_vulkan` on RADV, once with its default settings and once with `-bf 0`. Each picture was compared with libdav1d's decode of the same clip on the Frame.

## Standalone tests

- Every clip decoded one picture per temporal unit, with nothing held back and nothing left to drain.
- Decode time, from queuing a temporal unit to dequeuing its picture, was 1.6 to 1.9 ms at 8-bit and 1.9 to 2.1 ms at 10-bit. The first picture took 12 to 21 ms.
- `av1_vulkan` with default settings encodes hidden frames and shows them later with `show_existing_frame`. For each hidden frame Iris returned an empty CAPTURE buffer flagged `V4L2_BUF_FLAG_ERROR`, 20 per clip. The shown pictures were right.
- From a fresh decoder, the pictures before the second keyframe differed from libdav1d's in about a quarter of runs. Usually part of the chroma was zero and the luma was right: in one 10-bit run, 504,159 chroma samples (22%) differed. In two runs, about 30 pictures came back empty and flagged instead. In 12 runs of a clip played three times in a row, every mismatch was in frames 0 to 29. The same program decoded the H.265 clip of `kestrel-probe` right in 12 of 12 runs, and the kernel log showed nothing.
- Decoding the first keyframe twice and dropping the first picture avoided it. After the dropped picture, all pictures matched in 20 of 20 runs at 8-bit and in 20 of 20 at 10-bit. The dropped picture sometimes came back empty and flagged.
- Iris returns a picture it failed as an empty buffer flagged as an error, with timestamp 0 instead of the timestamp of its input. After a temporal unit cut to half its length, it returned one such buffer for that unit and one for each later frame until the next keyframe, in 12 of 12 runs. It decoded that keyframe and the frames after it.
- After a flush (`V4L2_DEC_CMD_STOP`, then `V4L2_DEC_CMD_START`), a keyframe and at most one more frame, a second flush and a jump to a later keyframe, Iris flagged most frames after that keyframe as errors, in every run of that sequence. One flush, a jump to a later keyframe without a flush, and 30 frames between two flushes did not cause it. `kestrel-client` does not flush its decoders.

## kestrel-decode

The `v4l2` backend decodes AV1 into NV12, and AV1 10-bit into P010 ([decode.md](../decode.md#v4l2-backend)). It decodes the first keyframe twice when the CAPTURE queue is not set up yet. It charges a failed picture that matches no input to the oldest input still waiting, except the keyframe decoding restarts from. In one of the probe runs, Iris returned a failed picture beside good pictures for that keyframe after a cut frame.

`kestrel-probe --decode` decodes a 10-bit AV1 clip, made with `av1_vulkan -bf 0`, after its H.265 clip, and gives each check its own decoder. On the Frame, 30 of 30 runs passed every check for both clips. For AV1 10-bit:

| Check | Result |
|---|---|
| Pictures | 60 of 60, first after 18 to 33 ms, including the second decode of the first keyframe |
| Decode time | median 1.94 ms, p95 2.2 to 2.4 ms |
| Layout | P010 2160x2160, modifier 0x0, stride 4352, chroma at offset 9469952 (4352 x 2176) |
| Pictures match libavcodec (libdav1d) | 60 |
| Resume after flush | first picture frame 30, 30 pictures |
| Corrupt frame 1 | keyframe requested at frame 1, no pictures before the keyframe, recovered at frame 30 |

## Stream from kestrel-session

Later the same day, `kestrel-session` streamed AV1 10-bit from the RX 9070 XT to `kestrel-client --openxr` on the Frame, with `hello_xr` as the app ([encode.md](../encode.md#av1)). The client asked for `av1-10bit` in `stream-settings.json`, with the eye size, rate and foveation it had saved: 2704x2704 per eye at 120 Hz and a share of 0.8. The session rounded the foveated picture to 2160x2164, a width AV1 takes whole, and created both encoders at level 5.2. Iris decoded into P010, 2160x2164 visible in a 2176x2176 coded frame. The headset was not worn, so SteamVR drew about 10 frames a second.

Over the 12 telemetry windows of 5 s that ran at full rate, between the windows of starting and stopping:

| | p50 | p99 |
|---|---|---|
| GPU encode | 1.91 to 1.92 ms | 2.39 to 2.95 ms |
| Decode on the Frame | 2.02 to 2.04 ms | 3.49 to 3.62 ms |
| Commit to decoded | 7.05 to 7.39 ms | 10.31 to 21.83 ms |

Both eyes ran at 119.2 to 120.1 fps. Loss was 0.03% in one window and 0 in the others, the client counted no missing or lost frames, and no keyframe or recovery was requested. `hello_xr`'s scene took 4.8 Mbit/s of the 50 Mbit/s per eye.

## Not tested

- How AV1 pictures look in the headset: the stream above was not worn. They are P010 dmabufs like H.265 Main 10 pictures, which the renderer tests draw on the Frame.
- 8-bit AV1 through `kestrel-decode`, a resolution change in an AV1 stream, and packet loss in a live AV1 stream.
