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

## Second results, 2026-11-23

Run on `phase1/verify`, the merge of `phase1/session-fixes` and `phase1/transport-fixes` onto `main` (`223a5da`). The only merge conflict was in `docs/session.md`: the two branches each removed different bullets under "Not done", and the merge keeps neither. `Cargo.toml` and `Cargo.lock` merged without conflict. Hardware, toolchain and stream settings are as in the first section. The session was built with `cmake --build build/session` and the workspace with `cargo build --release --workspace`, both inside `nix develop`.

### Changes under test

- The session takes `--udp-port` and `--advertise-udp-port`, so the relay now sits on both UDP directions (`--both-directions`). The first section impaired only server to client.
- A client process that replaces one that lost its link is accepted instead of stopping the session.
- The client keeps its decoders across a resume and asks for a keyframe when a stream starts mid-stream.
- The client counts frames complete, recovered from parity and lost in reassembly, per eye.
- SIGTERM and SIGINT are handled in a signal thread.

### Runs 1 and 2: 2700 frames per eye, relays in both directions

Same scenarios, windows and median method as before. Every run used seed 1. `/run/user/1000/kestrel.pid` did not exist, because Monado is built without libbsd, so the check was for `kestrel_comp_ipc` and running sessions instead.

| | Clean | 1% loss | 2% loss, 5-datagram bursts | 5 ms delay, 2 ms jitter |
|---|---|---|---|---|
| Session fps per eye | 90.0 | 90.0 | 90.1 | 90.0 |
| Session Mbit/s, both eyes | 8.4 | 8.3 | 8.4 | 8.4 |
| Frames presented, left/right | 2698/2698 | 2693/2689 | 2459/2449 | 2698/2698 |
| Frames superseded, left/right | 2/2 | 3/3 | 81/84 | 2/2 |
| Frames lost (gap), left/right | 0/0 | 4/8 | 160/167 | 0/0 |
| Missing frames reported by the client | 0 | 12 | 327 | 0 |
| Keyframes in the stream, left/right | 1/1 | 3/5 | 53/66 | 1/1 |
| Reassembly complete, left/right | 2701/2701 | 2560/2547 | 2614/2609 | 456/502 |
| Reassembly recovered from parity, left/right | 0/0 | 139/150 | 23/18 | 2244/2198 |
| Reassembly lost, left/right | 0/0 | 2/4 | 66/76 | 0/0 |
| Datagrams dropped, server to client | 0 of 35472 | 353 of 35297 | 636 of 35886 | 0 of 35501 |
| Datagrams dropped, client to server | 0 of 14019 | 156 of 14000 | 197 of 13665 | 0 of 14013 |
| Client exit status | 0 | 1 | 1 | 0 |

| Stage, p50 / p99 ms | Clean | 1% loss | Bursts | Delay and jitter |
|---|---|---|---|---|
| `submit_frame` to encode start | 0.01 / 0.01 | 0.01 / 0.01 | 0.01 / 0.01 | 0.01 / 0.01 |
| Encode, left eye | 3.04 / 3.08 | 3.05 / 3.09 | 3.04 / 3.09 | 1.61 / 3.07 |
| Encode, right eye | 1.60 / 3.08 | 1.59 / 3.08 | 1.61 / 3.08 | 3.04 / 3.07 |
| GPU encode | 1.45 / 1.46 | 1.45 / 1.45 | 1.45 / 1.46 | 1.45 / 1.45 |
| Send | 0.03 / 0.06 | 0.03 / 0.06 | 0.03 / 0.06 | 0.03 / 0.06 |
| `submit_frame` to last datagram sent | 1.69 / 3.13 | 1.68 / 3.14 | 1.68 / 3.14 | 1.68 / 3.12 |
| `submit_frame` to client reassembled | 1.71 / 3.15 | 3.05 / 3.15 | 1.71 / 3.15 | 8.73 / 10.20 |
| Client decode | 2.13 / 3.01 | 2.12 / 2.89 | 2.11 / 3.14 | 2.12 / 2.98 |
| `submit_frame` to client decode end | 4.84 / 6.04 | 4.95 / 5.85 | 4.94 / 6.03 | 11.14 / 12.89 |

