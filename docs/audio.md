# Audio

`kestrel-audio` carries what the PC plays to the headset and what the headset's microphone records to the PC ([architecture.md](architecture.md) section 10): Opus packets of 10 ms at 48 kHz in two channels on the audio output and microphone streams ([protocol.md](protocol.md) section 5.4). Both streams use the same packetizer and jitter buffer. For audio output, `kestrel-session` captures and sends ([session.md](session.md#audio)) and `kestrel-client` plays ([client.md](client.md#audio)); for the microphone, the roles swap. Measurements are in [results/phase1-audio.md](results/phase1-audio.md) and [results/phase3-microphone.md](results/phase3-microphone.md).

## Microphone

The microphone is off until the user turns it on with the `microphone` setting of `kestrel-server` (`kestrel config set microphone on`, [server.md](server.md#settings)). A headset microphone records the room, including people who are not playing, and apps on the PC can record the source without asking, so it should run only when the user asked for it. While it is off, the client does not open its input at all, so the headset shows no recording.

The setting reaches the headset as the microphone field of `Settings` ([protocol.md](protocol.md) section 4.9). `kestrel-server` passes it to a new session in `KESTREL_MICROPHONE` and to a running one over the link, and the session sends the headset a `Settings` with the new value. Turning it off stops the headset's recording when that `Settings` arrives, and the PC drops packets that arrive after it was sent. The Linux client offers the microphone in `Hello` only when started with `--microphone`; without it, the setting has no effect on that headset. Recording needs both: the headset's offer and the PC's setting.

## Opus

- Binding: `opus` 0.4 (MIT or Apache-2.0) over `opusic-sys` 0.7 (BSD-3-Clause), which builds libopus 1.6.1 from its bundled source with CMake and links it statically. Both ends therefore run the same libopus, and the Frame build needs no libopus from the Steam Linux Runtime. libopus is BSD-3-Clause.
- `Packetizer` cuts interleaved stereo `f32` samples into 480-frame packets and encodes each in the CELT-only low-delay mode (`OPUS_APPLICATION_RESTRICTED_LOWDELAY`) at 128 kbit/s. Each packet carries its sequence number, its timestamp (stream position in samples) and the capture time of its first sample. `Packetizer::skip` drops samples nobody receives, which leaves a gap in the timestamps.
- The encoder's lookahead is 120 samples, 2.5 ms: the decoded sample at timestamp `t` is the one captured at `t - 120`.

## Jitter buffer

`Playout` takes packets in arrival order (`push`) and fills the audio output's buffers (`pull`). The two run on different threads behind one mutex.

`pull` runs on the audio thread and does not allocate, log or wait. Packets wait in 512 slots of 1275 bytes allocated at creation, indexed by sequence number; a packet that finds its slot held by one more than 512 sequence numbers older replaces it and counts as skipped. The resampler's queues and the resampling filter are also built at creation. `Playback`'s callback takes the mutex with `try_lock` and plays silence for that cycle if the network thread holds it, which is only while it copies a packet into a slot.

- Playback starts once the target delay (30 ms by default) is buffered, the target behind the newest packet; older packets are dropped. Until then `pull` returns silence.
- Packets are decoded in sequence order. A missing packet whose successor has arrived is concealed with Opus loss concealment. A packet that arrives after its turn is dropped as late.
- When nothing has arrived at a packet's turn, the packet is concealed and its turn passes, so the delay stays at the target. After 3 concealed packets in a row (30 ms) playback stops and waits for the target again. Opus fades concealed audio out, so this ends in silence rather than a cut.
- A gap of more than 10 missing packets is skipped rather than concealed, and a sequence number more than 200 packets from the newest starts the buffer over, as after a server restart.

## Clock drift

The PC's and the headset's audio clocks run at slightly different rates. `Playout` filters its buffer level (decoded samples ahead of the output plus queued packets) with a 2 s time constant and reads its input at a rate proportional to the error: 0.1% faster for every 10 ms above the target, at most 0.5% (9 cents) either way. The level settles about 3 ms from the target for 300 ppm of drift. A filtered level more than 50 ms above the target drops one packet per output buffer until it is back.

The resampler interpolates with a 32-tap windowed sinc (Blackman window, cutoff 21.6 kHz). Its coefficients come from a table of 256 phases and are interpolated between neighbouring phases. A tone from 100 Hz to 10 kHz resampled at rates from 0.995 to 1.005 stays within 0.2% of its amplitude of the ideal signal. The output trails the newest input by 16 samples, 0.33 ms.

`Playout::mark` ties the sample at the read position to the time the caller says the output plays it, renewed once a second. The client sends it to the server as the audio playback report.

## PipeWire

The `pipewire` feature adds the devices, through `pipewire` 0.10 (MIT), which generates bindings to libpipewire 0.3 with bindgen at build time and links it dynamically. Each device runs a PipeWire main loop on its own thread; samples move on PipeWire's data thread. All ask the graph for a 256-sample quantum (`node.latency = 256/48000`) and use 48 kHz stereo `f32`; PipeWire converts what the graph runs at, and fills both channels from a mono microphone.

- `VirtualSink` is a PipeWire stream with the `Audio/Sink` media class: apps see a sink, and the stream's process callback receives what they play, with the graph cycle time. The callback copies samples into a buffer kept for it and may not block, allocate or log. The sink belongs to the process's PipeWire connection, so PipeWire removes it when the process exits, also after `SIGKILL` (checked with the `record` example).
- `Playback` is a `Stream/Output/Audio` stream with media role `Game`, linked to the default output or to the node named by `target`. The play time of a buffer is the cycle time plus PipeWire's delay to the device and what the stream's resampler holds.
- `VirtualSource` is a stream with the `Audio/Source` media class: apps see an input device, and the stream's process callback fills each quantum, in the session from a `Playout` (`pull_from`). It sets `node.always-process`, so it runs in every graph cycle while nothing records from it and the jitter buffer behind it keeps its pace. Like the sink, it goes away with the process.
- `Capture` is a `Stream/Input/Audio` stream with media role `Communication`, linked to the default input or to the node named by `target`. The capture time of a quantum's first sample is the cycle time less PipeWire's delay from the device. With a `target`, it sets `node.dont-fallback`. Without it, WirePlumber links a stream whose target does not exist to the default input, which is a real microphone; with it, WirePlumber removes the stream.

In `kestrel-session` the sink and the source live as long as the session process, which runs while `kestrel-server` runs and outlives each headset's connection, so their nodes stay through reconnects and while no headset is connected ([session.md](session.md#audio)). In a loopback run both kept their node ids through a disconnect that outlasted the grace period and the reconnect after it. They go away when the session process ends. kestrel-server starts it again for a setting or a new display only while no OpenXR app runs ([server.md](server.md#sessions)), Other programs that use the devices then lose them.

`quantum_queue` hands quanta from the sink's and the capture's callbacks to the encoder's thread: the callback copies each quantum into one of a fixed number of buffers allocated at start, and a quantum that finds none free is dropped. The encoder notices the gap in the times and skips the same number of samples, so the timestamps keep counting time.

The sink does not become the default output. WirePlumber stores the default the user chooses; changing it while streaming would need it restored afterwards, also after a crash of the session, which a process cannot guarantee.

## AAudio

The `aaudio` feature adds the Android headset's devices in `kestrel_audio::aaudio`, through the `audio` module of `ndk` 0.9, the version the `mediacodec` decoder uses ([decode.md](decode.md#mediacodec-backend)). It builds on Android only. `Playback` and `Capture` work like the PipeWire ones: `start`, `output_delay_ns` or `input_delay_ns`, and dropping one closes its stream. They take no application name or target, and always use the default device.

- Both streams use 48 kHz `f32` samples and `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY`, and samples move in AAudio's data callback, which does not block, allocate or log. A stream that opens with another rate, format or channel count is closed and `start` fails.
- `Playback` is an output stream in two channels with usage `AAUDIO_USAGE_GAME`. It asks for an exclusive stream and opens a shared one if that fails. Its callback pulls from the `Playout` with `pull_from`.
- `Capture` is a shared input stream with the input preset `AAUDIO_INPUT_PRESET_VOICE_COMMUNICATION`, which asks Android for echo cancellation and noise suppression. Input effects do not run on exclusive streams. It asks for two channels and opens a mono stream if that fails. The callback then fills both channels from the one, so it hands on interleaved stereo like the PipeWire `Capture`.
- Delays come from `AAudioStream_getTimestamp` on `CLOCK_MONOTONIC`, which ties a frame position to the time the device played or captured it. Output delay is the time until the callback's first frame, at the stream's frames written, plays. Input delay is the time since the callback's first frame was captured. AAudio may count an input buffer as read before its callback runs, which its MMAP path is expected to do, so the stream's first callback decides whether the frames read point at the buffer's first frame or one past its last. Neither frame count is verified on the Quest. AAudio has no timestamp for a short time after a stream starts. Until it has one, the output delay is the stream's buffer size and the input delay is the length of the callback's buffer.
- Each stream belongs to a thread of its own. AAudio's error callback may not stop, close or reopen its stream, so on an error such as `AAUDIO_ERROR_DISCONNECTED` it only tells that thread, which closes the stream and opens a new one on the current default device, every 500 ms until one starts. Errors from a stream already replaced are ignored.

Recording needs the `android.permission.RECORD_AUDIO` runtime permission. The manifest lists it ([quest.md](quest.md#manifest)), and the Android client asks the user for it through JNI at start-up ([quest.md](quest.md#client-behaviour-on-the-quest)). `kestrel-audio` does not ask. `Capture::start` checks the permission with `APermissionManager_checkPermission` (libandroid, API level 31) and without it fails with `Error::MicrophonePermission`, whose message tells the user to allow the microphone when the headset asks or in the app's permissions in the headset's settings. If the check itself fails, `Capture::start` logs it and opens the stream anyway.

None of this is tested on a headset: the streams, the exclusive and mono fallbacks, reopening after a disconnect, the delays, the permission check, and whether the Quest applies the voice communication effects.

## Tests

- `tests/allocation.rs` counts allocations around `Playout::pull` through losses, a dry buffer and a restart.
- The AAudio delay arithmetic and the mono and multichannel conversion to stereo are plain functions in `src/aaudio/stream_time.rs`, tested on the host with the workspace tests.
- Unit tests cover packet timing, the resampler's accuracy, concealment, late packets, buffer restarts, clock drift of ±300 ppm and bursty arrival.
- `tests/loopback.rs` sends a tone captured in real time from a `kestrel-transport` server to a `Playout` through `kestrel-netsim` relays, for 8 s at 0% and at 2% loss in both directions. The left channel is a steady 440 Hz tone, checked for gaps in each 10 ms window; the right channel is a 1 kHz burst every 500 ms whose onsets give the delay from capture to playback. The test also checks that the client's playback reports give the same delay. These need no device and run with the workspace tests.
- `tests/microphone.rs` does the same in the other direction: the tone is captured on a `kestrel-transport` client and sent with `send_microphone`, and a `Playout` on the server's side plays it out. The client sends a capture report each second, and the test checks that the latency worked out from them and the output's marks, as `kestrel-session` works it out, matches the burst onsets. `tests/common` holds what both tests share, including the check that allows an underrun only where two packets in a row were lost.
- `tests/pipewire.rs` plays a tone through `Playback` into a `VirtualSink` on the running PipeWire daemon, records a tone from a `VirtualSource` with a `Capture`, and checks that a `Capture` of a node that does not exist records nothing. None of them makes a sound or opens a real microphone. They need PipeWire with a session manager and are ignored by default:

  ```sh
  nix develop --command cargo nextest run -p kestrel-audio --features pipewire --run-ignored only
  ```

`examples/record.rs` creates a silent sink and prints the level of what is played into it every second, for checking a client's output without speakers:

```sh
nix develop --command cargo run --release -p kestrel-audio --features pipewire --example record -- kvr.record 30
nix develop --command target/release/kestrel-client 127.0.0.1:9770 --headless --audio-output kvr.record
```

`examples/mouth.rs` measures the microphone path on one PC. It creates a source, `kvr.mouth`, that plays the test signal of the loopback tests, and records the session's microphone source. A desktop client recording the mouth closes the loop, and every 5 s the example prints the delay of each burst from the mouth to the recorder and the level of the tone:

```sh
nix develop --command cargo run --release -p kestrel-audio --features pipewire --example mouth -- 60
nix develop --command target/release/kestrel-client 127.0.0.1:9770 --headless --microphone --microphone-input kvr.mouth
kestrel config set microphone on
```
