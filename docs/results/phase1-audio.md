# Phase 1 audio results, 2026-11-23

The audio output stream of protocol 1.1 ([audio.md](../audio.md)): in the loopback test, between `kestrel-session` and the desktop client on one PC, and from the PC to the Steam Frame over Wi-Fi.

| | |
|---|---|
| PC | Ryzen 7 7800X3D, RX 9070 XT, NixOS, PipeWire 1.6.11 with WirePlumber |
| Headset | Steam Frame, SteamOS 0.5.10, PipeWire 1.6.8; the client inside SLR4 with its libpipewire 1.4.2 |
| Network | Frame on the LAN over 5 GHz Wi-Fi, PC wired |
| Stream | Opus CELT-only, 10 ms packets, 128 kbit/s, 30 ms jitter buffer target |

Every delay below runs from the sink receiving a sample on the PC to the headset's output device playing it. It does not include the app's own audio buffering before the sink. It adds up as 10 ms of packetization (a packet's first sample waits for its last), 2.5 ms of Opus lookahead, the jitter buffer's level, the network, and the client's delay to the device as PipeWire reports it.

## Loopback test

`crates/kestrel-audio/tests/loopback.rs`, 8 s per run: a tone captured in real time in 256-sample quanta, sent by `kestrel-transport` through `kestrel-netsim` relays on 127.0.0.1, and played out by a `Playout` pulled in 256-sample quanta on its own clock. Loss applies in both directions.

| | 0% loss | 2% loss |
|---|---|---|
| Packets received of 799 | 799 | 775 |
| Concealed | 0 | 23 |
| Late, underruns, skipped | 0, 0, 0 | 0, 0, 0 |
| 10 ms windows of the 440 Hz tone that do not fit a sine within 20 dB, of 700 | 0 | 16 |
| Burst onset delay, p50 (range) | 42.7 ms (40.7 to 44.3) | 42.8 ms (40.8 to 44.4) |
| Delay from the playback reports, p50 | 42.4 ms | 42.4 ms |

The onsets and the playback reports agree within 0.4 ms, so the reports the client sends measure the delay the audio has.

## Session and desktop client

`kestrel-session` on 127.0.0.1 with its sink, `kestrel-client --headless --audio-output kvr.record` playing into the `record` example's silent sink, and `pw-play --target kestrelvr.headset` playing a 440 Hz tone for 22 s of the 5-minute run. No OpenXR app ran, so only audio was streamed.

- The sink appeared as "KestrelVR headset" at volume 1.00 and was gone after the session stopped. WirePlumber's default output did not change while it existed.
- The recorder received the tone at an RMS of 0.0157 and a peak of 0.0223. The same file played straight into the recorder gave 0.0156 and 0.0221.
- The client concealed no packet and had no underrun. Its buffer level rose from 23.5 ms to 29.9 ms over the first 40 s as the rate correction settled, and stayed within 0.1 ms of 30 ms after that.
- The session's `audio_latency` was 50.5 ms once steady: 30 ms of buffer, 8.0 ms of output delay reported for the recorder's graph, and 12.5 ms of packetization and lookahead.

## Steam Frame

`kestrel-session` on the PC with `hello_xr` rendering, the Frame client running `--headless` inside SLR4 for 140 s with the default 30 ms buffer, and a quiet 440 Hz tone played into the sink. The headset was not worn; the headless client opens no OpenXR session.

The Frame's PipeWire graph halfway through the run (`pw-dump` and `pw-top -b` as `steamos`):

| Node | Class | State | Quantum, rate |
|---|---|---|---|
| `kestrel-client`, application `KestrelVR` | `Stream/Output/Audio`, role `Game` | running | 256 requested, 48 kHz |
| `kestrel-client.810.spatialize_filter_chain.capture` and `.playback` | SteamOS's filter chain for the stream | running | |
| `alsa_output.platform-sound.HiFi__Speaker__sink` | the speakers, driving the graph | running | 480, 48 kHz |

The client's stream links into a spatializer filter chain SteamOS put in front of it, which plays to the speakers through `alsa_loopback_device.stereo.alsa_output.platform-sound.HiFi__Speaker__sink`.

| | |
|---|---|
| Packets received | 13,015 |
| Concealed | 8, in 5 underruns; the 8 packets came later and were dropped as late |
| Buffer level | 29.0 to 30.1 ms after the first 25 s |
| Rate correction once settled | -100 to +10 ppm |
| Output delay reported by PipeWire | 31.3 ms |
| `audio_latency`, p50 per 5 s window | 76.8 ms median, 72.3 to 79.1 ms over 26 windows |
| Video in the same run | 90 fps, `commit_to_presented` p50 10.7 to 13.4 ms per 5 s window |

The 31.3 ms output delay is the Frame's own path through SteamOS's filter chains to the speaker; the jitter buffer adds 30 ms and packetization and lookahead 12.5 ms. In the two 5 s windows where video showed a Wi-Fi stall (`commit_to_presented` p99 of 38 and 42 ms), audio latency was 78.9 and 76.1 ms.

After the audio callbacks were made free of allocation and blocking, a 115 s run on the same setup (clean CMake build, `cargo xtask frame-build`, the client headless inside SLR4, tone played for two stretches) received 11,514 packets, concealed 4 in 4 underruns (all dropped as late), held the buffer at 30.0 to 32.3 ms with the rate between -1 and +231 ppm, and reported the same 31.3 ms output delay. `audio_latency` was 77.3 ms median over 24 windows, 71.4 to 90.0 ms. Video ran at 90 fps for the last minute only: `hello_xr` was started late.

An earlier build kept a concealed packet's turn for it when the buffer ran dry, so each stall raised the delay by the stall's length. In that run the delay went from 76 ms to 104 ms after a stall and took 25 s to return. The current build drops packets that come after their turn instead.

## Not measured

- The delay inside apps and inside SteamVR on the Frame, and what the player hears in the headset; the headset was not worn.
- Audio quality beyond the tone checks. Opus at 128 kbit/s was not listened to with game audio.
- Runs longer than 5 minutes, and drift over a long session.