The largest single-window p99 for app commit to decode was 6.26, 5.92, 6.13 and 13.00 ms. The client's first shard to reassembled took 0.01 ms at p50 and 0.04 ms at p99 in the clean run, and 1.17 ms and 1.85 ms (9.3 ms maximum) in the delay run.

Compared with the first section:

- The superseded count under loss fell from 398/356 and 488/481 to 3/3 and 81/84. This run did not isolate why.
- With the same seed, the downstream relay again dropped 353 datagrams at 1% loss. At bursts it dropped 636 instead of 805, which is not explained here.
- At 1% loss, 289 frames were completed from parity and 6 were lost in reassembly, so parity completed 289 of the 295 frames that needed it. At bursts, parity recovered 41 frames and 142 were lost, as expected when a burst of 5 exceeds the 10% parity.
- Delay and jitter: the counter reports 4442 frames recovered from parity with no datagram dropped. Most likely parity completed frames whose data shards were late or reordered, but this run did not check that.

### Run 3: link drop

Direct connection with no relay, `hello_xr` running, client started with `--frames 2700` (restarted client: `--frames 1350`).

| Case | Result |
|---|---|
| `kill -9` the client at 15 s, start a new client process 3 s later | The session logs `link lost`, then `a new headset replaced the one that lost its link`. The new client streamed 1350 frames per eye with 0 missing, exit status 0. The session and `hello_xr` kept running. No socket was left behind after the session was stopped with SIGTERM. |
| `SIGSTOP` the client for 4 s, then `SIGCONT` | The session logs `link lost` (`Silent`), then `headset resumed` 2.4 s later. The client logs `resumed session`. Frames 1341 to 1480 were lost in both eyes (140 each, about 1.5 s), and the 1219 frames after that were presented in both eyes (1219 of 1220 per eye). The client exits 1 because `--frames` requires every frame. The session and `hello_xr` kept running. |

### Defects fixed since the first section

- Defect 1 (a restarted client process could not rejoin): not reproduced.
- Defect 2 (one eye never presents after a resume): not reproduced.
- Defect 3 (no UDP port to advertise): the session has the option and both directions were impaired.
- Defect 4 (no FEC counters): the client reports them.

### Remaining defects

1. The session log at default level shows no keyframe request events, so the `IdrRequested` row of the first table is missing from this one.
2. The recovered counter in the delay run does not say whether a frame was rebuilt from parity because a datagram was dropped or only because it arrived late. The row cannot be read as a loss measure under jitter.
3. Defect 5 (leftover `kestrel_comp_ipc` when SIGTERM arrives during shutdown) was not retested. The sessions here exited on their own or on the first SIGTERM, and no socket remained.
4. The stage tables and counters come from one run per scenario with one seed. The difference between the two sections' bursts is unexplained.

## Third results, 2026-11-23: encryption and pacing on

Run on `main` at `a12ac90`, the merge of the pacing, security and controller branches. Every connection was paired and encrypted (protocol 1.0), and the session paced frames to the client's display timing. Hardware, toolchain and stream settings are as in the first section. The session was built with `cmake --build build/session` and the workspace with `cargo build --release --workspace --examples`, both inside `nix develop`.

Setup differences from the earlier sections:

- `XDG_RUNTIME_DIR` was `/tmp/kvr-verify` and `KESTREL_CONFIG_DIR` was `/tmp/kvr-verify-cfg`, shared by session and client. The session listened on 127.0.0.1:9990 with UDP 9991.
- Pairing ran once, with `kestrel-session --pair` and `kestrel-client --pair`, the code piped to the session's standard input. For the relay runs the client's `servers.json` got a copy of the server's entry under the relay's TCP address, because the client looks up the server key by the address it was given.
- The relay chooses its own ports, so those were not in the 9990 to 9999 range. Every relay ran with `--both-directions --seed 1 --seconds 48`.
- Clients ran `--headless --motion --frames 2700`. Counts below cover the first 2700 frames of each eye, except the reassembly counters, which run to the client's exit.

### Runs 1 to 3: 2700 frames per eye, relays in both directions

Session columns are the median across the 5 s windows at 80 fps or more of each window's p50 and p99, without the first window, as before. The loss runs exit with status 1 because `--frames` requires every frame.

