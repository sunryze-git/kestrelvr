# VR View

The VR View shows on the PC what the headset shows: one eye of each frame, the left unless the `view-eye` setting picks the right, before the foveation warp. The session publishes it as a PipeWire video node. The dashboard's VR View page and `kestrel view snapshot` read the node, and other PipeWire clients can record it. The `kestrel-view` crate holds the node's publisher and the viewer the dashboard and the CLI use.

## Node

| Property | Value |
|---|---|
| `node.name` | `kestrelvr.view` |
| `node.description` | `KestrelVR view` |
| `media.class` | `Video/Source` |

The node is a stream on the session's PipeWire connection, so PipeWire removes it when the session process ends. It drives its own graph (`PW_STREAM_FLAG_DRIVER`): it sends a frame when the session has one, not on a clock. The session sends frames only while a consumer streams from the node.

## Format

- Pixels: BGRx, 4 bytes per pixel in the order B, G, R, X with X = 255, sRGB-encoded (SPA `SPA_VIDEO_FORMAT_BGRx`, GDK `GDK_MEMORY_B8G8R8X8`).
- Rows are `width * 4` bytes apart in one plane. The node asks for 2 to 8 buffers, 3 by default, in shared memory (`MemFd`) or process memory (`MemPtr`).
- Size: the node offers sizes from 16x16 to the size of the session's eye image and proposes 1920x1080, or less where the eye image is smaller. PipeWire checks a size against that range by comparing whole rectangles, so a consumer that proposes 1920x1080, as the viewer does, gets it from an eye 1792 pixels wide too, and the session scales the crop up.
- Frame rate: `framerate` is 0/1, a variable rate. `maxFramerate` is a range from 1/1 to 240/1 with 60/1 proposed, and the consumer chooses it.
- Listed formats: after that format, the node offers 1280x720, 1920x1080 and 2560x1440 as fixed sizes, each with a fixed `framerate` of 60/1 or 30/1. These are for consumers that list a source's formats and skip ranges, such as OBS's camera source. A consumer that chooses one gets frames at that rate at most.

The publisher keeps to the negotiated `maxFramerate` on average. Frames are due on a grid one interval apart, so a 90 Hz session at 60/1 sends two of every three frames. A frame may come up to a quarter of an interval early, because the session's frame times vary, and the grid never falls more than half an interval behind the last frame, so a session that stalls sends no burst when it resumes.

## Session

The session starts the publisher with its encoders, with the eye image's size as the largest size the node offers. While a consumer streams, it scales the chosen eye of a submitted frame to the negotiated size on the GPU ([encode.md](encode.md#view)) and publishes it, also while no headset is connected. The frame is the largest rectangle of the eye image with the negotiated aspect ratio, centred as closely as the image's edges allow on the point the eye looks straight ahead at, from the eye's field of view. A 1920x1080 frame of a 2160x2160 eye holds the eye's full width and 1215 of its rows, and one of a 1792x1920 eye its full width and 1008 rows, scaled up. If PipeWire is not running, the session logs a warning and runs without the node. [session.md](session.md#vr-view) describes when the session scales a frame and what it does when the GPU pass fails.

## Viewer

`Viewer` watches the PipeWire registry for `kestrelvr.view` and connects a capture stream to it when it appears, with `target.object = kestrelvr.view` and `node.dont-fallback = true`. `node.dont-fallback` keeps WirePlumber from linking the stream to another video source, such as a webcam, while the node is missing. WirePlumber fails such a stream instead, with "defined target not found", so the viewer connects only while the node exists, and connects a new stream when the node comes back.

The viewer copies each frame out of PipeWire's buffer, with rows `width * 4` bytes apart, and passes it to its callback on the viewer's thread. It also reports `Unlinked` when no publisher runs at start or the node goes away, and `Failed` when its stream fails, after which it stops. Its format accepts any size up to 8192x8192, so it gets the node's proposed size.

## CLI

`kestrel view snapshot PATH` starts a viewer, waits up to 5 seconds for a frame and writes it to `PATH` as an 8-bit RGB PNG tagged sRGB, at the size the viewer negotiated, 1920x1080 unless the eye image is smaller. `Unlinked` keeps it waiting. It fails when its stream fails, or when no frame comes in time, which happens while no VR app runs in the session. It does not call `kestrel-server`.

## Recording

### GStreamer

```sh
gst-launch-1.0 pipewiresrc target-object=kestrelvr.view stream-properties=props,node.dont-fallback=true ! videoconvert ! autovideosink
```

`stream-properties` keeps `pipewiresrc` from recording the default camera when the node is missing, which it did in a test without it.

Tested with GStreamer 1.28.8 and the `pipewiresrc` of PipeWire 1.6.11, against a test publisher that sent RGBx, with `num-buffers=1 ! videoconvert ! pngenc ! filesink location=view.png` in place of `autovideosink`: the stream negotiated 1920x1080, `framerate` 0/1 and `max-framerate` 60/1, and the PNG showed the published pattern. GStreamer with the node's BGRx frames and the `autovideosink` pipeline above are untested. GStreamer is not in the dev shell.

### OBS

In OBS, add a "Video Capture Device (PipeWire)" source, choose the device "KestrelVR view", then a Video Format of XRGB8888 (OBS's name for `BGRx`) at one of the listed sizes, and a frame rate. The Video Format list stays empty until the device is chosen again in the source's properties. The source reads only `BGRA`, `RGBA`, `BGRx`, `YUY2` and `NV12` frames, which is why the node sends `BGRx`, and only formats with a fixed size and frame rate, which is why the node lists some. Tested with OBS 32.2.2 and a session running an app. The dashboard's pop-out window can also be recorded with a window capture ([dashboard.md](dashboard.md)).

## Tests

The unit tests cover the frame pacing, the order the publisher tries its slots in and the stream params.

`crates/kestrel-view/tests/pipewire.rs` needs a running PipeWire with a session manager and no running KestrelVR session, since that would own `kestrelvr.view`. It is ignored by default:

```sh
nix develop --command cargo nextest run -p kestrel-view --run-ignored only --no-capture
```

It starts a viewer before any publisher and waits for `Unlinked`, starts a publisher with three slots, checks that the first frame arrives with the published pixels, and counts the frames of the next second. It then drops the publisher, waits for `Unlinked`, starts a new publisher and waits for a frame. With PipeWire 1.6.11 and WirePlumber 0.5.19, the viewer received 60 frames in that second at the default 60/1.

`crates/kestrel-cli/src/view.rs` tests the conversion from BGRx rows to a PNG. Its ignored test, `snapshot_saves_the_session_frame`, needs a publisher of `kestrelvr.view`, such as a session with a VR app running:

```sh
nix develop --command cargo nextest run -p kestrel-cli --run-ignored only
```

## Not done

- Frames reach PipeWire as a CPU copy into shared memory: 8.3 MB per frame at 1920x1080, about 500 MB/s at 60 frames per second. DMA-BUF buffers would avoid the copy.
- Buffers carry no `SPA_META_Header`, so consumers get no timestamps from the node.
- All consumers share one negotiated format. Two consumers that ask for different sizes are untested.
