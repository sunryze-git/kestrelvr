# Phase 1 pacing results

`hello_xr` rendering to `kestrel-session`, streamed to `kestrel-client --headless --motion --frames 2700` on the same machine through `crates/kestrel-netsim/examples/relay.rs` in both directions. Ten runs with Monado's fake pacer (`46adef9`, before) and ten with the session paced to the client's display timing (`64cf2ef` and its parents on `phase1/pacing`, after). Hardware, toolchain and stream settings are as in [phase1-loopback.md](phase1-loopback.md).

Other streaming sessions and builds shared the machine during the runs. The load average was 0.7 to 4.5 on 16 threads when the After runs started; it was not logged for the Before runs. In some 5 s windows, encode wall time rose to 10 ms and client decode to 14 ms while GPU encode time stayed at 1.45 ms, so those windows measure contention on the shared machine.

## Method

- Superseded: frames of each eye the client decoded but never presented, from `--stats-json`, out of about 2700 decoded per eye.
- Commit to present: the session's `commit_to_presented`, `submit_frame` to the client's composition. The table gives the median across a run's 5 s windows of each window's p50 and p99, leaving out the first window and windows under 80 fps, as in phase1-loopback.md.
- Display error: the client's present time minus the display time in the frame's metadata, p50 and p99 over all presented frames.
- Loss runs drop 1% of datagrams in each direction, seed 1.

## Results

| Run | Before: superseded left/right | Before: commit to present p50/p99 ms | After: superseded left/right | After: commit to present p50/p99 ms |
|---|---|---|---|---|
| Clean 1 | 3/1 | 9.41/9.42 | 14/13 | 10.34/20.01 |
| Clean 2 | 1/2 | 10.16/10.17 | 9/6 | 8.64/8.78 |
| Clean 3 | 93/89 | 8.73/14.29 | 2/1 | 8.55/8.91 |
| Clean 4 | 2/3 | 11.65/11.66 | 4/5 | 9.37/10.12 |
| Clean 5 | 2/2 | 14.23/14.24 | 5/6 | 8.62/8.89 |
| 1% loss 1 | 3/3 | 9.02/9.04 | 9/12 | 8.79/19.20 |
| 1% loss 2 | 1/2 | 9.17/9.18 | 10/9 | 8.97/13.42 |
| 1% loss 3 | 14/15 | 9.70/9.74 | 4/5 | 8.71/8.80 |
| 1% loss 4 | 2/2 | 10.03/10.08 | 5/3 | 9.05/9.57 |
| 1% loss 5 | 264/205 | 16.21/16.23 | 7/5 | 9.00/10.41 |

| | Before | After |
|---|---|---|
| Superseded, clean, all runs | 101/97 of about 13 500 (0.75%/0.72%) | 34/31 of about 13 500 (0.25%/0.23%) |
| Superseded, 1% loss, all runs | 284/227 (2.1%/1.7%) | 35/34 (0.26%/0.25%) |
| Highest single run, either eye | 9.8% | 0.52% |
| Commit to present p50, range over runs | 8.73 to 16.21 ms | 8.55 to 10.34 ms |
| Display error p50 | 1.74 to 9.22 ms | 0.00 ms in every run |
| Display error p99 | 2.04 to 32.79 ms | 0.00 ms in every run |

Before, commit to present follows where the session's fixed grid happens to fall against the client's tick, and so do the superseded frames: the worst runs are the ones whose decode ends land near the tick. After, all but 4 to 42 of the about 5380 frames presented per run, both eyes together, were shown at the display time `hello_xr` rendered them for, and the rest one or two periods later. In clean run 3, which had no contention window, presented frames were decoded 0.9 ms (p1), 3.0 ms (p50) and 4.3 ms (p90) before that time.

After, the superseded frames come from two places. In the first second, before the session has measured a frame, it assumes an 8 ms pipeline, and 3 to 5 frames of both eyes together were superseded in each run. The rest fall in windows with contention, whose p99 from commit to decode end reached 33 ms. The commit to present p99 values above 13 ms in the After column come from the same windows.

## Not covered

- A headset display: the desktop client's 90 Hz timer stands in for it, and its latch is the tick.
- Runs on an idle machine.
