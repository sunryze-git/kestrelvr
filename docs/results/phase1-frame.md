# Phase 1 Steam Frame results

2026-11-23. `hello_xr` streamed by `kestrel-session` on a PC to `kestrel-client --openxr` on a Steam Frame over Wi-Fi, for the phase 1 exit criterion of [architecture.md](../architecture.md) section 14.

## Setup

| | |
|---|---|
| Source | `main` at `0c58729` |
| PC | RX 9070 XT (RADV, Mesa 26.3.1), `kestrel-session` built with CMake and Ninja per [session.md](../session.md), listening on TCP 9790 and UDP 9791 |
| Frame | SteamOS 0.5.10 (build 20261118.6185655), kernel 7.2.0, SteamVR 2.19.4 running, client built with `cargo xtask frame-build` and run inside Steam Linux Runtime 4 arm64 |
| Network | Frame over Wi-Fi to the PC on the same LAN, 10.26.0.0/24 |
| Stream | H.265, 1728x1728 per eye, fixed 50 Mbit/s per eye, V4L2 decode on Iris with 12 CAPTURE buffers per eye |
| App | `hello_xr -g Vulkan2 -ff Hmd -vc Stereo` |

Pairing used fresh key stores on both sides. The session ran with `--pair`, the client with `--pair --openxr` printed `Pairing code: 669 644`, and the code was typed at the session. Both ended up with the other's key and the stream started.

