# Phase 2 on the Steam Frame over Wi-Fi

2026-11-24. Three checks of phase 2 on a Steam Frame: recovery frames on the Iris decoder, the delay-gradient controller on Wi-Fi, and pairing through `kestrel-server`. `hello_xr` ran on the PC against `kestrel-session`, and `kestrel-client --openxr` ran on the Frame, both built from `main` at `f3ec0de` (protocol 1.2, pacing 0.25, parity fixed at 0.1). Per-run summaries are in [phase2-frame.json](phase2-frame.json).

## Setup

| | |
|---|---|
| PC | RX 9070 XT (RADV), `build/session` as `RelWithDebInfo`, wired at 1 Gbit/s |
| Frame | SteamOS 0.5.10, kernel 7.2.0, SteamVR 2.19.4 running, client from `cargo xtask frame-build` inside Steam Linux Runtime 4 arm64 |
| Wi-Fi | Frame on Wi-Fi 7 at 5745 MHz, 80 MHz wide, -49 dBm, 576 Mbit/s PHY rate both ways (`iw dev wlan0 link`, read once between runs) |
| Stream | H.265, 2160x2160 per eye, 90 Hz, 50 Mbit/s per eye, the runtime's recommended size and the rate the client set |
| App | `hello_xr -g Vulkan2 -ff Hmd -vc Stereo`, with its own frames (natural) or with `--pad-frames` (padded, 69,444 bytes per frame) |
| Runs | 5400 frames per eye (60 s), one of 16,200 |

Nobody wore the headset. In every run SteamVR kept the OpenXR session `SYNCHRONIZED`, so the client's frame loop ran at about 10 Hz, every frame ended without layers and nothing was drawn. The client still decoded every frame it received. The corrupted-refresh share of the exit criterion needs a display that refreshes, so this file counts missing frames instead: frames of either eye that were not decoded, because they were lost in reassembly or because the frame they reference was missing. This is the "missing frames" column of [phase2-recovery.md](phase2-recovery.md).

Another agent's test loop ran on the PC throughout. In the compared runs, the 1-minute load average at start was 21.9 to 47.1 on 16 threads, except two runs at 4.5 and 5.5, and the session sent 82.2 fps or more in every 5 s window after the first. The `recovery-natural-1728` runs, paced at 72 fps, started at 25.7 to 52.3 and sent 69.2 fps or more.

## Recovery frames on the Iris decoder

