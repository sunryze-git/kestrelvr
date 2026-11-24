# Phase 2: reference-frame recovery on the loopback harness

This file compares reference-frame recovery (protocol 1.2) with the keyframe recovery of [phase2-baseline.md](phase2-baseline.md), on the same harness, profiles and stream. Measured on 2026-11-24.

## Recovery

When a frame is lost, the client sends `RecoveryRequest` with the last frame it passed to its decoder ([protocol.md](../protocol.md) section 4.11). The session's encoder answers with a P frame that references that frame, if it still holds it, and with an IDR picture otherwise. The encoder holds the reconstructed pictures of the last 15 frames ([encode.md](../encode.md)). The client passes a frame to its decoder only if the frame it references is the last one it passed there ([client.md](../client.md)), so no picture with errors from a missing reference is shown, and a 1.2 client sends a request for every lost frame. A 1.1 client asked for a keyframe once and repeated the request only after 100 ms. Intra refresh is not used ([encode.md](../encode.md#not-implemented)).

## Measure and setup

The measure is the baseline's: the share of display refreshes of both eyes that were visibly corrupted. A refresh is corrupted when it is frozen: it shows the eye's previous frame again, or nothing. The baseline's second kind, a refresh that shows a frame decoded from a broken reference chain, cannot occur any more, since the client does not decode such a frame. It was 0 in every baseline run as well.

The harness, profiles and stream are those of the baseline: `kestrel-session` with `hello_xr` at 2160x2160 per eye, 90 Hz, 50 Mbit/s per eye, 10% parity, encrypted, three 60 s runs per profile with seeds 1 to 3, with `hello_xr`'s own frames (natural) and with frames padded to 69,444 bytes (padded). Commit `9bd63d0`; the machine, kernel, Mesa and toolchain are as in the baseline. The machine was quieter than for the baseline: the load average at the start of each run was 2.2 to 4.1, and no run had a 5 s session window under 80 fps or a client decode time above 4.9 ms averaged over one second, so none counts as contended by the baseline's rule.

The baseline runs of `loss-1-bursts` were contended or ran at a load average of up to 14.7. To compare on the same day and machine state, `loss-1-bursts` was measured again with the baseline's code, from an archive of commit `bc58f52` built with the same tools. Those runs are the "keyframe, again" rows below. None of them counts as contended, and their load average at the start was 3.5 to 14.7, the highest right after the build.

## Results

Means over three runs, with the least and greatest run for the corrupted share. Counts add both eyes over 60 s, 10,800 refreshes. Missing frames are frames the client did not show and did not decode: lost in reassembly, or dropped because the frame they reference was lost. Keyframes include the first frame of each eye.

### Natural frames

| Profile | Recovery | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Keyframes | Recovery frames | Requests | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|---|
| `clean` | keyframe | 0.29 (0.25 to 0.32) | 31.0 | 0 | 0 | 2 | | 0 | 8.16/10.08 |
| | reference | 0.24 (0.18 to 0.29) | 25.7 | 0 | 0 | 2 | 0 | 0 | 8.14/9.94 |
| `loss-1` | keyframe | 0.56 (0.45 to 0.65) | 61.0 | 28.0 | 24.0 | 26.0 | | 24.0 | 8.27/10.29 |
| | reference | 0.51 (0.44 to 0.55) | 54.7 | 28.7 | 21.3 | 2 | 21.3 | 21.3 | 8.08/9.86 |
| `loss-1-bursts` | keyframe | 4.03 (2.75 to 5.95) | 442.7 | 272.7 | 183.3 | 138.7 | | 139.3 | 8.66/14.90 |
| | keyframe, again | 3.00 (2.70 to 3.49) | 323.7 | 275.0 | 183.0 | 138.0 | | 139.7 | 8.28/10.10 |
| | reference | 2.40 (2.14 to 2.66) | 258.7 | 240.0 | 178.7 | 2 | 137.0 | 138.7 | 8.14/10.01 |
| `bottleneck` | keyframe | 0.31 (0.28 to 0.35) | 33.7 | 0 | 0 | 2 | | 0 | 11.15/13.70 |
| | reference | 0.23 (0.19 to 0.26) | 24.7 | 0 | 0 | 2 | 0 | 0 | 10.70/12.71 |

### Padded frames

| Profile | Recovery | Corrupted, % | Frozen | Missing frames | Lost in reassembly | Keyframes | Recovery frames | Requests | Commit to decoded p50/p99, ms |
|---|---|---|---|---|---|---|---|---|---|
| `clean` | keyframe | 0.31 (0.30 to 0.33) | 33.3 | 0 | 0 | 2 | | 0 | 9.39/11.75 |
| | reference | 0.22 (0.15 to 0.27) | 24.0 | 0 | 0 | 2 | 0 | 0 | 8.88/10.81 |
| `loss-1` | keyframe | not established | | 0 | 0 | 2 | | 0 | 9.51/12.20 |
| | reference | 0.21 (0.19 to 0.22) | 22.3 | 0 | 0 | 2 | 0 | 0 | 8.89/10.72 |
| `loss-1-bursts` | keyframe | 6.89 (5.35 to 9.02) | 753.0 | 587.3 | 427.0 | 406.0 | | 418.0 | 9.23/11.63 |
| | keyframe, again | 5.94 (5.41 to 6.46) | 641.7 | 580.7 | 427.0 | 407.3 | | 418.7 | 9.01/11.07 |
| | reference | 4.62 (4.23 to 4.84) | 499.0 | 473.0 | 427.0 | 2 | 405.3 | 421.7 | 8.89/10.73 |
| `bottleneck` | keyframe | 77.34 (76.06 to 78.71) | 8383.3 | 8361.3 | 5284.3 | 1050.0 | | 1521.0 | 20.99/26.42 |
| | reference | 78.69 (77.96 to 79.59) | 8519.3 | 8512.7 | 5392.0 | 41.7 | 880.7 | 3925.7 | 19.49/21.61 |

