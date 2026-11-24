# Phase 1 pacing and loss results

Three findings of [phase1-beatsaber.md](phase1-beatsaber.md) and [phase1-frame.md](phase1-frame.md), checked on loopback and on the Steam Frame on 2026-11-23: frames waited 17 ms before composition, missing frames were twice the frames lost in reassembly, and the first seconds of a Frame run had dozens of keyframe requests.

Loopback runs: `hello_xr` rendering to `kestrel-session`, streamed to `kestrel-client --headless --motion --frames 2700` on the same machine through `crates/kestrel-netsim/examples/relay.rs` in both directions. Hardware and stream settings are as in [phase1-loopback.md](phase1-loopback.md). Other agents' builds and sessions shared the machine, at a load average of 2.2 to 11.2 on 16 threads when runs started.

## Startup keyframe loop

In the Frame run with the loop (the second 2-minute run of phase1-frame.md), the left eye asked for a keyframe at frame 16, and from frame 29 to frame 325 both eyes asked at the same moment, mostly 19 or 20 frames apart. Reassembly lost at most 2 frames of the left eye and none of the right in that stretch. The client's records show the cause: the frames before each request arrived together, 170 ms late. Frames 24 to 28 of the left eye, for example, had their first shard 0.3 ms apart, and the frames after them were never delivered. The transport queued four reassembled frames per eye for the decoder. The decoder takes 1.2 ms per frame, so a burst of more than five frames overflowed the queue, the transport dropped the rest and asked for a keyframe, and the eye dropped frames until it came. Why the Frame's link stalled for 170 ms every 270 ms in the first 5 s, at 0.2 to 2 Mbit/s, was not found.

The relay's new `--stall-ms 170 --stall-period-ms 270` holds the link like that, in both directions, for 900 frames:

| Queue | Missing, left/right | Keyframes per eye | Lost in reassembly |
|---|---|---|---|
| 4 frames | 397/397 | 38 | 0 |
| 32 frames | 0/0 | 1 | 0 |

With 32 frames, the frames of each burst are all decoded and all but the newest are superseded. `frames_a_stalled_link_releases_at_once_all_reach_a_slow_decoder` in `crates/kestrel-transport/tests/loopback.rs` fails with a queue of 4 and passes with 32.

## Missing frames per reassembly loss

In the Beat Saber run, the 252 runs of missing frames of the left eye were each at least 2 frames long, and each ended with a keyframe. A typical run: frame 743 was lost in reassembly, frame 744 arrived complete and on time and was dropped, and frame 745 was a keyframe. The count is right: frame 744 is predicted from frame 743, and the transport drops every frame until the keyframe. The transport noticed the loss of 743 only when 744 completed, after the session had encoded 744 from 743, so the keyframe request could only make 745 a keyframe.

With protocol 1.1 the server sends each frame's shards in order, and the client counts a block as lost once more shards are missing than it has parity shards and later shards of the frame have arrived, instead of waiting for the next frame (`a_block_short_of_parity_is_lost_once_later_shards_arrive` in `crates/kestrel-transport/src/reassembly.rs`). At 1% loss in both directions:

| Client | Missing, left/right | Lost in reassembly | Keyframes per eye |
|---|---|---|---|
| Before, seed 1 | 8/8 | 4/4 | 5/5 |
| Before, seed 2 | 18/9 | 9/3 | 10/6 |
| After, seeds 1 to 3, both sessions | 41/16 | 32/15 | not counted |

The After row adds up the six loss runs of the pacing table below, which used the new client with the session before and after the pacing change. It leaves out the right eye of the seed 1 run with the new session: there the software decoder fell 500 ms behind while the machine was loaded (decode 10.4 ms p50 and 34.7 ms p99 in the first window), the 32-frame queue overflowed, and the eye missed 95 frames with 4 lost in reassembly. An earlier seed 1 run with the new client showed the same, 109 missing and 6 lost.