The datagrams passed through the `kestrel-netsim` relay of [session.md](../session.md#impaired-links) on the PC and then over Wi-Fi. The relay binds loopback only, so two `socat` processes forwarded TCP 9770 and UDP 9781 on the PC's LAN address to it, and the session named UDP port 9781 to the client. `loss-1-bursts` is the exit criterion's profile; `clean` adds no loss, which leaves Wi-Fi's own. The same seed drops the same datagrams by position: the relay dropped 432 to 591 of the server's datagrams per natural run and 13,302 to 14,167 per padded run.

The keyframe path was forced with a client built from `bc58f52`, the protocol 1.1 baseline. Against a 1.1 client the current session sends frames without references and answers each request with a keyframe ([protocol.md](../protocol.md) section 4.11).

Means over the runs, with the least and greatest run for the missing share. Counts add both eyes, about 10,800 frames per run. Keyframes include the first frame of each eye. Commit to decoded is the median over the session's 5 s windows, as in [phase2-transport.md](phase2-transport.md).

| Frames | Profile | Recovery | Runs | Missing, % | Missing | Lost in reassembly | Keyframes | Recovery frames | Requests | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|---|---|
| natural | `loss-1-bursts` | reference (1.2) | 3 | 1.74 (1.34 to 2.02) | 188.0 | 121.3 | 2 | 49.7 | 51.0 | 7.09/12.13 |
| | | keyframe (1.1) | 3 | 1.73 (1.29 to 2.03) | 187.0 | 121.7 | 50.7 | 0 | 49.7 | 7.45/13.97 |
| | `clean` | reference (1.2) | 2 | 0.06 (0.04 to 0.07) | 6.0 | 3.0 | 2 | 3.0 | 3.0 | 7.12/12.63 |
| | | keyframe (1.1) | 2 | 0.45 (0.04 to 0.87) | 49.0 | 12.5 | 12.5 | 0 | 11.5 | 7.29/13.66 |
| padded | `loss-1-bursts` | reference (1.2) | 3 | 11.82 (9.77 to 13.08) | 1279.7 | 701.7 | 2 | 593.7 | 666.0 | 11.79/18.64 |
| | | keyframe (1.1) | 3 | 16.29 (12.85 to 18.68) | 1761.7 | 769.3 | 604.3 | 0 | 659.0 | 12.05/19.00 |

- Iris decoded every recovery frame. Over the 19 runs with the 1.2 client in this file, 2415 recovery frames referenced a frame 2 to 12 frames back: 662 two back, 1103 three back, 420 four back, and 3 twelve back. No frame was undecodable, the client logged no decoder warning or error, and no frame was held back for a missing reference. A recovery frame took 1.50 to 1.75 ms to decode at p50 per run, other frames 1.58 to 1.70 ms.
- Keyframes stayed at the first one per eye in 18 of those 19 runs. In the other (`ap-3` below), a Wi-Fi stall of about 300 ms lost frames 91 to 117 of both eyes. The session logged one request per eye, for frame 91 from frame 90, sent no recovery frame, and answered with a keyframe at frame 118, as it does when it no longer holds the named reference.
- With natural frames the two schemes missed the same number of frames: 200, 145 and 219 against 203, 139 and 219 for seeds 1 to 3. On loopback, reference recovery had cut natural `loss-1-bursts` from 275 to 240 missing frames ([phase2-recovery.md](phase2-recovery.md)).
- With padded frames reference recovery missed fewer frames for each seed: 12.62, 13.08 and 9.77% against 12.85, 17.32 and 18.68%. Frames missing beyond those lost in reassembly fell from 992 to 578 per run.
- Padded `loss-1-bursts` missed far more on the Frame than on loopback: 11.82% of frames against 4.38% (473 of 10,800) with reference recovery in [phase2-recovery.md](phase2-recovery.md). Wi-Fi lost datagrams on top of the relay: the client reported 2.3 to 3.7% loss in the median window, against the relay's 2.0%. Each lost frame also cost more: 1.82 missing frames per frame lost in reassembly, against 1.11 on loopback. Most recovery frames came 2 to 4 frames after their reference, so the frame after a lost one was usually missing too.
- On `clean`, Wi-Fi alone lost 2 to 4 frames per run with the 1.2 client, and each cost about two frames. The 1.1 runs on `clean` differ mostly by one run (`kc11-s2`, 94 missing), in which Wi-Fi loss reached 2.25% in a 5 s window and the controller counted 14 decreases.

A 1.1 client copied to the Frame as `kestrel-client-1.1` ran at 1728x1728, and the session paced it at 72 fps, while the same binary named `kestrel-client` got 2160x2160 at 90 Hz. SteamVR's journal names the app `system.generated.openxr.kestrelvr.kestrel-client` with a preferred refresh rate of 90 Hz, and gave the other binary a recommended size of 1728x1728. From these lines, SteamVR keeps resolution and refresh settings per application, and those for `kestrel-client` ask for 90 Hz; its settings files were not read. The 1.1 rows above are the reruns under that name; the first runs are in the JSON as `recovery-natural-1728` and are not compared.

## Adaptive bitrate on Wi-Fi

The client connected to the session directly, without the relay. Each run used the session's defaults plus the flags in the first column.

| Frames, flags | Runs | Missing, % | Lost in reassembly | Decreases per run | Encoder Mbit/s per eye, median of windows (least) | Received Mbit/s, median of windows | Loss %, median of windows (most) | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|
| padded, fixed bitrate | 3 | 0.58 (0.26 to 0.94) | 34.3 | 2, 5, 3 | 50 (50) | 115.0 to 115.5 | 0.01 to 0.03 (0.61) | 9.92/14.66 |
| padded, `--adaptive-bitrate` | 3 | 0.78 (0.43 to 1.18) | 45.7 | 5, 2, 4 | 48.8 to 50.0 (34.5) | 113.0 to 115.4 | 0.02 to 0.04 (0.51) | 9.99/15.18 |
| padded, `--adaptive-bitrate --min-parity 0.05 --max-parity 0.5` | 2 | 0.61 (0.59 to 0.64) | 40.0 | 2, 2 | 49.1 to 49.6 (45.8) | 108.6 to 109.8 | 0.00 to 0.04 (0.81) | 10.06/14.03 |
| padded, `--adaptive-bitrate`, 180 s | 1 | 1.17 | 193 | 3 | 49.0 (44.1) | 113.8 | 0.05 (0.67) | 9.90/14.18 |
| natural, fixed bitrate | 1 | 0.20 | 13 | 2 | 50 (50) | 3.6 | 0.00 (0.54) | 6.99/11.66 |
| natural, `--adaptive-bitrate` | 1 | 0.06 | 4 | 2 | 10.1 (10.1) | 3.6 | 0.00 (0.00) | 6.80/10.83 |

Decreases are the controller's count at the run's last window. The controller runs with a fixed bitrate too; only `--adaptive-bitrate` applies its rate. The log does not say which signal caused a decrease. Loss stayed under the 10% the loss signal acts on, so it was the delay gradient or the 15 ms queue rule.

- The link carried the padded stream. At a fixed 50 Mbit/s per eye the client received 113.8 to 118.9 Mbit/s in every 5 s window, with at most 0.61% loss.
- The delay signals cut the rate 2 to 5 times a minute that the link did not need. In the fixed runs the session kept sending the full rate through every decrease, and the received rate and the loss did not change.
- There was no sawtooth. With `--adaptive-bitrate` a decrease lowered the encoder to 34.5 to 47.5 Mbit/s per eye for one or two 5 s windows, and the rate was back above 48.8 Mbit/s within 10 s. The 180 s run had 3 decreases, about one a minute. Between them the bitrate settled at 48.8 to 50 Mbit/s per eye, just under the 50 Mbit/s cap.
- Adaptive bitrate did not measurably reduce missing frames: 0.78% (0.43 to 1.18) against 0.58% (0.26 to 0.94) with a fixed bitrate. With parity bounds of 0.05 and 0.5 the median parity was 0.052 and the missing share 0.59 to 0.64%, within the same range.
- With natural frames the encoder fell to the 10 Mbit/s floor at the first decrease, 15 to 20 s into the run, and stayed there. `hello_xr` sends 3.6 Mbit/s on the wire. A decrease sets the rate to 85% of what the client received, and the rate grows only to 1.5 times that, so below about 16 Mbit/s received the rate cannot leave the floor. The fixed run's allowance fell to the floor in the same way after its first decrease. With `hello_xr` this costs nothing. A game whose scene goes from light to heavy would get 10 Mbit/s per eye at first, and then a rate that grows by at most 8% a second while the content fills it, about 21 s to reach 50 Mbit/s. That part is inferred from the rule, not measured.

Adaptive bitrate should stay opt-in. On this link it changed nothing measurable, the delay signals cut the rate about once a minute without cause, and with a light stream it holds the encoder at its floor. To change the default, it needs a measured gain on a link that cannot carry the full rate (farther from the access point, or a busy channel), and a rule that lets the rate leave the floor when the app, not the link, limits the received rate.

## Pairing through kestrel-server

`kestrel-server` ran on a private session bus: a `dbus-daemon` with its own configuration and socket in `/tmp/kvr-fr`. The daemon's `KESTREL_CONFIG_DIR` was a new directory, and so was the client's, `~/kestrelvr-dev/p2/keys-pair` on the Frame, so the existing pairing on both sides was not touched.

1. `kestrel status` showed no session, pairing off and 0 paired headsets.
2. `kestrel pair` read its standard input from a FIFO. `kestrel-client 10.26.0.56:9770 --openxr --pair --frames 2700` printed `Pairing code: 882 439. Enter it on the PC.`, and `kestrel pair` printed `Pairing request from SteamVR/OpenXR : cv (10.26.0.207). Enter the code shown on the headset:`.
3. Writing `882 439` to the FIFO gave `Paired with SteamVR/OpenXR : cv.` The session started streaming 2160x2160 per eye at 90 Hz, and `kestrel status` showed `Session: streaming to SteamVR/OpenXR : cv at 10.26.0.207:50154` and 1 paired headset.
4. With `hello_xr` started, the client decoded all 2700 frames of both eyes, none lost in reassembly. After it exited, `kestrel status` showed `link to SteamVR/OpenXR : cv lost; waiting for it to reconnect`.
5. The runs above used the same two key directories with `kestrel-session` on its own. Afterwards `kestrel devices revoke c5146c36…` printed `Unpaired SteamVR/OpenXR : cv.`, `kestrel devices` listed none and `headsets.json` held `[]`. The client then failed with `the PC refused this client's key (this headset is not paired with this PC); pair again`.

The daemon and the bus were stopped afterwards. The device name is the OpenXR system name the runtime reports, `SteamVR/OpenXR : cv`, so `kestrel devices` does not show "Steam Frame".

## Other findings

- The client crashed with SIGSEGV after printing its result in 4 runs: 1 of 23 runs of the current client (`app-1`; the 19 runs in this file, two trial runs, the pairing run and the run after revoking) and 3 of 13 runs of the 1.1 build. `coredumpctl` lists them but the dumps are inaccessible to the `steamos` user. [frame-client-exit.md](frame-client-exit.md) has the cause and the fix.
- In 3 runs the client warned `the server streams at 90 Hz, which the headset does not offer; it offers [72.0] Hz`. The session still streamed at 90 fps.

## Not covered

- Anything on the display: no frame was drawn, so the corrupted-refresh share was not measured, and the pictures decoded from recovery frames were not compared with a reference.
- References 13 to 15 frames back: the longest distance seen was 12.
- Other Wi-Fi conditions. All runs used one position near one access point. How the controller behaves on a link that cannot carry 114 Mbit/s was not tested.
- Pacing on Wi-Fi: every run used the 0.25 default, so its effect against no pacing is still unmeasured.
- Few runs: 2 or 3 per set, and one each with natural frames and adaptive bitrate. The PC was loaded by another job in all but two runs.
