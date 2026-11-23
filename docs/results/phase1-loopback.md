# Phase 1 loopback results

`hello_xr` rendering to `kestrel-session`, streamed to `kestrel-client` on the same machine. Session, client and the impairment relays all ran on loopback, so the numbers cover the software path without a real network or headset display.

## Setup

| Item | Value |
|---|---|
| Commit | `19c451c` (`phase1/session`) plus `crates/kestrel-netsim/examples/relay.rs` |
| CPU, GPU | Ryzen 7 7800X3D, RX 9070 XT |
| Kernel | Linux 7.3.5-zen1 (NixOS) |
| Vulkan driver | RADV, Mesa 26.3.1 |
| Toolchain | rustc 1.100.0, CMake 4.4.4, ffmpeg 9.0.2 (libavcodec, software HEVC decode) |
| Stream | H.265, 1832x1920 per eye, 90 Hz, 50 Mbit/s target per eye |

Everything was built as in [session.md](../session.md) and [client.md](../client.md): `cargo build --release --workspace` and `cmake --build build/session`, both inside `nix develop`. `XDG_RUNTIME_DIR` was `/run/user/1000`.

## Commands

Session, client and app, in that order. `run1.sh`-style wrappers started them and waited for the client to finish:

```sh
build/session/kestrel-session --listen 127.0.0.1:9770
target/release/kestrel-client 127.0.0.1:9770 --headless --motion --frames 2700 --stats-json stats.jsonl
XR_RUNTIME_JSON=$PWD/build/session/openxr_kestrel-dev.json hello_xr -g Vulkan2 -ff Hmd -vc Stereo
```

For the impaired runs the client connects through `crates/kestrel-netsim/examples/relay.rs`, which prints the client command line to use. The relay sits on the server-to-client UDP path and the TCP control path. Client-to-server UDP bypasses it, because the client sends to the UDP port the server names and the session has no option to name a relay port. That path carries poses and frame times, so it was not impaired.

```sh
relay --server-tcp 127.0.0.1:9770 --server-udp <UDP port from the session log> --seconds 55 --loss 0.01
relay ... --burst-loss 0.02 --burst-length 5
relay ... --delay-ms 5 --jitter-ms 2
```

## Runs 1 and 2: 2700 frames per eye

Each run lasted about 31 s. Session columns are the median across the 5 s windows at 80 fps or more of each window's p50 and p99, in milliseconds. The first, partial window is left out.

| | Clean | 1% loss | 2% loss, 5-datagram bursts | 5 ms delay, 2 ms jitter |
|---|---|---|---|---|
| Session fps per eye | 90.0 | 90.0 | 90.0 | 90.0 |
| Session Mbit/s, both eyes | 8.4 | 8.3 | 8.5 | 8.4 |
| Frames presented, left/right | 2698/2698 | 2298/2332 | 2037/2049 | 2698/2698 |
| Frames superseded, left/right | 2/2 | 398/356 | 488/481 | 2/2 |
| Frames lost (gap), left/right | 0/0 | 4/12 | 175/170 | 0/0 |
| Missing frames reported by the client | 0 | 16 | 345 | 0 |
| Keyframes in the stream, left/right | 1/1 | 3/7 | 78/68 | 1/1 |
| `IdrRequested` events at the session | 0 | 8 | 147 | 0 |
| Datagrams dropped by the relay | 0 | 353 of 35300 | 805 of 36058 | 0 of 35613 |
| Client exit status | 0 | 1 | 1 | 0 |

| Stage, p50 / p99 ms | Clean | 1% loss | Bursts | Delay and jitter |
|---|---|---|---|---|
| `submit_frame` to encode start | 0.01 / 0.01 | 0.01 / 0.01 | 0.01 / 0.01 | 0.01 / 0.01 |
| Encode, left eye | 3.05 / 3.09 | 3.07 / 3.12 | 1.61 / 3.09 | 3.04 / 3.08 |
| Encode, right eye | 1.59 / 3.09 | 1.62 / 3.12 | 2.99 / 3.09 | 1.61 / 3.07 |
| GPU encode | 1.45 / 1.45 | 1.45 / 1.45 | 1.45 / 1.46 | 1.45 / 1.45 |
| Send | 0.03 / 0.06 | 0.03 / 0.06 | 0.03 / 0.07 | 0.03 / 0.06 |
| `submit_frame` to last datagram sent | 1.68 / 3.14 | 1.72 / 3.17 | 1.67 / 3.14 | 1.72 / 3.13 |
| `submit_frame` to client reassembled | 1.67 / 3.13 | 1.73 / 3.18 | 1.69 / 3.15 | 6.05 / 7.49 |
| Client decode | 2.13 / 2.69 | 2.12 / 2.88 | 2.09 / 3.17 | 2.12 / 2.99 |
| `submit_frame` to client decode end (app commit to decode) | 4.71 / 5.78 | 4.92 / 5.80 | 4.93 / 5.85 | 8.44 / 10.18 |

