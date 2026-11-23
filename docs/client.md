# Client

The client is split as [architecture.md](architecture.md) section 7 describes. `kestrel-client` is the platform-independent core. `kestrel-client-linux` builds the `kestrel-client` binary, which shows the stream in a desktop window or runs headless for CI. `kestrel-test-server` streams without Monado or an OpenXR app: it encodes moving test content with `kestrel-encode` and sends it with `kestrel-transport`. The client works the same against `kestrel-session` ([session.md](session.md)).

## Usage

Run inside the dev shell, in release builds for timing work:

```sh
cargo run --release -p kestrel-test-server -- --listen 127.0.0.1:9870
cargo run --release -p kestrel-client-linux -- 127.0.0.1:9870 --motion
```

`kestrel-client <HOST:PORT> [flags]`:

| Flag | Effect |
|---|---|
| `--headless` | No window. Prints a summary line every second, with the reassembly counts of that second as left/right pairs. |
| `--frames N` | With `--headless`: exit after the first N frames of each eye. The exit status is nonzero if any of them was not decoded. Gives up after 10 s without frames. |
| `--snapshot DIR` | With `--frames`: save the last decoded image of each eye as `left.ppm` and `right.ppm` in `DIR`. |
| `--stats-json FILE` | One JSON object per frame and eye (JSON Lines): outcome, keyframe flag, the server's display time and the client stage times, all as `XrTime` nanoseconds. Readers must skip lines without an `"eye"` key. Every second and at exit, one such line holds the reassembly counts so far: `{"reassembly":{"left":{"complete":…,"lost":…,"recovered":…},"right":{…}}}`. |
| `--motion` | Turn the head 0.35 rad to each side over 8 s instead of holding it still. |
| `--press-buttons` | Press, for the first half of each second in turn: left grip, right grip, left trigger, right trigger, X, Y, A, B. |
| `--udp-port PORT` | Bind this local UDP port instead of a free one. |
| `--advertise-udp-port PORT` | Name this UDP port to the server, for port forwarding or relays. |

In the window, dragging with the left mouse button turns the head, on top of `--motion`. The client keeps reconnecting until it is stopped.

The client sends a left and a right controller with the buttons of the Oculus Touch profile. Each follows the head: the grip sits 0.2 m to the side, 0.45 m below and 0.35 m in front of the eyes, the aim 5 cm in front of the grip, and both face where the head faces. In the window, these keys hold controls, in addition to `--press-buttons`:

| Keys | Control |
|---|---|
| Q, E | left trigger, left grip |
| U, O | right trigger, right grip |
| X, Y | X and Y on the left controller |
| A, B | A and B on the right controller |
| M | left menu button |
| T, F, G, H | left thumbstick up, left, down, right |
| Arrow keys | right thumbstick |

A held trigger or grip reads 1.0. Holding a button or the trigger also sets its touch bit, and moving a thumbstick sets the thumbstick touch bit. The log says which controls are held whenever that changes, and names each vibration the server starts or stops.

`kestrel-test-server` takes `--listen` (default `0.0.0.0:9870`), `--size` (default `1832x1920`), `--refresh` in Hz (90), `--bitrate` in Mbit/s per eye (30) and `--corrupt-frame INDEX`, which sends that left-eye frame cut to 8 bytes. The content scrolls on its own and moves with the head pose the client sends. The left eye is tinted warm and the right eye cool.

## Core loop

`kestrel_client::Client` owns a `kestrel_transport::Client` and one decoder thread per eye. The platform supplies two traits:

- `FrameSink`: `wait_frame` blocks until the next frame and returns its predicted display time, like `xrWaitFrame`. `present` composes and submits both eyes and returns when composition finished. `set_refresh_rate` passes on the session's refresh rate.
- `PoseSource`: `sample(time)` appends head pose, and controller records where the source has them, located at `time`. `haptics` receives each haptics record from the server.

`Client::run_frame` is one iteration of the render loop, in the order an OpenXR loop needs:

1. Apply transport events. `Connected` restarts both decoders with the session's codec, since each eye restarts at a keyframe. After a resume with the same codec and working decoders they keep running instead: the transport passes on the resumed stream's keyframe as soon as it arrives, often before the render loop sees the event, and restarted decoders would not get it. `LinkLost` sets the state to `Reconnecting`; the transport reconnects and resumes in the background. `Closed` stops the decoders and makes this and every later call return `Error::Closed`. A `Haptics` event goes to `PoseSource::haptics`.
2. `wait_frame`.
3. Take the newest decoded frame of each eye. An eye with nothing new shows its previous frame, which stays alive until a newer frame of that eye has been presented, so a GPU sink can keep sampling it.
4. `present`, then send each new frame's stage times with `send_frame_times`: first shard received, reassembled, decode start and end, composited, and the predicted display time.
5. Sample the pose at the predicted display time and send it. Controller pose and controller input records go only to a session whose tracking set has their bit ([protocol.md](protocol.md) section 4.5).

Each decoder thread reads reassembled frames from the transport, decodes them and leaves the newest in a slot for the render loop. On `DecodeError::NeedKeyframe` it sends `IdrRequest` for that frame. The decoder then drops frames until a keyframe arrives. A new decoder whose first frame is not a keyframe sends `IdrRequest` as well, because the keyframe went to the decoder it replaced, as after a codec change. A decoded frame that is replaced in the slot before a present counts as superseded, and its times are sent with composition left empty.

