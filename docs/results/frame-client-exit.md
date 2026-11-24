# Client crash at exit on the Steam Frame

2026-11-24. In [phase2-frame.md](phase2-frame.md) the Frame client died with SIGSEGV after printing its result in 1 of 23 runs of the current client and 3 of 13 runs of the 1.1 build. The cause was threads that still read the OpenXR clock while the process exited and SteamVR's runtime library was unloaded.

## Setup

| | |
|---|---|
| PC | `kestrel-session` built from `main` on 2026-11-24, with `hello_xr -g Vulkan2 -ff Hmd -vc Stereo`; a new session and app for each run. The fix does not change the session. |
| Frame | SteamVR/OpenXR 2.19.4 as the client logged it; client from `cargo xtask frame-build`, run inside Steam Linux Runtime 4 as `kestrel-client 10.26.0.56:9870 --openxr --frames 900`, with audio, connected directly |
| Builds | before: `64ba270`; after: `c9a9c3d`. Both copied to the Frame as `kestrel-client` in separate directories, so SteamVR gave both 2160x2160 at 90 Hz ([frame.md](../frame.md#steamvr-settings-per-binary-name)) |

Nobody wore the headset, so the OpenXR session stayed `SYNCHRONIZED` and nothing was drawn. A run took about 10.5 s from start to exit. Other runs on the same Frame and PC were interleaved with these. In the runs counted below, the 1-minute load average at the start of a run was 0.06 to 6.02 on the PC (16 threads) and 0.47 to 2.22 on the Frame.

## Where it faulted

`coredumpctl` dumps are not readable as `steamos`, and the kernel pipes core dumps to `steamos_log_submitter`, so `ulimit -c` cannot redirect them. SLR4 has no `gdb`, and the host's `gdb` cannot attach to a process it did not start, since `kernel.yama.ptrace_scope` is 1. A temporary build of the client with line tables installed a `SIGSEGV` handler that printed the faulting thread, its registers and every thread's state, and printed markers when `main` returned and when the last `atexit` handler ran.

One of 7 runs of that build crashed. Its report:

- The faulting thread was `kestrel-client-udp`, the transport's datagram receiver, 5 ms after `main` returned and right after the last `atexit` handler ran.
- `si_code` was `SEGV_MAPERR` and the program counter equalled the fault address: the thread had called an address where nothing was mapped.
- The return address resolves to the closure of `Headset::clock`, at the indirect call in `openxr` 0.22 `Instance::now` (`instance.rs:561`), which calls `xrConvertTimespecTimeToTimeKHR`. The receiver reads the clock for every datagram it receives.
- When exit started, 10 threads were running: the main thread, a `TracingMuxer` thread that the client does not create, the audio output's PipeWire loop `kestrel-audio-out` with PipeWire's `module-rt` and `data-loop.0`, `kestrel-audio-in`, the transport's `kestrel-client-control` and `kestrel-client-udp`, and the control connection's reader and writer.

The process finished exiting while the handler ran, so the report has no memory map. A second build also printed the runtime's mappings. In a run that did not crash, `vrclient.so` (SteamVR's OpenXR runtime) and `libopenxr_loader.so.1.1.47` were mapped when `main` returned, and `vrclient.so` was gone after the `atexit` handlers. No single run showed both the fault and the mappings, so that the fault address lay in `vrclient.so`'s former mapping is an inference.

These threads outlived `main` for three reasons:

- `kestrel_transport::Client` stopped its threads on drop without waiting for them.
- `AudioLink` held the transport, and the audio thread held the `AudioLink` until its packet channel closed, which happened only when the transport stopped. Neither stopped before the process exited, and the session logged `control link lost` instead of a close from the headset.
- The audio thread was detached. It also converts play times with the clock.

Each copy of the clock holds a reference to the OpenXR instance, so `xrDestroyInstance` was never called. The 1.1 build at `bc58f52` has the same detached audio thread and the same transport drop.

## Fix

- `kestrel_transport::Client` waits for its threads on drop, up to the 2 s link timeout if the server does not answer.
- `AudioLink` holds the transport weakly, so dropping the client stops the transport and closes the audio channel.
- `Audio::play` returns a `Playing` guard that stops the audio thread and waits for it. The OpenXR mode drops it after the client and before the `Headset`.

`dropping_the_client_waits_for_a_clock_read_to_finish` (`kestrel-transport`) and `dropping_the_client_ends_its_audio_stream` (`kestrel-client`) each failed without their part of the fix, the first in 3 of 3 runs.

The fixed build with the same diagnostics ran twice. When `main` returned, only the main thread and `TracingMuxer` were left, and neither `vrclient.so` nor the loader was mapped any more. In every run of the fixed build the session logged `stream closed (Peer { reason: CloseReason(0), detail: Some("the headset ended the session") })`; in every run of the old build it logged `control link lost`. From the first log line to the `OpenXR frames` line, which follows the drop of `kestrel_client::Client`, took 10.53 and 10.59 s with the fix and 10.52 and 10.62 s without, so waiting for the threads added no delay that two runs could show.

## Crash counts

| Build | Runs | SIGSEGV (139) | Missing frames (1) | Clean (0) |
|---|---|---|---|---|
| before, `64ba270` | 70 | 2 | 47 | 21 |
| after, `c9a9c3d` | 70 | 0 | 46 | 24 |

Runs alternated between the two builds. Each run's exit status, undecoded frame count, the session's close message and the load at its start are in [frame-client-exit.json](frame-client-exit.json), with the diagnostic builds' runs. Exit status 1 means some of the first 900 frames of an eye were not decoded: 1 to 15 frames, except one run of the old build with 59. Both crashes of the old build came after the client had printed its result, one of them after a run with no missing frames. With the diagnostic builds added, the old code crashed in 3 of 81 runs and the fixed code in none of 72. On its own that difference is not significant (one-sided Fisher's exact test, p = 0.15). The threads and mappings left at exit with the fix, in the previous section, are the stronger evidence.

## Not covered

- The 1.1 build was not rerun. Its higher crash count in [phase2-frame.md](phase2-frame.md) (3 of 13) is not explained beyond having the same cause available.
- `TracingMuxer` still runs at exit. Which library starts it was not checked.
- Runs were 10 s long; the 60 s runs of phase 2 were not repeated.
