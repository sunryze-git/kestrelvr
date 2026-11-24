# Steam Frame client runs

`kestrel-client` built with `cargo xtask frame-build` (the `v4l2` decoder, no FFmpeg) on a Steam Frame running SteamOS 0.5.10, kernel 7.2.0, with SteamVR 2.19.4 (`steamvr.service`) active. The headset was not worn. The server was `kestrel-session` with `hello_xr` on a PC with an RX 9070 XT (RADV, Mesa 26.3.1), reached over the LAN.

## Streaming run

The client ran over SSH as a transient user unit, inside the Steam Linux Runtime 4 arm64 that Steam installed, after pairing in an earlier run:

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client 10.26.0.56:9790 --openxr --frames 900 --snapshot snap --stats-json stats.jsonl
```

The session listened on port 9790 with UDP on 9791. `hello_xr` reached `FOCUSED` on the PC.

| Check | Result |
|---|---|
| OpenXR session states | `IDLE`, `READY`, `SYNCHRONIZED`, and no further |
| `xrWaitFrame` calls | 512, all ended without layers, as the runtime set `shouldRender` to false |
| Snapshot | none saved; the client logged that no frame was drawn since the request |
| Stream | 1728x1728 per eye, the runtime's recommended size; the session paced to the client's 72 Hz (71.8 and 72.0 fps in its 5 s windows) |
| V4L2 decoder | `/dev/video22`, `iris_driver`, one per eye; coded 1792x1728, stride 1792, 10 CAPTURE buffers each |
| Display delay controls | rejected by Iris with `EINVAL`, logged and ignored |
| Frames | 911 records per eye, all decoded, none missing; reassembly 921 complete per eye, none lost or recovered |
| Decode time, left / right | p50 1.22 / 1.21 ms, p95 1.71 / 1.82 ms, p99 1.95 / 1.96 ms, max 20.3 / 20.1 ms (the first picture) |
| Session, `submit_frame` to client decode end | p50 4.95 to 5.06 ms, p99 8.5 to 8.6 ms |

Of each eye's frames, 126 were taken by a frame that ended without layers and 785 were superseded: while the session was not visible, the client's frame loop took frames about 10 times a second. A run with `--pair --frames 600` before it and one with `--frames 300` after the last change to the client gave the same session states and decoded every frame of both eyes.

In the pairing run the runtime's refresh rates included one within 0.5 Hz of the 90 Hz stream, and requesting it failed with "the display refresh rate is not supported by the platform". In the run above it listed 72 Hz only.

Five further runs of 900 frames with 12 CAPTURE buffers per eye (the driver's minimum plus 8) gave the same session states. One decoded all 906 frames per eye with none missing. The other four each lost 2 frames of one eye in reassembly, which makes the client exit nonzero. Four runs of the client with 10 buffers on the same Frame and session did the same: two ended with none missing, one with 6 frames of the left eye missing and one with 2 of the right. The loss is on the LAN path, not in the decoder.

Not shown by these runs: anything on the display, and the zero-copy draw inside an OpenXR frame, since the client draws only when the runtime asks for a frame.

## Renderer tests

The ignored renderer tests of `kestrel-client`, built with `cargo xtask frame-tests` and run inside the Steam Linux Runtime 4 on the same Frame (Turnip, Adreno 750, Mesa 27.0.0-devel):

| Test | Result |
|---|---|
| `draws_nv12_pictures_as_bt709_colour` | passed |
| `samples_nv12_dmabufs_in_place` | passed |
| `samples_v4l2_pictures_like_uploaded_copies` | passed: 60 of 60 pictures of the 2160x2160 clip from Iris matched their CPU copies within 1; 9 dmabufs imported, one per buffer in rotation while 8 frames were held |

With the chroma plane's offset changed to stride times the visible height, which is 16 rows short of where Iris puts it, `samples_v4l2_pictures_like_uploaded_copies` failed at the first picture with a difference of 255.

SteamOS 0.5.10 and the runtime ship no Khronos validation layer: the explicit layers inside the runtime are `VK_LAYER_VALVE_fdm_injection`, `VK_LAYER_VALVE_rpo`, `VK_LAYER_LUNARG_api_dump`, `VK_LAYER_LUNARG_gfxreconstruct`, `VK_LAYER_LUNARG_monitor` and `VK_LAYER_LUNARG_screenshot`. On RADV, the first two tests report nothing under the validation layer with synchronization validation.
