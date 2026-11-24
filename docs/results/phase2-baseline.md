# Phase 2 baseline: keyframe recovery on the loopback harness

The phase 2 exit criterion compares visibly corrupted frames against the IDR-request baseline on the same harness (architecture.md section 14). This file defines the measure, the harness and its impairment profiles, and gives the baseline: keyframe recovery as phase 1 left it, measured on 2026-11-23.

## Measure

The client counts, per eye, what each display refresh showed, from the first refresh that showed a frame in either eye ([client.md](../client.md)):

- **Frozen**: the eye showed its previous frame again, or nothing, because no new frame was due. Refreshes the render loop missed count as frozen.
- **Broken**: the eye showed a new frame decoded after a frame of that eye since the last keyframe was not decoded, so the picture can carry errors from the missing reference.

A visibly corrupted frame is a refresh that is frozen or broken. The tables give corrupted refreshes of both eyes as a percentage of their refreshes. With keyframe recovery the transport drops every frame after a loss until the next keyframe, so broken stays 0 and every loss shows as frozen refreshes. A scheme that decodes past a loss, as reference-frame recovery or intra refresh can, shows up as broken unless its reference chain is intact.

Refreshes are counted rather than frame outcomes because a frame that arrives late but decodes still freezes the display for a refresh. The clean profile gives the floor: refreshes the session's pacing missed without any loss.

## Profiles

`kestrel-netsim` defines four profiles (`Profile::ALL`). Each relay direction draws three random numbers per datagram from its own seeded generator, so the nth datagram meets the same draws in every run with the same seed. How many datagrams a run sends depends on the stream; the padded clean runs forwarded exactly 692,057 datagrams server to client in all three runs, and the two padded loss-1 runs with seed 1 dropped 6,924 datagrams each.

| Profile | Server to client | Client to server | Measured loss, server to client |
|---|---|---|---|
| `clean` | none | none | 0 |
| `loss-1` | 1% random loss | same | 0.96 to 1.01% |
| `loss-1-bursts` | 1% random loss plus Gilbert-Elliott bursts that drop another 1%, 8 datagrams long on average | same | 1.91 to 2.14% |
| `bottleneck` | 100 Mbit/s rate limit with a 20 ms drop-tail queue, 2 ms delay | 2 ms delay | 0 natural, 12.4 to 12.6% padded |

The bottleneck's 100 Mbit/s is below what the session sends when frames fill its 50 Mbit/s per eye, about 114 Mbit/s with parity and headers, so that a congestion controller has something to find. It drops datagrams only when the offered load exceeds it.

## Harness

```sh
export XDG_RUNTIME_DIR=/tmp/kvr-p2   # short, so Monado's socket path stays under 108 bytes
nix develop --command cargo xtask loopback --runs 3 --seconds 60 --out target/loopback
nix develop --command cargo xtask loopback --pad-frames --runs 3 --seconds 60 --out target/loopback-padded
```

For each profile and seed, `cargo xtask loopback` starts the relays in its own process with the profile in both directions, writes a key store that pairs the session and the client, starts `kestrel-session` with `--udp-port` and `--advertise-udp-port`, the client (`kestrel-client --headless --no-audio --motion --view-size 2160x2160 --frames 5400`) and, once the session's IPC socket exists, `hello_xr -g Vulkan2 -ff Hmd -vc Stereo`. The client's `Close` after 5400 frames per eye ends the session and `hello_xr`. The job writes each run's logs, `stats.jsonl` and `result.json`, and `summary.json` and `summary.md` for the whole set. Run n of a profile uses seed n.

| Item | Value |
|---|---|
| Commit | `5287454` (`phase2/transport`), with documentation edits not yet committed |
| CPU, GPU | Ryzen 7 7800X3D, RX 9070 XT (RADV GFX1201) |
| Kernel, driver | Linux 7.3.5-zen1 (NixOS), Mesa 26.3.1 |
| Toolchain | rustc 1.100.0, CMake 4.4.4, ffmpeg 9.0.2 (libavcodec, software HEVC decode) |
| Builds | `kestrel-client` in release; `kestrel-session` with `cmake --build build/session`, whose Rust core is a dev build with the workspace's per-package `opt-level = 3` overrides |
| Stream | H.265, 2160x2160 per eye, 90 Hz, 50 Mbit/s per eye, 10% parity, protocol 1.1, encrypted |

Two content variants ran on every profile:

- **Natural**: `hello_xr`'s frames as encoded, 9.1 Mbit/s for both eyes at the session, 8.7 kB per eye and frame on the wire with parity and headers.
- **Padded**: the session with `--pad-frames`, which fills each frame with filler data to 69,444 bytes ([session.md](../session.md)), 100 Mbit/s at the session and 79.5 kB per eye and frame on the wire. Beat Saber on the Frame averaged up to 114 Mbit/s for both eyes in a 5 s window ([phase1-beatsaber.md](phase1-beatsaber.md)), so padded frames come closer to a game's shard count per frame than `hello_xr`'s do. Padded frames all have the same size, while a game's vary from frame to frame.

`kestrel-test-server` was not used for the baseline. It does not pace frames to the client's display, and two 15 s clean runs against it at 2160x2160 showed 9.4 and 11.6% of refreshes frozen with no loss.

Other workloads shared the machine: browsers, Steam and another agent's builds and test runs. The load average at the start of each run was 2.5 to 14.7 on 16 threads. A run counts as contended below when one of its 5 s session windows after the first fell under 80 fps, or when the client's mean decode time over one second rose above 10 ms; it is 3.7 to 4.4 ms in uncontended clean runs.