Every frame index of each eye gets one `FrameRecord`, which the application takes with `take_records`. The outcome is `presented`, `superseded`, `undecodable`, `skipped` (dropped by the decoder while waiting for a keyframe) or `lost` (a gap in frame indexes: the transport could not reassemble the frame, or the server dropped it while the link was down). `Stats` sums records into a `Summary`: presented frames per second averaged over both eyes (an eye that shows nothing halves it), mean decode time, mean latency and the number of missing frames.

`Client::reassembly_stats` returns the transport's counts per eye since the client started: frames rebuilt from data shards alone (`complete`), frames rebuilt with at least one block recovered from parity (`recovered`), and frames never rebuilt (`lost`: still incomplete at the 100 ms frame deadline, overtaken by a newer frame that completed first, or not a single shard received). A frame counts when it is rebuilt, even if the transport then drops it while the eye waits for a keyframe.

Latency is the display time of the presentation minus the display time the server put in the frame metadata. The test server stamps frames with the time it captured them, so with it this is capture to display. A server that predicts the display time ahead of capture lowers the number, to the prediction error in the ideal case.

## Desktop window

winit runs the event loop on the main thread. The render loop runs on its own thread and draws with softbuffer. The window shows the two eyes side by side, scaled to fit, above a status bar with the connection state, the server address, frames per second, mean decode time, latency and missing frames over the last second. Without frames, the middle of the window says what the client is doing: connecting, waiting for the first keyframe, reconnecting after a lost link, or why it stopped.

NV12 to RGB conversion runs on the CPU (BT.709 full range, the colour space `kestrel-encode` signals). Each window pixel averages a 2x2 luma block at its source position, so the cost follows the window size, and the work is split over up to 8 threads. Release build, Ryzen 7 7800X3D, one 1832x1920 eye:

| Shown at | Median | p95 |
|---|---|---|
| 636x666 (1280x720 window) | 0.32 ms | 0.44 ms |
| 956x1001 | 0.53 ms | 0.56 ms |
| 1832x1920, unscaled | 1.53 ms | 1.59 ms |

Both eyes at full size take about 3 ms of the 11.1 ms frame at 90 Hz, so a GPU path is not needed for a development tool. In an 8 s run of the window against the test server at 1832x1920 and 90 Hz, it presented 90 frames per second per eye. Converting, drawing and presenting took 0.97 ms median and 2.4 ms at most.

The desktop sinks have no display timing. They pace at the session's refresh rate with a timer, and the predicted display time is the tick time.

Server and client keep their 90 Hz schedules on the same monotonic clock, so the phase between frame arrival and the client's tick stays fixed for a whole run. In six 30 s headless runs against `kestrel-session` through the netsim relay, every client tick was within 0.3 ms of one 11.111 ms grid. A frame is superseded when its decode ends just after a tick and the next frame's decode ends before the following one. On RADV both eyes share one encode queue, so in each frame the eye encoded second arrives 1.4 to 1.8 ms after the other. When the phase puts decode end close to the tick, the later eye's frames miss it. Superseded frames were 4 to 12% of decoded frames in three runs without loss and 5 to 21% in three runs with 1% loss. The share followed the phase: the 21% run had the latest arrivals, and one run with loss had fewer superseded frames than one without. Keeping frames clear of the headset's refresh needs the display timing feedback that session.md lists as not done, not a change to the client's pacing.

Headless against the test server on loopback, release build: 90 presented frames per eye per second, decode 3.7 ms mean (software HEVC, libavcodec), latency 15 ms mean, and 12.5 ms from the first shard to display, most of which is waiting for the next 90 Hz tick.

## Tests

- `crates/kestrel-client/tests/loopback.rs` runs the core against a `kestrel-transport` server with a stand-in decoder: frame times and poses reach the server, controller records reach it only when its tracking set has their bit, haptics reach the pose source, a decoder error sends an `IdrRequest` and decoding resumes at the next keyframe, and the session resumes after the TCP connection is cut, also when the decoders take the resumed stream's keyframe before the render loop handles the resume. Decoders restarted for a codec change after the new keyframe has passed ask for another. These run with plain `cargo test`.
- `crates/kestrel-client-linux/tests/loopback.rs` runs the `kestrel-client` binary headless against `kestrel-test-server` through `kestrel-netsim` relays. They need a GPU with Vulkan Video H.265 encode, so they are ignored by default:

  ```sh
  nix develop --command cargo nextest run -p kestrel-client-linux --run-ignored only --test-threads 1
  ```

  At 0% loss every one of 450 frames per eye is decoded, at least 75% are presented (server and client tick on separate 90 Hz timers, so when their phases nearly match about one frame in ten is superseded), every presented frame has all stage times, and no frame is counted as recovered or lost in reassembly. At 2% loss in both directions at least 95% are decoded, parity rebuilds at least 10 frames per eye, keyframe requests are answered, and the stream is decoding at the end. With `--corrupt-frame 100` the left eye reports frame 100 as undecodable, the server receives `IdrRequest` for frame 100, and the next frame is a keyframe the client decodes; the client exits nonzero and names the missing frame.

`kestrel-decode` is built with `opt-level = 3` in dev builds. Unoptimized, its NV12 copy made decoding take 26 ms per frame at 1832x1920, so a debug client fell behind and the transport dropped frames it did not take in time.

## Not done

- OpenXR sink and pose source, and the Android and Frame binaries.
- The desktop shows no vibration; it only logs it.
- `SettingsRequest` from the client.
- Zero-copy GPU presentation of dmabuf and `AHardwareBuffer` frames; the window shows only CPU frames.
- libavcodec does not flag every corrupt frame. Slice data overwritten with garbage decoded without an error in RADV streams, so the test server cuts the frame short instead. A corrupt frame that decodes is shown as is.