The left and right encode rows swap between windows, because the eyes share RADV's single encode queue and the second one waits. The largest single-window p99 for app commit to decode was 5.87, 6.03, 6.09 and 10.20 ms in the four runs.

### FEC and keyframes

The transport has no counter for frames rebuilt from parity, so recovery by FEC is not measured. Bounds from what was counted:

- 1% loss: 353 datagrams dropped across 5400 frames of about 6.5 datagrams per eye and frame. If each drop hit a different frame, at most about 337 frames were rebuilt from parity and 16 were not. The 16 unrecoverable frames led to 8 keyframe requests, since adjacent losses share one.
- Bursts: 805 datagrams dropped. 345 frames were lost and 147 keyframe requests followed. A burst of 5 datagrams exceeds the 10% parity (one or two shards per frame), so most frames inside a burst are lost, and FEC only covers the frames a burst clips at its edge.
- Delay and jitter: nothing dropped, no keyframe requests. Jitter reorders datagrams without costing a frame. First shard to reassembled was 1.17 ms at p50 and 1.85 ms at p99, with a 9.2 ms maximum.

The client exits nonzero in the loss runs because `--frames` requires every frame to be decoded. After each loss the stream resumed at the next keyframe in every case, and the stream was decoding at the end of each run.

The superseded share (about 15% under loss against 0.07% clean and in the delay run) comes from the client's and session's separate 90 Hz timers drifting in phase, as client.md describes, and not necessarily from the loss. The runs did not isolate this, so the cause is unconfirmed.

## Run 3: link drop

`hello_xr` was started, then the client was stopped mid-stream.

| Case | Result |
|---|---|
| `kill -9` the client at 15 s, start a new client process 3 s later | The new client is declined (`the server declined the session`). The session logs `stream closed (Replaced); stopping the session`, exits, and `hello_xr` goes to `EXITING`. No resume. |
| `SIGSTOP` the client for 4 s, then `SIGCONT` | The session logs `link lost` after 1.5 s, then `headset resumed` and keyframe requests for both eyes. `hello_xr` and the session kept running. The client reports a resumed session, but the right eye never presents again: 1762 right-eye frames after frame 1500 were `skipped`. The session itself returned to 90 fps. |

The first case matches the session.md statement that a session serves one connection. A restarted client process starts a new session with a new `Hello`, and the session treats it as a replacement of the live connection and stops. Resume works only within one client process. The second case shows the defect described under "Not done" in session.md, in a stricter form: after the resume one eye is lost for good.

## Run 4: windowed client

The windowed `kestrel-client --motion` ran for 10 s against the session with `hello_xr`. The status bar read 90 fps, decode 2.7 ms, latency 5.8 ms, missing 0. [phase1-client-window.png](../images/phase1-client-window.png) (77 KB) was captured with spectacle's active window mode on KDE Wayland.

![The client window showing hello_xr's cubes in both eyes](../images/phase1-client-window.png)

## Defects

1. A restarted client process cannot rejoin. The session stops and `hello_xr` exits.
2. After a resume following a silent link, the right eye stays in `skipped` for the rest of the run, although the session sends keyframes and streams at 90 fps. Reproduced with `SIGSTOP`.
3. The session names no UDP port to advertise, so the client-to-server UDP path cannot go through a relay and cannot be impaired.
4. The transport counts no FEC recoveries, so FEC and keyframe recovery cannot be compared directly.
5. The session leaves `$XDG_RUNTIME_DIR/kestrel_comp_ipc` behind when it receives SIGTERM while it is already shutting down, and the next start fails with `Address already in use`. This happened once, when a run script sent SIGTERM to a session that was stopping itself; the later runs waited for the session to exit and left no socket.

## Follow-up, 2026-11-23

Defect 2 was fixed on `phase1/transport-fixes`: the client restarted its decoders on resume and dropped the resumed stream's keyframe, so an eye stayed dark. The original report that the left eye presented at half rate was a misreading: the fps figure averages both eyes ([client.md](../client.md)), so one dark eye halves it.

## Not covered

- The client's NV12 conversion and window drawing were not timed separately.
- Latency here excludes any real display, network or encode-queue contention from a second headset.
- Each impairment was run once with one seed.
