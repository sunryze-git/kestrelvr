# Audio

`kestrel-audio` carries what the PC plays to the headset ([architecture.md](architecture.md) section 10): Opus packets of 10 ms at 48 kHz in two channels on the audio output stream ([protocol.md](protocol.md) section 5.4). `kestrel-session` captures and sends it ([session.md](session.md#audio)) and `kestrel-client` plays it ([client.md](client.md#audio)). The microphone is not done. Measurements are in [results/phase1-audio.md](results/phase1-audio.md).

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

The `pipewire` feature adds both devices, through `pipewire` 0.10 (MIT), which generates bindings to libpipewire 0.3 with bindgen at build time and links it dynamically. Each device runs a PipeWire main loop on its own thread; samples move on PipeWire's data thread. Both ask the graph for a 256-sample quantum (`node.latency = 256/48000`) and use 48 kHz stereo `f32`; PipeWire converts what the graph runs at.

- `VirtualSink` is a PipeWire stream with the `Audio/Sink` media class: apps see a sink, and the stream's process callback receives what they play, with the graph cycle time. The callback copies samples into a buffer kept for it and may not block, allocate or log. The sink belongs to the process's PipeWire connection, so PipeWire removes it when the process exits, also after `SIGKILL` (checked with the `record` example).
- `Playback` is a `Stream/Output/Audio` stream with media role `Game`, linked to the default output or to the node named by `target`. The play time of a buffer is the cycle time plus PipeWire's delay to the device and what the stream's resampler holds.

The sink does not become the default output. WirePlumber stores the default the user chooses; changing it while streaming would need it restored afterwards, also after a crash of the session, which a process cannot guarantee.

## Tests

- `tests/allocation.rs` counts allocations around `Playout::pull` through losses, a dry buffer and a restart.
- Unit tests cover packet timing, the resampler's accuracy, concealment, late packets, buffer restarts, clock drift of ±300 ppm and bursty arrival.
- `tests/loopback.rs` sends a tone captured in real time from a `kestrel-transport` server to a `Playout` through `kestrel-netsim` relays, for 8 s at 0% and at 2% loss in both directions. The left channel is a steady 440 Hz tone, checked for gaps in each 10 ms window; the right channel is a 1 kHz burst every 500 ms whose onsets give the delay from capture to playback. The test also checks that the client's playback reports give the same delay. These need no device and run with the workspace tests.
- `tests/pipewire.rs` plays a tone through `Playback` into a `VirtualSink` on the running PipeWire daemon, so it makes no sound. It needs PipeWire with a session manager and is ignored by default:

  ```sh
  nix develop --command cargo nextest run -p kestrel-audio --features pipewire --run-ignored only
  ```

`examples/record.rs` creates a silent sink and prints the level of what is played into it every second, for checking a client's output without speakers:

```sh
nix develop --command cargo run --release -p kestrel-audio --features pipewire --example record -- kvr.record 30
nix develop --command target/release/kestrel-client 127.0.0.1:9770 --headless --audio-output kvr.record
```