Every run is in [phase2-recovery-natural.json](phase2-recovery-natural.json), [phase2-recovery-padded.json](phase2-recovery-padded.json), and for the repeated baseline in [phase2-baseline-bursts-rerun-natural.json](phase2-baseline-bursts-rerun-natural.json) and [phase2-baseline-bursts-rerun-padded.json](phase2-baseline-bursts-rerun-padded.json). The archive had no git history, so the `commit` field of the last two was filled in by hand. The padded baseline files name `5287454-dirty`: the tree had uncommitted documentation edits ([phase2-baseline.md](phase2-baseline.md)), and the commit that followed, `bc58f52`, changed only files under `docs`.

## Observations

- On `loss-1-bursts`, the exit criterion's profile, corrupted refreshes fell from 3.00 to 2.40% with natural frames and from 5.94 to 4.62% with padded frames, against the baseline measured again on the same day. Each seed was lower with reference recovery: 2.66, 2.14 and 2.39% against 3.49, 2.70 and 2.81% (natural), and 4.79, 4.84 and 4.23% against 5.95, 6.46 and 5.41% (padded). The same seed drops the same datagrams by position in the stream; with padded frames the drop counts matched exactly (13,843, 14,071 and 13,246).
- Reassembly lost as many frames with either scheme, 183 and 179 natural, 427 and 427 padded. What changed is the frames lost after them: missing frames less those lost in reassembly fell from 92 to 61 (natural) and from 154 to 46 (padded). Two changes contribute and the runs do not separate them: the answer is a P frame instead of a keyframe, and the client sends a request for every lost frame, where the 1.1 client waited 100 ms before asking again when the keyframe was lost too.
- Frozen refreshes beyond the missing frames, refreshes at which a frame that was decoded came too late, fell as well: from 49 to 19 (natural) and from 61 to 26 (padded). Frame sizes on the wire were not recorded, so whether larger keyframes arrived later is not shown.
- Keyframes after the first: none on `loss-1` and `loss-1-bursts`. Every request there was answered with a recovery frame, or was ignored as answered already or answered together with another request before the same frame: requests exceed recovery frames by 1.7 (natural) and 16.4 (padded) per run.
- No frame was undecodable and none was held back by the client's decoder thread. libavcodec decoded every recovery frame without flagging an error.
- On `loss-1` with natural frames the two schemes overlap (0.44 to 0.55% against 0.45 to 0.65%). A frame lost in reassembly cost about 1.2 to 1.3 missing frames with either scheme: 28.0 missing for 24.0 lost, and 28.7 for 21.3.
- Padded `loss-1` lost no frame in any run, as in the baseline: parity rebuilt about 2,400 frames per eye in each run. Neither scheme acts without a lost frame, so the two should differ here only through machine load. That is inferred, not measured: the one uncontended baseline run had 0.74% (seed 1 in [phase2-baseline-padded-loss-1-rerun.json](phase2-baseline-padded-loss-1-rerun.json)), and the contended baseline runs reached up to 19.66%.
- `bottleneck` is unchanged at 78 to 79%, as the offered load stays above the link rate. Requests rose from 1,521 to 3,926 per run, because each lost frame now gets one, and keyframes fell from 1,050 to 42. The keyframes went almost all to the right eye, which lost more frames at the full queue (3,369 to 3,481 per run against 1,911 to 2,027 for the left). In seed 1, 674 of the right eye's 2,361 requests named a reference more than 15 frames before the frame they reported lost, older than the encoder holds.
- The clean floor was 0.22 to 0.24%, lower than the baseline's 0.29 to 0.31%, with the same pacing code; the machine was quieter.

## Not covered

- The Steam Frame. Whether Iris decodes a recovery frame, whose reference is up to 15 frames back in picture order count and which follows a gap in it, and SteamVR's frame timing. Every run here decoded in software with libavcodec.
- Real Wi-Fi. Recovery requests travel on the TCP control connection, which no profile impairs; on Wi-Fi a lost TCP segment delays a request until it is retransmitted.
- The sizes of recovery frames and keyframes in `hello_xr` or game streams. The only measurement is the synthetic one in [encode.md](../encode.md): 11.7 kB for a recovery frame against 59 and 82 kB for keyframes.
- Intra refresh, which was not implemented.
- Three runs per profile and variant; the ranges are the least and greatest of the three.