On the Frame with `hello_xr`, two runs of 2700 frames per eye had 3 reassembly losses, and each still cost 2 frames. `hello_xr`'s frames at 0.04 Mbit/s are one or two shards, so a loss takes the whole frame. A whole frame lost shows only when the next one arrives, as before. Game frames of tens of shards lose part of a block more often, which is the case the change covers; that was not measured on the Frame. In neither run did SteamVR take the OpenXR session past `SYNCHRONIZED`, as the headset was not worn, and neither had a burst of keyframe requests at startup.

## Pacing margin

The pacer aimed for the 99th percentile of the last 180 frames' commit to decode end. Now it leaves out keyframes, aims for the 90th percentile and keeps a margin of at least 1 ms that grows by 2 ms when a frame misses its latch ([session.md](../session.md#pacing)).

Wait is decode end to composited of presented frames, per eye, from the client's records. The client was the same in both columns; only the session changed. A run marked with `*` had a 5 s window with `commit_to_decoded` p99 above 20 ms, which on this machine means contention.

| Profile, run | Before: wait p50/p99 ms | Before: superseded L/R | After: wait p50/p99 ms | After: superseded L/R |
|---|---|---|---|---|
| Clean 1 | 5.91/46.62 * | 416/431 | 4.24/17.57 | 156/198 |
| Clean 2 | 3.56/16.68 | 12/14 | 3.88/43.67 * | 97/100 |
| Clean 3 | 3.13/18.09 | 2/3 | 2.78/5.60 | 5/3 |
| 5 ms delay, 2 ms jitter, 1 | 4.05/9.79 | 11/10 | 3.94/7.67 | 16/19 |
| 5 ms delay, 2 ms jitter, 2 | 3.09/7.55 | 1/2 | 5.38/27.31 * | 174/173 |
| 5 ms delay, 2 ms jitter, 3 | 3.33/7.78 | 7/6 | 3.28/6.10 | 9/13 |
| 1% loss, seed 1 | 4.28/35.02 | 13/12 | 5.04/37.00 * | 215/137 |
| 1% loss, seed 2 | 3.14/16.58 | 182/188 | 2.35/6.80 | 3/2 |
| 1% loss, seed 3 | 3.22/14.63 | 6/6 | 3.48/6.30 | 12/17 |

Right-eye waits are 0.2 to 0.8 ms shorter than the left, as the right eye is encoded second. In the runs without a mark, the wait p99 was 7.6 to 35.0 ms before and 5.6 to 17.6 ms after, 5.6 to 7.7 ms in five of the six. That is three runs per profile on a contended machine, with one marked run on each side, so the lower p99 was seen in these runs and is not established. In the five pairs where neither run is marked, the p50 changed by -0.8 to +0.3 ms. Superseded frames were 1 to 19 per eye in all unmarked runs but one on each side: 182/188 before (1% loss, seed 2) and 156/198 after (clean 1). On loopback the pipeline varies by about 1.5 ms between p50 and p99 (`commit_to_decoded` 5.1/6.6 ms clean), so a lower percentile has little to save there.

The 17 ms in the Beat Saber run is mostly not the estimate. Over the run, frames were decoded 34.8 ms (p1) to 40.9 ms (p50) before their display time, and composited 25.8 ms before it with 0.7 ms spread from p1 to p99. Decode end to composited was at least 11 ms for 99% of frames, so about 11 ms of the 17 ms is between the latch and composition, or between the earliest latch the pacer plans for and the usual one. Replaying the run's first shard to decode end times through both rules puts the pacer's share at 4.9 ms p50 with 1.0% of frames late for the 99th percentile, and 4.2 ms with 1.5% late for the new rule. The replay leaves out the network time before the first shard, which is where Wi-Fi spikes are, so it understates the old rule's wait. In a run on the Frame with the headset not worn, `xrWaitFrame` returned 34 to 41 ms before the predicted display time; the time from there to composition was not measured with the session visible.

## Not covered

- A Frame run with SteamVR rendering, and so the pacing change on Wi-Fi, where the 99th percentile was inflated.
- The cause of the Frame's startup stalls.
- Game content on the Frame, where losses hit part of a frame.