Each run started the session, then the client as a transient user unit, then `hello_xr`:

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client 10.26.0.56:9790 --openxr --frames 8700 --stats-json stats.jsonl
```

The 30-minute run used `--frames 130000`. The session's own 5 s telemetry gives the commit-based stages ([session.md](../session.md#telemetry)); `--stats-json` gives the client's per-frame stages. All times are milliseconds.

## OpenXR session states

The headset position is not known to this test, only what the runtime did.

| Run | States reached | Frames asked for |
|---|---|---|
| 2 minutes, first try | `IDLE`, `READY`, `SYNCHRONIZED`, no further | 1537 waited, none rendered (`shouldRender` false) |
| 30 minutes | `SYNCHRONIZED` for 202 s, then `VISIBLE`, `FOCUSED`, and `VISIBLE` again from 686 s on | 118 139 waited, 115 851 ended with a projection layer, 2288 without (the first 202 s) |
| 2 minutes, second try | `SYNCHRONIZED`, `VISIBLE` at once | 9038 waited, 8708 with a projection layer |

While the session was `SYNCHRONIZED` the client's frame loop ran about 10 times a second and every other decoded frame counted as superseded, as in [frame-client.md](frame-client.md). The tables below use the runs where the runtime rendered. The first 2-minute run is listed for what it shows on the decoder and transport only.

## 2-minute run

Second try, runtime rendering. 8700 frames per eye in 124 s. The first 400 frames of each eye are separated out because of the startup losses below.

| | Left | Right |
|---|---|---|
| Frames received per second, per eye (session) | 72.0 | 72.0 |
| Presented, all 8700 | 8373 | 8383 |
| Presented, frames 400 to 8699 | 8219 of 8300 | 8224 of 8300 |
| Superseded, frames 400 to 8699 | 59 | 56 |
| Missing, frames 400 to 8699 | 22 | 20 |
| Missing, first 400 frames | 138 | 128 |
| Reassembly, frames lost / recovered from parity | 13 / 1 | 10 / 0 |

Per-stage times over the settled windows (5 s windows after the first 20 s, median of the windows' p50 and p99):

| Stage | p50 | p99 |
|---|---|---|
| Commit to encode start | 0.01 | 0.01 |
| Encode, first eye / second eye on the shared queue | 1.39 / 2.61 | 2.66 |
| Commit to last datagram sent | 1.52 | 2.70 |
| Commit to client reassembled (network) | 3.73 | 7.25 |
| Client decode (V4L2, Iris) | 1.18 | 2.02 |
| Commit to client decode end | 5.21 | 8.48 |
| Commit to presented | 21.36 | 22.44 |

From the client's records, frames 400 to 8699: first shard to reassembled 0.02 ms p50 and 0.08 ms p99, decode 1.18 ms p50 and 2.02 to 2.06 ms p99 (21.5 ms for the first picture), decode end to composited 16.2 ms p50 and 38 to 39 ms p99. The stream carried 3.3 Mbit/s for both eyes.

Decode time is the wall time from an access unit queued on the Iris decoder to its picture. The Iris engine's own busy time is not exposed. The client process, measured from `/proc` and the `msm` DRM fdinfo of its render device over the 30-minute run while the runtime rendered: 9.4% of one CPU core, 6.0% GPU engine busy (0.7% GPU, 6.2% CPU while the runtime did not render), resident memory flat at 124 MB.

## 30-minute run

1811 s, 130 000 frames per eye, one session and one client process from start to end.

| | Left | Right |
|---|---|---|
| Frames received per second, per eye | 71.8 | 71.8 |
| Presented | 116 711 | 116 656 |
| Superseded | 13 108 | 13 174 |
| Missing (`lost` records) | 181 (0.14%) | 170 (0.13%) |
| Reassembly, complete / lost / recovered from parity | 129 902 / 90 / 9 | 129 906 / 85 / 10 |
| Keyframe requests answered by the session | 174 | |

Presented and superseded counts include the first 202 s with the runtime not rendering. For the 115 000 frames per eye after it (frames from 205 s on): presented 114 266 left and 114 211 right, superseded 800 and 874; missing 179 and 160.

| Stage, after 205 s | p50 | p99 | Max |
|---|---|---|---|
| Commit to encode start (session, median of windows) | 0.01 | 0.01 | 0.17 |
| Commit to client reassembled | 3.92 | 7.98 | 27.99 |
| Client decode | 1.16 | 1.98 | 2.96 |
| Commit to client decode end | 5.19 | 9.23 | 28.97 |
| Decode end to composited | 16.8 | 42.1 | 50.7 |
| Commit to presented | 21.92 | 23.56 | 53.98 |

The windows' bitrate was 2.8 Mbit/s for both eyes at the median, between 2.2 and 3.4.

- Stalls: no reconnect and no link-lost event during the run (`control link lost` appears once, when the client exited). After 205 s the longest gap between two consecutive decoded frames of an eye was 65.5 ms, and 16 gaps exceeded 50 ms. Before that, the frame loop of a runtime that was not rendering gave gaps of 110 to 150 ms.
- Missing frames: 90 loss events per eye, spread evenly over the run (49, 68, 48, 82, 62 and 42 missing frames per 5 minutes, both eyes together), each a run of 2 consecutive frames (left eye: 89 events of 2 frames, one of 3), each followed by a keyframe request.
- Drift: the display time of each frame minus its decode end, which depends on clock sync, stayed between 45.3 and 46.8 ms (per-minute p50) from minute 4 to minute 30 with no trend. The session's frame rate stayed between 71.6 and 72.4 fps in every 5 s window.

## OpenVR game through xrizer

Not run. The other half of the exit criterion needs a VR game installed through Steam on this PC. Its Steam library holds Celeste, Cities: Skylines II, Cyberpunk 2077, Helldivers 2, Kerbal Space Program, Oxygen Not Included, SpaceEngine and Subnautica 2 with a manifest each. `Half-Life Alyx` and `Tetris Effect Connected` exist as folders of 12 KB and 204 KB with no manifest and no game files, so they are not installed. None of the installed games is a VR title. An xrizer build is present under `~/.local/lib/xrizer-frame-shell` and registered in the OpenVR paths, so the missing piece is the game. Nothing was installed.

The comparison against WiVRn on the same Frame and network was not run either.

## Observations

- The runtime's state follows something outside the client: the same client and session sat in `SYNCHRONIZED` for 202 s in one run, and reached `VISIBLE` within a second of start in another. The client is unchanged between them.
- Startup losses in the second 2-minute run: from the first frames to about frame 340 (5 s), the session logged 33 keyframe requests. The pattern was 8 missing frames, a keyframe, then the next loss about 12 frames later, every 20 frames. One 5 s window in this stretch had `commit_to_received` p99 of 171 ms, against 7 ms later. The cause is not determined. The 30-minute run began while the runtime was not rendering, and had 4 to 9 requests a minute from the point it started rendering, none in a burst like this.
- The client asks for 90.00001 Hz and logs that the runtime accepted it, yet frames arrive at 72 per second in every window of every run. The session paces to the client's display timing, so the runtime's display period appears to be 72 Hz. The reason was not looked at.
- A reassembly loss costs two frames per eye in every case but one, so the "missing" count is about twice the reassembly "lost" count. The source of the extra frame was not traced.
- A frame's display time is about 46 ms after its decode end at p50, and the client composites it 16 ms after decode end at p50. Of the 21.4 ms from commit to presented, 5.2 ms is the pipeline up to decode end.
- No image on the display was checked. Presentation is inferred from the runtime's session states and from frames that ended with a projection layer.
