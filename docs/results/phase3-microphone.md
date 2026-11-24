# Phase 3 microphone results, 2026-11-24

The microphone stream of protocol 1.3 ([audio.md](../audio.md#microphone)): in the loopback test, between `kestrel-session` and the desktop client on one PC with a test signal in place of a microphone, and from the Steam Frame's microphone to the PC over Wi-Fi.

| | |
|---|---|
| PC | Ryzen 7 7800X3D, RX 9070 XT, NixOS, PipeWire 1.6.11 with WirePlumber 0.5.19 |
| Headset | Steam Frame, SteamOS 0.5.10, PipeWire 1.6.8; the client inside SLR4 with its libpipewire 1.4.2 |
| Network | Frame on the LAN over 5 GHz Wi-Fi, PC wired |
| Stream | Opus CELT-only, 10 ms packets in two channels, 128 kbit/s, 30 ms jitter buffer target on the PC |

Every delay below runs from the headset capturing a sample to the "KestrelVR headset microphone" source taking it into the PC's audio graph, where an app recording the source receives it in the same graph cycle. It does not include the app's own buffering. The session works it out from the client's capture reports: the capture time of a sample is the client's graph cycle time less the delay from the device that PipeWire reports, converted to the PC's clock with the clock sync.

## Loopback test

`crates/kestrel-audio/tests/microphone.rs`, 8 s per run, the reverse of the audio output test ([phase1-audio.md](phase1-audio.md)): a tone captured in real time in 256-sample quanta on a `kestrel-transport` client, sent with `send_microphone` through `kestrel-netsim` relays on 127.0.0.1, and played out by a `Playout` pulled in 256-sample quanta on its own clock. Loss applies in both directions. The test's numbers from one run of both tests:

| | 0% loss | 2% loss |
|---|---|---|
| Packets received of 800 | 800 | 787 |
| Concealed | 0 | 13 |
| Underruns | 0 | 1 |
| Late, skipped | 0, 0 | 0, 0 |
| 10 ms windows of the 440 Hz tone that do not fit a sine within 20 dB, of 700 | 0 | 15 |
| Burst onset delay, p50 (range) | 38.4 ms (36.4 to 39.9) | 38.4 ms (36.5 to 40.0) |
| Delay from the capture reports, p50 | 38.0 ms | 38.1 ms |

The capture reports agree with the onsets within 0.4 ms, as the playback reports do for audio output. In an instrumented run with the same seed, the one underrun at 2% loss came in the first second, after packets 33 and 34 were both lost: at packet 33's turn neither they nor packet 35 had arrived. The test allows an underrun only where two packets in a row were lost. The output test in the same run measured 42.7 ms at both loss rates. Where the 4 ms difference between the directions comes from was not investigated.

Five more runs of the microphone test at each loss rate gave onset delays of 38.2 to 39.9 ms p50 and passed.

## Session and desktop client

`kestrel-server` ran on a private bus with `listen` set to `127.0.0.1:19771` and started `kestrel-session` for the desktop client. `kestrel pair` paired the client, which ran `--headless --no-audio --microphone-input kvr.mouth`. The `mouth` example played the loopback test's signal, with the tone at 0.25, on the source `kvr.mouth` and recorded `kestrelvr.microphone`. `kestrel config set microphone on` and `off` turned the microphone on for 58 s.

- While the setting was off, the client opened no input: `pw-link -l` showed no link to `kestrel-client`.
- The session logged `turned the headset's microphone on` 11 ms after the daemon logged the change, and the client logged `recording` 28 ms after that. `pw-link -l` then showed `kvr.mouth` linked to `kestrel-client` and `kestrelvr.microphone` to the recorder.
- `config set microphone off` at 15:04:01.691: the session sent the change 3 ms after the daemon, and the client closed its input 6 ms later. No link to `kvr.mouth` remained.
- The client sent 500 packets per 5 s. The session's last buffer report, 53 s after the microphone turned on, counted 5,297 packets received, none concealed, late or skipped, and no underrun. The 5 s window that ended at `off` added 500 packets, 5,797 in all, with no buffer report after it.
- The recorder received the tone at an RMS of 0.1774 against 0.1768 for a 0.25 sine.
- The buffer level rose from 23.5 ms to 30.0 ms over the first 40 s as the rate correction settled, from -654 ppm to -1 or -2 ppm.
- Over the same time, the burst delay from the mouth to the recorder rose from 35.7 ms to 42.5 ms and the session's `microphone_latency` from 35.1 ms to 42.5 ms. Once settled, the two agreed within 0.1 ms: 30 ms of buffer, 10 ms of packetization and 2.5 ms of Opus lookahead, with no device delay on either side.

An earlier run of the `mouth` example, started while the session's source did not exist, recorded the PC's default input for 70 s; it kept only the level. WirePlumber links a capture stream whose target is missing to the default input. `Capture` now sets `node.dont-fallback` with a target, and `a_capture_of_a_missing_node_records_nothing` checks it. It was not checked again by running without it.

## Steam Frame

`kestrel-server` on the PC listening on `0.0.0.0:19771`, the Frame client running `--headless --no-audio` inside SLR4 with its own key directory, paired with `kestrel pair`. No app ran on the PC, so only the microphone was streamed. The headset was not worn and nobody spoke. The microphone was off for the first 11 s of the session, on for 60 s and then off.

The Frame's default input was `alsa_loopback_device.alsa_input.platform-sound.HiFi__Mic__source` ("Built-in Audio Capture", two channels), fed from the ALSA node `alsa_input.platform-sound.HiFi__Mic__source` on `hw:LPASS,1`. SteamOS also has echo cancelling and noise suppression filter chains (`echo_cancel_source`, `ns_source`); the default input is not one of them.

- While the setting was off, `pw-link -l` on the Frame showed no link to `kestrel-client`. With it on, both channels of the default input were linked to `kestrel-client`. `pw-top` showed the microphone driving the graph at a quantum of 480 at 48 kHz in `S16LE`, and the client's stream at 256 requested. After `off`, no link remained.
- The client opened the input 19 ms after the session sent the setting, and closed it 8 ms after the session sent `off`. These two times compare the Frame's clock with the PC's, which are not synchronized to the millisecond.
- The client sent 500 or 501 packets per 5 s. The PC received 5,860 in the 58 s logged, and concealed none, with no late or skipped packet and no underrun.
- PipeWire reported 31.3 ms of delay from the device to the client's stream.
- `microphone_latency` was 45.8 ms p50 in the first 5 s window, rose with the buffer level and stayed at 66.3 to 67.4 ms p50 once the buffer held 29.7 to 30.4 ms, from 29 s on. The rate correction was then between -28 and +44 ppm.
- The level was digital silence. The client logged -126.0 and -123.4 dBFS RMS in the first two 5 s windows, with peaks of -83.9 and -78.8 dBFS, -522.6 dBFS in the third, and samples of exactly 0 after that; the recorder on the PC measured an RMS of 0.0000 throughout. The Frame's ALSA mixer had the microphone decimators `VA_DEC0` and `VA_DEC1` at 0 (-99999.99 dB) at the time. So no noise floor of the microphone could be measured.

Of the 67 ms, 31.3 ms is the delay PipeWire reports for the Frame's input path, 30 ms the buffer and 2.5 ms the lookahead; the remaining 3.5 ms is the network and where packets fall in the graph cycles.

## Not measured

- A real noise floor and speech: the Frame's decimator gain was 0 during the run, and why was not found. Nothing on the Frame was reconfigured to change it.
- The delay from sound reaching the Frame's microphone to the sample: the 31.3 ms is what PipeWire reports, not an acoustic measurement.
- Runs longer than a minute, and the microphone together with video and audio output on the Frame.