| | Clean | 1% loss | 2% loss, 5-datagram bursts |
|---|---|---|---|
| Session fps per eye | 90.0 | 90.0 | 90.0 |
| Session Mbit/s, both eyes | 8.1 | 8.0 | 8.6 |
| Frames presented, left/right | 2700/2700 | 2684/2692 | 2528/2528 |
| Frames superseded, left/right | 0/0 | 2/4 | 6/4 |
| Frames lost (gap), left/right | 0/0 | 14/4 | 166/168 |
| Missing frames in the client's last line, left/right | 0/0 | 14/4 | 166/169 |
| Keyframes in the stream, left/right | 1/1 | 8/3 | 61/61 |
| Reassembly complete, left/right | 2700/2700 | 2558/2560 | 2608/2611 |
| Reassembly recovered from parity, left/right | 0/0 | 136/139 | 24/25 |
| Reassembly lost, left/right | 0/0 | 7/2 | 81/77 |
| Datagrams dropped, server to client | 0 (34982 forwarded) | 346 (34562) | 672 (36369) |
| Datagrams dropped, client to server | 0 (16586) | 179 (16410) | 284 (16018) |
| Client exit status | 0 | 1 | 1 |

| Stage, p50 / p99 ms | Clean | 1% loss | Bursts |
|---|---|---|---|
| `submit_frame` to client decode end (commit to decode) | 4.72 / 5.82 | 4.89 / 5.90 | 4.99 / 6.01 |
| `submit_frame` to client composition (commit to present) | 6.84 / 7.24 | 7.15 / 7.45 | 7.20 / 7.61 |

The largest single-window p99 was 6.01, 6.33 and 6.07 ms for commit to decode and 7.42, 7.67 and 7.96 ms for commit to present. No window in any run fell under 80 fps, apart from the first.

- Commit to present is 2.1 to 2.3 ms above commit to decode at p50.
- At 1% loss parity rebuilt 275 frames and 9 were lost in reassembly. At bursts parity rebuilt 49 and 158 were lost, since a burst of 5 datagrams exceeds the 10% parity.
- Superseded frames were 0 clean and 0.3% or less per eye in both loss runs. [phase1-pacing.md](phase1-pacing.md) reports 0.04 to 0.52% for ten paced runs.

### Run 4: link drop

Direct connection with no relay, `hello_xr` running, client started with `--frames 2700` (restarted client: `--frames 1350`). The runs stopped at the end by the client's own `Close`, which ends the session and `hello_xr` as designed.

| Case | Result |
|---|---|
| `kill -9` the client at 15 s, start a new client process 3 s later | The session logs `link lost`, then 3.0 s later `a new headset replaced the one that lost its link`. The new client streamed 1350 frames per eye, 1349 presented and 1 superseded, 0 missing, exit status 0. Session and `hello_xr` kept running until the new client ended the session. |
| `SIGSTOP` the client for 4 s, then `SIGCONT` | The session logs `link lost` (`Silent`), then `headset resumed` 2.2 s later. The client logs `resumed session`. Frames 1339 to 1497 were lost in both eyes (159 each, 1.8 s). The 1203 frames after that were all decoded in both eyes, and the reassembly counters show 0 lost. The client exits 1 because `--frames` requires every frame. The window containing the stop shows 49.8 fps at the session, and `hello_xr` kept running. |

No socket remained in `/tmp/kvr-verify` after any of the five runs, which the sessions ended on their own or on the SIGTERM sent after the client exited.

### Defects

None in the stream, the pairing or the resume paths. Still open from the earlier sections:

1. The session log at default level shows no keyframe request events.
2. The recovered counter does not say whether parity was needed because a datagram was dropped or only because it arrived late. These runs had no jitter scenario.
3. Defect 5 (leftover `kestrel_comp_ipc` when SIGTERM arrives during shutdown) was not reproduced, and no run sent a second SIGTERM on purpose.

Each scenario ran once with seed 1. The bursts run's right-eye gap count (168 in the first 2700 records) and the client's last line (169) differ by one; this run did not look into it.

## Not covered

- The client's NV12 conversion and window drawing were not timed separately.
- Latency here excludes any real display, network or encode-queue contention from a second headset.
- Each impairment was run once with one seed.