## Results

Means over three runs, with the range of the corrupted share across the runs. Counts add both eyes over 60 s, 10,800 refreshes. For commit to decoded, each run gives the median of the session's per-window p50 and p99 over its 5 s windows at 80 fps or more after the first, and the table averages those over the runs.

### Natural frames

| Profile | Corrupted, % | Frozen | Broken | Missing frames | Keyframes | Keyframe requests | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|
| `clean` | 0.29 (0.25 to 0.32) | 31.0 | 0 | 0 | 2 | 0 | 8.16/10.08 |
| `loss-1` | 0.56 (0.45 to 0.65) | 61.0 | 0 | 28.0 | 26.0 | 24.0 | 8.27/10.29 |
| `loss-1-bursts` | 4.03 (2.75 to 5.95) | 442.7 | 0 | 272.7 | 138.7 | 139.3 | 8.66/14.90 |
| `bottleneck` | 0.31 (0.28 to 0.35) | 33.7 | 0 | 0 | 2 | 0 | 11.15/13.70 |

### Padded frames

| Profile | Corrupted, % | Frozen | Broken | Missing frames | Keyframes | Keyframe requests | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|
| `clean` | 0.31 (0.30 to 0.33) | 33.3 | 0 | 0 | 2 | 0 | 9.39/11.75 |
| `loss-1` | see below | | 0 | 0 | 2 | 0 | 9.51/12.20 |
| `loss-1-bursts` | 6.89 (5.35 to 9.02) | 753.0 | 0 | 587.3 | 406.0 | 418.0 | 9.23/11.63 |
| `bottleneck` | 77.34 (76.06 to 78.71) | 8383.3 | 0 | 8361.3 | 1050.0 | 1521.0 | 20.99/26.42 |

Padded `loss-1` ran twice, three seeds each:

| Seed | Corrupted, % | Frozen | Missing frames | Session windows under 80 fps | Highest client decode, mean over one second, ms |
|---|---|---|---|---|---|
| 1 | 3.08 | 341 | 0 | 0 of 11 | 13.4 |
| 2 | 17.71 | 2211 | 0 | 5 of 12 | 22.1 |
| 3 | 19.66 | 2505 | 0 | 7 of 13 | 22.0 |
| 1, second run | 0.74 | 80 | 0 | 0 of 11 | 5.1 |
| 2, second run | 5.92 | 675 | 0 | 2 of 11 | 20.9 |
| 3, second run | 5.78 | 639 | 0 | 0 of 11 | 10.6 |

Parity rebuilt about 2,400 frames per eye in each of these runs and no frame was lost, so every frozen refresh here came from frames that arrived or decoded late. Five of the six runs were contended by the rule above; the uncontended one had 0.74%, against 0.31% clean. The padded `loss-1` baseline is not established by these runs.

### Per run

Every run is in [phase2-baseline-natural.json](phase2-baseline-natural.json), [phase2-baseline-padded.json](phase2-baseline-padded.json) and [phase2-baseline-padded-loss-1-rerun.json](phase2-baseline-padded-loss-1-rerun.json), the `summary.json` files of the three invocations. Runs that the contention rule flags, apart from padded `loss-1`: natural `loss-1-bursts` seed 2 (one window at 72.6 fps, client decode up to 11.2 ms, 5.95% corrupted against 3.40 and 2.75% for the other seeds) and padded `loss-1-bursts` seed 2 (two windows under 80 fps, 9.02% against 6.31 and 5.35%).

## Observations

- Without loss, 0.25 to 0.33% of refreshes were frozen in every run, about one refresh per eye every 4 s, with natural and padded frames alike. Frozen and superseded counts matched within 2 per run: a frame decoded just after its latch waits for the next refresh, which then also has the following frame and shows only that one.
- At 1% random loss with natural frames, parity rebuilt 264 to 310 frames per eye and run, and the 28 missing frames per run cost 30 frozen refreshes beyond the clean floor. A natural frame is about five data shards and one parity shard, so two losses in one frame lose it.
- Of the loss profiles, bursts cost the most: 4.03% of refreshes corrupted with natural frames and 6.89% with padded ones. A padded frame is 50 data shards and 5 parity shards, and a burst is 8 datagrams long on average. Padded runs had 587 missing frames for 418 keyframe requests.
- The padded stream sends 9 times as many datagrams as the natural one (692,000 against 76,000 per run) and had 3 times as many keyframe requests on `loss-1-bursts` (418 against 139).
- The bottleneck drops nothing from natural frames. Commit to decoded rises by 3.0 ms at p50, 2 ms of it the profile's delay. With padded frames, the stream offers about 114 Mbit/s on the wire to the 100 Mbit/s link, the queue overflows and 12.4 to 12.6% of datagrams are dropped. Keyframe requests rise to 1,521 per run on average, and 77% of refreshes are corrupted. Commit to decoded rises by 11.6 ms at p50, 2 ms of it the profile's delay. The offered load stays above the link rate whatever the loss recovery does; this profile is there for the congestion controller.
- Broken stayed 0 in every run, as the transport drops frames after a loss until the keyframe.

## Not covered

- The Steam Frame. Its V4L2 decoder may handle a frame with a missing reference differently from libavcodec, and SteamVR adds its own frame timing; neither is part of this harness. No run used the Frame.
- The client decodes in software on the same CPU as the session and `hello_xr`, so CPU contention reaches the display counts directly, as the padded `loss-1` runs show.
- Keyframe sizes in padded and game streams were not compared.
- Three runs per profile and variant. The ranges are the least and greatest of the three runs.
- The TCP control link is not impaired by any profile.
