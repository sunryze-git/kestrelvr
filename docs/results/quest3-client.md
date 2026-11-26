# Quest 3 client results

These are the runs of `kestrel-client-android` on a Quest 3 with runtime "Oculus" 207.297.0. The APK was a debug build from `cargo xtask android-build`. The plan and the client's design are in [quest.md](../quest.md).

## Lobby

On 2026-11-26 the APK started the OpenXR session and went from `IDLE` through `READY`, `SYNCHRONIZED` and `VISIBLE` to `FOCUSED`. The headset reported:

- system "Meta Quest 3", vendor id 0x2833
- the eye size base 1680x1760, the runtime's recommendation
- refresh rates of 72, 80, 90 and 120 Hz
- the blend modes `OPAQUE` and `ALPHA_BLEND`

The lobby's 1280x800 panel showed its empty state over passthrough, and the controllers pointed at it and moved through its pages. The runtime started the display at 90 Hz and switched it to 72 Hz about 60 ms after the session was focused. The client made no request, since a fresh install has no saved rate.

The first two starts ended in `android_main` before the session started:

- `ClientKeys::open` refused the app's data directory, which Android creates with mode 0771. The client now keeps its files in `config/` inside it.
- SELinux denied `link(2)` on the new key file (`avc: denied { link } ... tclass=file`). The key store now creates a key under a `flock` and renames it into place ([security.md](../security.md)).

## First stream

Also on 2026-11-26, the client streamed from `kestrel-test-server --size 1680x1760 --refresh 90 --udp-port 9870 --pair` on the PC, over Wi-Fi on the same subnet. The address was entered with Add Manually.

- Pairing with the code the lobby showed worked, and the session started with H.265 at 1680x1760, 90 Hz and 30 Mbit/s per eye.
- The client set the display to 90 Hz from the session's settings, and the runtime switched from 72 Hz to 90 Hz.
- Each eye opened `c2.qti.hevc.decoder.low_latency` at 1680x1760. MediaCodec reported color standard 1 (BT.709), range 1 (full) and transfer 2 for its output.
- The renderer sampled the hardware buffers with external format 506 (0x1fa).
- AAudio opened the output stream in shared mode with low latency, with bursts of 192 frames and a 1536-frame buffer. The client played audio 30 ms behind the stream.
- The headset showed the moving test content, tinted warm in the left eye and cool in the right as the test server draws it.
- At start-up the headset asked for the microphone permission over the immersive session, and the user allowed it.

A later session of 23.6 s sent 2127 frames per eye, 90 per second, with 3 keyframes. The left eye asked for one keyframe after frame 0. The server received 2113 head poses and 3794 controller poses.

With `--vibrate`, the test server sent its repeating pattern: 200 ms on the left at 160 Hz, 200 ms on the right, the left for the shortest time, then the right for 1 s and a stop after 300 ms. The controllers vibrated during the stream.

Not checked in these runs:

- latency and the client's frame timing
- hearing the audio
- the microphone's audio reaching the PC

## Session with `hello_xr`

Also on 2026-11-26, `kestrel-server` on the PC (RX 7800 XT, RADV) with `advertise` on and `udp-port` 9870 started `kestrel-session` when the headset connected. The lobby listed the PC under the name the daemon advertised. The headset paired through `kestrel pair` and connected from that list.

- The session streamed 1680x1760 per eye at 72 Hz. The headset named 72 Hz in Hello, which the runtime had chosen, since the client had no saved rate.
- `hello_xr` saw the system "Meta Quest 3" with vendor id 10291 (0x2833) and the `OPAQUE` blend mode. It bound its grab, pose, menu and haptic actions to the Oculus Touch controllers.
- The picture looked right in the headset. The client sends the Quest's fields of view and IPD in Hello fields 11 and 12. The session's log does not show which values it used.
- Audio played on the PC's "KestrelVR headset" sink was heard in the headset.

The session's telemetry over 5 s windows, from the second window on, in ms at p50/p99:

| Stage | p50 | p99 |
|---|---|---|
| Encode, left eye | 3.98 to 4.02 | 6.40 to 7.23 |
| Encode, right eye | 6.03 to 6.05 | 6.44 to 7.23 |
| Commit to received | 6.82 to 7.52 | 8.94 to 10.57 |
| Decode | 3.62 to 4.26 | 4.78 to 5.22 |
| Commit to decoded | 10.32 to 11.90 | 12.59 to 14.85 |
| Commit to presented | 14.83 to 16.81 | 16.21 to 19.24 |

The stream ran at 71.9 to 72.2 fps with no loss and parity at 0.11. `hello_xr` needed 0.7 to 22 Mbit/s of the 50 Mbit/s each encoder was given. The first window, which held the session's start, ran at 63.7 fps.

Not checked in this run:

- the microphone's audio reaching the PC
- a stream at 90 or 120 Hz from the session
- a game
