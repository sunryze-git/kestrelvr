# Client

The client is split as [architecture.md](architecture.md) section 7 describes. `kestrel-client` is the platform-independent core. `kestrel-client-linux` builds the `kestrel-client` binary, which presents the stream in a headset through OpenXR (the Steam Frame client), shows it in a desktop window, or runs headless for CI. `kestrel-client-android` is the Quest client, an APK that shows the lobby and streams through MediaCodec and AAudio ([quest.md](quest.md)). `kestrel-test-server` streams without Monado or an OpenXR app: it encodes moving test content with `kestrel-encode` and sends it with `kestrel-transport`. The client works the same against `kestrel-session` ([session.md](session.md)).

## Usage

Run inside the dev shell, in release builds for timing work:

```sh
cargo run --release -p kestrel-test-server -- --listen 127.0.0.1:9870 --pair
cargo run --release -p kestrel-client-linux -- 127.0.0.1:9870 --motion --pair
```

The first run pairs: the client prints `Pairing code: 483 920. Enter it on the PC.`, the window shows the code, and the test server asks for it on standard input. Both keep the other's key in their key store ([security.md](security.md), "Keys on disk"), and later runs leave out `--pair`. A client that has not paired with the address it was given exits with an error that names the `--pair` command. `KESTREL_CONFIG_DIR` points either program at another key directory.

`kestrel-client <SERVER> [flags]`, where `SERVER` is `HOST:PORT` or, without a colon, the name of a PC that advertises itself over mDNS (next section). With `--openxr` the server may be left out, and the headset starts in the lobby ([Lobby](#lobby)):

| Flag | Effect |
|---|---|
| `--headless` | No window. Prints a summary line every second, with that second's frozen and broken refreshes and reassembly counts as left/right pairs. |
| `--openxr` | Present in the headset through the OpenXR runtime, with head and controller tracking, and print a summary line every second like `--headless`. Without a server, show the lobby instead. Conflicts with `--headless` and `--motion`. |
| `--frames N` | With `--headless` or `--openxr` and a server: exit after the first N frames of each eye. The exit status is nonzero if any of them was not decoded. Gives up after 10 s without frames. |
| `--snapshot DIR` | With `--frames`: save the last decoded image of each eye as `left.ppm` and `right.ppm` in `DIR`. With `--openxr`, the images are read back from the swapchains of the next frame the runtime asks to render; if no frame is drawn after the request, as while the session is not visible, nothing is saved and a warning is logged. |
| `--stats-json FILE` | One JSON object per frame and eye (JSON Lines): outcome, keyframe flag, the frame it references (`reference`), `reference_broken`, the server's display time and the client stage times, all as `XrTime` nanoseconds. Readers must skip lines without an `"eye"` key. Every second and at exit, one line holds the display and reassembly counts so far: `{"display":{"left":{"frozen":…,"refreshes":…},"right":{…}},"reassembly":{"left":{"complete":…,"lost":…,"recovered":…},"right":{…}}}`. |
| `--motion` | Turn the head 0.35 rad to each side over 8 s instead of holding it still. |
| `--press-buttons` | Press, for the first half of each second in turn: left grip, right grip, left trigger, right trigger, X, Y, A, B. Conflicts with `--openxr`. |
| `--passthrough` | With `--headless` or `--openxr`: set the alpha-blend bit of `Hello`'s blend set, so a PC of protocol 1.8 sends each frame's alpha ([passthrough.md](passthrough.md)). With `--openxr` only where the runtime lists `ALPHA_BLEND`. With `--snapshot`, the headless client also saves each eye's alpha image as `left-alpha.pgm` and `right-alpha.pgm`. |
| `--gaze` | Offer eye gaze in `Hello` and send a tracked gaze that circles 0.25 rad around straight ahead every 4 s, starting to the right, so a PC of protocol 1.7 moves its foveation band with it. `cargo xtask loopback --gaze` passes it on. Conflicts with `--openxr`. |
| `--view-size SIZE` | Eye size to ask the server for, such as `2160x2160`. The default is the eye size in the saved stream settings ([Stream settings](#stream-settings)), else `1832x1920`, the Quest 2's. `kestrel-session` streams at this size. Conflicts with `--openxr`, which asks for the saved eye size or the eye size base ([Eye size](#eye-size)). |
| `--udp-port PORT` | Bind this local UDP port instead of a free one. |
| `--advertise-udp-port PORT` | Name this UDP port to the server, for port forwarding or relays. |
| `--pair` | With a server: pair with it first. The server's key is stored under `HOST:PORT` as given, or under the address a name was found at. |
| `--no-audio` | Do not play the server's audio, and do not offer audio output to the server. |
| `--audio-buffer MS` | Play audio this far behind the newest packet, 10 to 500 ms (default 30). More absorbs more network jitter and adds as much delay. |
| `--audio-output NODE` | Play audio on the PipeWire node with this name instead of the default output. |
| `--microphone` | Offer the microphone to the server, which records it only while its `microphone` setting is on ([Microphone](#microphone)). |
| `--microphone-input NODE` | With `--microphone`: record the PipeWire node with this name instead of the default input. |

### Discovery

`kestrel-client --discover` lists the PCs whose `kestrel-server` answers on the local network within 3 s, from their mDNS advertisement ([protocol.md](protocol.md) section 10), and exits:

```
NAME     ADDRESS          PROTOCOL  PAIRED  FINGERPRINT
polaris  10.26.0.56:9770  1.3       yes     c6380a4426eaac917ecd5106ff622781
```

`--mdns-interface NAME` restricts the search to one network interface, such as `wlan0`, for a headset that is also on another network. `PAIRED` says whether a stored server key has the advertised fingerprint. A server with another major version is marked `(incompatible)`. A PC advertises only after `kestrel config set advertise on`. With none found, the client says so and names that setting and UDP port 5353 on the PC's firewall.

Given a name, the client browses for up to 5 s and connects to a server whose instance name or server name matches, ignoring ASCII case, at its first IPv4 address if it has one. A name is not authenticated, since any host can advertise one. A server whose fingerprint matches a stored key wins: once a server with an unknown fingerprint answers, the client waits up to 1 s more for one with a known fingerprint. When the server found has no stored key, the client prints its address and fingerprint, to compare with `kestrel status` on the PC before entering the pairing code. It uses the stored key whose fingerprint the server advertises, so a PC paired at another address connects without pairing again; the Noise handshake still proves the PC holds that key.

`kestrel_client::discovery` holds the browsing behind a small API, which the lobby uses: `Browser::start` or `Browser::on_interface`, `next_event` for servers found and lost, `collect` for the servers found within a time, and `find` for one by name. It uses the `mdns-sd` crate, which binds UDP port 5353 with `SO_REUSEPORT` and so runs next to Avahi.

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

`kestrel-test-server` takes `--pair`, `--listen` (default `0.0.0.0:9870`), `--udp-port` and `--advertise-udp-port` as `kestrel-session` does, `--size` (default `1832x1920`), `--refresh` in Hz (90), `--bitrate` in Mbit/s per eye (30), `--corrupt-frame INDEX`, which sends that left-eye frame cut to 8 bytes, and `--vibrate`, which repeats a 4 s haptics pattern to a client that takes haptics: 200 ms at 160 Hz on the left, 200 ms at the headset's frequency on the right, the shortest vibration on the left, and 1 s on the right that a stop record ends after 300 ms, and `--ten-bit`, which offers H.265 10-bit and streams it to a client that has it unless the client asks for 8-bit in `Hello`. The content scrolls on its own and moves with the head pose the client sends. The left eye is tinted warm and the right eye cool. It does not answer settings requests.

## Stream settings

The headset can ask the PC for stream settings ([protocol.md](protocol.md) section 4.9). `kestrel_client::settings` holds the API the lobby uses:

- `Client::request_settings` asks for a change during a stream. The PC's answer replaces the settings in `State::Streaming` once `run_frame` handles it, and may differ from the request. The transport asks again at the start of each new session after a lost link.
- `Setting::is_offered_by` and `offered_by` say which settings the PC takes, from the protocol version in `SessionInfo::server_version`. A PC of protocol 1.3 takes the codec, eye size, refresh rate, bitrate and bitrate mode. From 1.4 it also takes the least bitrate, pacing and parity bounds, from 1.6 the foveation share, and from 1.7 the foveation band's size and the fixed gaze. `Setting::applies_during_stream` is false for the codec, eye size, refresh rate and foveation share, which the PC may keep until its session ends.
- `load` and `save` read and write the choices for the next connection in `stream-settings.json` in the client's config directory, next to its key store. `configure` puts them into a `ClientConfig`: the eye size into `Hello`, and the rest but the refresh rate into the request the transport sends at the start of each new session. The transport also puts the request's foveation share into `Hello`, where the PC takes it for the session. `headset_defaults` fills in what the choices leave open with 10-bit H.265 and medium foveation, for the lobby and `--openxr` but not for the desktop window or headless mode.

The refresh rate is the headset's own. A PC of protocol 1.5 streams at the rate the display refreshes at, which `Hello` names, and follows it when it changes ([Display rate](#display-rate)).

The file is a JSON object whose keys all may be left out: `codec` (`h264`, `h265`, `h265-10bit`, `av1` or `av1-10bit`), `eye-size` (`{"width": 2160, "height": 2160}`), `refresh-millihertz`, `bitrate-bps`, `bitrate-mode` (`fixed` or `adaptive`), `min-bitrate-bps`, `pacing-thousandths`, `min-parity-thousandths`, `max-parity-thousandths`, `foveation-thousandths`, `fovea-thousandths` (how far the full-resolution band reaches to each side of its center) and `fixed-gaze-decidegrees` (`{"right": 0, "up": -50}`, where the band's center looks without eye tracking, in tenths of a degree). Unknown keys are ignored. The microphone is not kept there, since the PC turns it on. The name keeps it apart from `kestrel-server`'s `settings.json`, which sits in the same directory on a PC that runs both.

`kestrel-client` asks for the saved choices on every connection and logs the file's path when it has any. A file it cannot read is logged and left out.

## Lobby

`kestrel-client --openxr` without a server shows the lobby ([lobby.md](lobby.md)): a panel in front of the head that lists the PCs advertising over mDNS, pairs with the code it shows, connects, and holds the stream settings. The aim ray of the hand that last pulled its trigger points at it, the trigger clicks and the thumbstick scrolls. The client streams from the PC the user picks and returns to the lobby when the stream ends or the menu's Disconnect is chosen. During a stream the left menu button opens a menu with the stream's latency, the display's refresh rate and the bitrate, Disconnect, Settings and Resume; apps never get that button.

The lobby keeps the stream settings in `stream-settings.json` and its own choices, such as Passthrough, the microphone and the audio buffer, in `lobby.json`. A connection from the lobby offers the microphone when the lobby's Microphone setting or `--microphone` is on, and plays audio `audio-buffer-ms` behind the stream; `--no-audio`, `--audio-output`, `--microphone-input`, `--udp-port`, `--advertise-udp-port` and `--mdns-interface` apply as with a server. It gives up on a PC that does not answer for 15 s. `kestrel-client-linux` passes `kestrel_client::lobby::driver` the DRM panel sizes, PipeWire audio and these options ([lobby.md](lobby.md#code)).

The panel needs Adwaita Sans and Adwaita Mono (`AdwaitaSans-Regular.ttf` and `AdwaitaMono-Regular.ttf`) from `/run/host/fonts/Adwaita`, or else DejaVu Sans, DejaVu Sans Bold and DejaVu Sans Mono from `/usr/share/fonts/truetype/dejavu`, or either set from the directory in `KESTREL_FONT_DIR` ([lobby.md](lobby.md)). Fonts that are not files in a directory, such as APK assets, are passed to `lobby::Fonts::from_bytes` as the bytes of the three DejaVu files.

## Display rate

The client names the rate its display refreshes at in `Hello` field 10 ([protocol.md](protocol.md) section 4.5). The transport takes it from the display period of the latest display timing record it sent, so a reconnect names the current rate. Before the first record it uses `ClientConfig::display_refresh_millihertz`:

- In the lobby, the rate `FrameSink::settled_refresh_millihertz` reports when the lobby connects, else the rate of the render loop's latest display period.
- With `--openxr` and a server, the rate `xrGetDisplayRefreshRateFB` reports after the client switched to the saved `refresh-millihertz`, if the runtime offers that rate.
- In the desktop modes, the saved `refresh-millihertz` if it is 72, 90 or 120 Hz, else 90 Hz.

`XrSink::set_refresh_rate` calls `xrRequestDisplayRefreshRateFB` when the runtime lists the rate now and does not display it already. The sink keeps that rate. It requests it again when the session becomes focused, and when `XrEventDataDisplayRefreshRateChangedFB` reports another rate, as long as the runtime still lists it. A request for a rate the runtime does not list drops the kept rate. The Quest 3's runtime switches to a rate of its own just after the session becomes focused ([quest.md](quest.md#client-behaviour-on-the-quest)). `XrSink`'s `settled_refresh_millihertz` reports the display's rate only while the session is focused and the display runs at the kept rate. Where the runtime lists one rate or none, the rate is set outside the client. SteamVR sets it per app in its own settings, under the entry for the executable's name, and switches the display when that setting changes, also during a session ([frame.md](frame.md#steamvr-settings-per-binary-name)). SteamVR lists only the rate it displays at. Right after `xrCreateSession` that can be its rate without an app, so with `--openxr` and a server a PC can start at that rate and follow the display once the client sends its timing. When SteamVR's settings switch the display, SteamVR no longer lists the kept rate, and the sink drops it.

## Eye views

The client names each eye's field of view and the IPD in `Hello` fields 14 and 15 ([protocol.md](protocol.md) section 4.5), and the PC renders for them ([session.md](session.md#views)). `FrameSink::eye_views` reports them. `XrSink` calls `xrLocateViews` for the current time in its reference space, takes each view's `fov`, and takes the distance between the two view positions when the runtime marks them valid. The client reads them when it connects: with `--openxr` and a server after `xrCreateSession`, before the session begins, and in the lobby each time it connects to a PC. A reconnect names the same values. The desktop modes send neither. Whether the Quest 3 and SteamVR report valid eye positions before the session begins has not been tested.

## Core loop

`kestrel_client::Client` owns a `kestrel_transport::Client` and one decoder thread per eye. The platform supplies two traits:

- `FrameSink`: `wait_frame` blocks until the next frame and returns its predicted display time and display period, like `xrWaitFrame`. `present` composes and submits both eyes and returns when composition finished. `set_refresh_rate` passes on the refresh rate the PC streams at, and the lobby's choice of rate. `set_eye_size` passes on the eye size the PC streams.
- `PoseSource`: `sample(time)` appends head pose, and controller records where the source has them, located at `time`. `haptics` receives each haptics record from the server.

`Client::run_frame` is one iteration of the render loop, in the order an OpenXR loop needs:

1. Apply transport events. `Connected` restarts both decoders with the session's codec, since each eye restarts at a keyframe. After a resume with the same codec and working decoders they keep running instead: the transport passes on the resumed stream's keyframe as soon as it arrives, often before the render loop sees the event, and restarted decoders would not get it. `PairingCode` sets the state to `Pairing` with the code to show, and `Paired` back to `Connecting`. `LinkLost` sets the state to `Reconnecting`; the transport reconnects and resumes in the background. `Closed` stops the decoders and makes this and every later call return `Error::Closed`. A `Haptics` event goes to `PoseSource::haptics`.
2. `wait_frame`, then note the latch time: frames decoded after it wait for the next iteration.
3. Take the newest decoded frame of each eye that is due: its display time from the server is at most half a period after the predicted display time. Frames for later display times wait, unless their display time is more than 100 ms ahead, which only a server without clock sync produces. An eye with nothing new shows its previous frame, which stays alive until a newer frame of that eye has been presented, so a GPU sink can keep sampling it.
4. `present`, then send the display timing (predicted display time, display period and latch time) with `send_display_timing`, and each new frame's stage times with `send_frame_times`: first shard received, reassembled, decode start and end, composited, and the predicted display time.
5. Sample the pose at the predicted display time and send it. Controller pose and controller input records go only to a session whose tracking set has their bit ([protocol.md](protocol.md) section 4.5).

Each decoder thread reads reassembled frames from the transport, decodes them and queues them in a slot for the render loop, up to four per eye. The transport holds up to 32 reassembled frames per eye for its decoder thread, so that the frames a stalled Wi-Fi link releases at once are all decoded; a frame that finds the queue full is dropped, and the eye asks to recover from the frame before it. A thread passes a frame that is not a keyframe to its decoder only if the frame it references ([protocol.md](protocol.md) section 5.3) is the last one it passed there, and records any other frame as `skipped` with `reference_broken` set. On `DecodeError::NeedKeyframe` it asks for a keyframe with `Client::request_keyframe`, naming that frame, and the transport drops the eye's frames until a keyframe arrives. A new decoder whose first frame is not a keyframe asks for one as well, because the keyframe went to the decoder it replaced, as after a codec change. A decoded frame counts as superseded when a newer frame of its eye is due at the same present, or when it is the oldest in a full slot. Its times are sent with composition left empty.

Every frame index of each eye gets one `FrameRecord`, which the application takes with `take_records`. The outcome is `presented`, `superseded`, `undecodable`, `skipped` (dropped by the decoder while waiting for a keyframe, or held back because the frame it references was not decoded) or `lost` (a gap in frame indexes: the transport could not reassemble the frame or dropped it because the frame it references was not delivered, or the server dropped it while the link was down). `Stats` sums records into a `Summary`: presented frames per second averaged over both eyes (an eye that shows nothing halves it), mean decode time, mean latency and the number of missing frames.

`Client::display_stats` counts what each eye showed at each display refresh, from the first refresh that showed a frame in either eye:

- `refreshes`: display refreshes. Those the render loop missed count too. A missed refresh shows as a gap of more than one period between two predicted display times.
- `frozen`: refreshes that showed the eye's previous frame again, or nothing if it has shown none, because no new frame was due. Missed refreshes count as frozen.

A frozen refresh is a visibly corrupted frame, the measure of the phase 2 exit criterion ([results/phase2-baseline.md](results/phase2-baseline.md)). The client decodes no frame whose reference was not decoded, so it shows no picture with errors from a missing reference, and a loss shows as frozen refreshes. The count assumes the server streams at the display rate, as `kestrel-session` does; a server at a lower rate freezes refreshes by design.

`Client::reassembly_stats` returns the transport's counts per eye since the client started: frames rebuilt from data shards alone (`complete`), frames rebuilt with at least one block recovered from parity (`recovered`), and frames never rebuilt (`lost`: a block lost more shards than it has parity shards, still incomplete at the 100 ms frame deadline, overtaken by a newer frame that completed first, or not a single shard received). A frame counts when it is rebuilt, even if the transport then drops it because the frame it references was not delivered.

The transport delivers a frame that is not a keyframe only if it references the last frame delivered for its eye, and asks the server to recover as soon as it knows a frame is lost ([protocol.md](protocol.md) section 4.11). With a 1.2 server the request names that last frame, and the server answers with a frame that references it, or with a keyframe if it no longer holds it. A server of version 1.1 or later sends each frame's shards in order ([protocol.md](protocol.md) section 5.2), so a block is lost once more of its shards are missing than it has parity shards and later shards of the frame have arrived. The transport waits for twice the deepest reordering the stream showed in the last one to two seconds before it counts a missing shard as lost. Otherwise the loss shows only when a newer frame completes or the deadline passes. The frame after a lost one is predicted from it, so a request that reaches the server before that frame is encoded costs one frame instead of two; the second frame of each pair is the one the transport drops because its reference is missing. With a 1.2 server the transport sends a request for every lost frame at once, because the lost frame may be the answer to an earlier request. A frame dropped only for its missing reference repeats a request after the 100 ms frame deadline at the earliest.

Latency is the display time of the presentation minus the display time the server put in the frame metadata. The test server stamps frames with the time it captured them, so with it this is capture to display. A server that predicts the display time ahead of capture lowers the number, to the prediction error in the ideal case.

## OpenXR

The `openxr` feature of `kestrel-client` adds the `xr` module, which `kestrel-client --openxr` uses. The OpenXR loader and Vulkan are loaded at run time, so building needs no native libraries.

`xr::Headset::new` loads the OpenXR loader (`libopenxr_loader.so.1` on Linux, `libopenxr_loader.so` on Android), creates an instance and a Vulkan session on the runtime's GPU and reports what the client sends in `Hello`: the runtime's system name as the device name and its vendor id, the eye size base ([Eye size](#eye-size)), the display refresh rates from `XR_FB_display_refresh_rate` (empty where the runtime lacks it), the tracking it supports (controller poses, buttons and axes, haptics, and eye gaze where the runtime tracks the eyes) and the runtime's clock. It requires `XR_KHR_vulkan_enable2` and `XR_KHR_convert_timespec_time`. On Android, `HeadsetOptions::activity` carries the app's `JavaVM` and `Activity`, which `xr::AndroidActivity::new` takes as the raw pointers from `android-activity`'s `AndroidApp::vm_as_ptr` and `AndroidApp::activity_as_ptr`. `Headset::new` passes them to the loader and to `xrCreateInstance` through the `openxr` crate's `AndroidPlatformInfo`, and also requires `XR_KHR_android_create_instance`. Tracking uses the `STAGE` reference space where the runtime has one, else `LOCAL`.

- `XrSink` is the `FrameSink`. `wait_frame` handles session events, calls `xrWaitFrame` and `xrBeginFrame`, and returns the predicted display time. While the session is not running, it checks for events every 50 ms and sleeps in between. `XrSink::wait_frame_with` takes a function to call in place of that sleep, so a caller with its own event loop, such as Android's `NativeActivity` glue in `android-activity`, can poll it there. `present` draws each eye's decoded picture into that eye's swapchain, sampling it through the inverse of the foveation warp in the frame metadata ([Foveation](#foveation)), and calls `xrEndFrame` with a projection layer that carries the pose and field of view from the frame metadata, so the runtime reprojects to the latest head pose. It ends the frame without layers when the runtime asks not to render, when an eye has no picture yet, or when the metadata's pose or field of view is not usable (a non-finite position, an orientation whose length is not within 0.01 of 1, or field of view angles that are out of range or not ordered). The session ending, from the runtime or a lost instance, makes `wait_frame` return `xr::Error::SessionEnded`; with `--openxr` and no `--frames`, the client exits normally then.
- `XrPoses` is the `PoseSource`. It locates the head, and the grip and aim poses of both controllers, with the Oculus Touch buttons, triggers and thumbsticks, at the predicted display time. Head and grip velocities come from the runtime's poses at that time and 10 ms earlier, not from `XrSpaceVelocity`: SteamVR 2.19.4 on the Steam Frame reports controller angular velocities turned about 42 degrees around the vertical axis from its poses and about 25 ms behind them, which tilted a fast wrist roll into pitch. It applies each haptics record to a haptic output action bound on both hands: duration 0 calls `xrStopHapticFeedback`, and any other calls `xrApplyHapticFeedback`, with a negative duration as `XR_MIN_HAPTIC_DURATION` and frequency 0 as `XR_FREQUENCY_UNSPECIFIED`. Amplitude is clamped to 0 to 1, and a non-finite amplitude is sent as 0. With `RUST_LOG=kestrel_client::xr::input=debug` it logs each call with its result. The runtime ignores vibrations while the session is not focused and returns `XR_SESSION_NOT_FOCUSED`.
- Eye gaze comes from the cross-vendor `XR_EXT_eye_gaze_interaction`. `Headset::new` enables it when the runtime lists it and reads the gaze only if `XrSystemEyeGazeInteractionPropertiesEXT` says the system supports it, and then `Hello`'s tracking set has the eye gaze bit. `XrPoses` binds a pose action to `/user/eyes_ext/input/gaze_ext/pose` of `/interaction_profiles/ext/eye_gaze_interaction` and, while the action is active, locates its space in the `VIEW` reference space at the predicted display time. The eye gaze record carries the pose's -Z axis with its orientation valid and tracked flags (protocol.md section 6). Most runtimes make the action inactive without input focus, and the record is then left out, so the PC falls back to the fixed gaze ([session.md](session.md#foveation)). The lobby passes the gaze to the PC only during a stream with foveated encoding, and holds it back while the foveation calibration is open ([lobby.md](lobby.md#foveation-calibration)). Without the extension, or if suggesting the binding fails, the client sends no gaze and streams the same way.

The client binds the Oculus Touch profile, which SteamVR maps onto the Steam Frame's controllers, and the Khronos simple controller profile. SteamVR 2.19.4 on the Frame also offers `XR_VALVE_frame_controller_interaction` (`/interaction_profiles/valve/frame_controller_valve`), and the client does not use it: the session shows apps Oculus Touch controllers, Monado has no Frame controller profile, and the Frame profile's extra inputs (bumper, squeeze touch and click, separate X and Y on the right, the four directions on the left) have no place in the input records. Mapped onto those records, the Frame profile gives what SteamVR's Touch mapping gives, except that the bumper no longer drives the trigger, and it has no thumbrest: SteamVR rejects `thumbrest/touch` for it with `XR_ERROR_PATH_UNSUPPORTED` ([results/frame-controllers.md](results/frame-controllers.md)).

Only 8-bit RGBA and BGRA swapchain formats are supported.

### Passthrough

The headset sets the alpha-blend bit of `Hello`'s blend set when the runtime lists `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND` for the view configuration and passthrough is asked for: with `--passthrough`, or in the lobby with its Passthrough switch on. A PC of protocol 1.8 then puts each frame's alpha in an alpha band below the picture ([passthrough.md](passthrough.md)). For a frame with the alpha-blend flag, `eye.frag` reads the band at the same picture position as the colour, filters it bilinearly across the band's strips, and writes the colour with that alpha. The projection layer gets `XR_COMPOSITION_LAYER_BLEND_TEXTURE_SOURCE_ALPHA_BIT`, and `xrEndFrame` uses `ALPHA_BLEND`. Other frames are opaque.

### Foveation

A frame from a PC of protocol 1.6 or later may carry a foveation warp (protocol.md section 5.3). The fragment shader `xr/shaders/eye.frag` then maps each swapchain pixel to the picture with `kestrel_foveation::Axis::encoded_of` and samples it there, so undoing the warp costs no pass of its own. Where a swapchain pixel covers less than a texel on either axis, as outside the band, the shader filters the 4 by 4 texels around the position with a Catmull-Rom filter, built from 9 samples of the sampler's bilinear filter. Elsewhere, and where the GPU cannot filter the picture's format linearly, it takes one sample. Against a bilinear filter this raised the whole frame's VMAF 4K by 5.8 on text and 1.5 on film at a share of 0.75 ([results/reconstruction.md](results/reconstruction.md)).

The filter is used only while draws fit the display's refresh interval. The renderer times each draw, which it waits for, and smooths the times over about a second. Above three quarters of the interval it takes one sample everywhere, and below half of it the filter returns. On a Steam Frame at 2704x2704 a draw took 6.7 ms with one sample and 8.0 ms with the filter, so at 120 Hz, an interval of 8.3 ms, the filter turns off ([results/reconstruction.md](results/reconstruction.md#steam-frame)). The swapchain stays at the eye size, and the decoded picture is smaller. A frame without a warp is sampled as it is, stretched to the swapchain if it is smaller. The `undoes_the_foveation_warp` GPU test draws a picture of four quadrants through an off-center warp and finds the quadrants' meeting point within 3 pixels of where the warp took it from. `enlarges_a_picture_with_a_sharper_edge_than_bilinear` draws a grey edge at four times its size and checks that it is steeper than a bilinear filter makes it.

While the lobby's foveation calibration is open ([lobby.md](lobby.md#foveation-calibration)), `XrSink::show_foveation_band` makes the same shader tint each warped frame's full-resolution band green at 30% and draw a white dot with a dark ring at the band's center, from the frame's own warp. What the user sees is the band the PC encoded for that eye. The `tints_the_band_and_marks_its_center` GPU test checks the dot, the tint inside the band and the unchanged pixels outside it.

### Eye size

The eye size the client asks for is a share of a base, 100%. The base is the native size per eye of the headset's display panel where the platform can read it, and else the runtime's recommended view size. SteamVR changes its recommended size with its own resolution setting, so the panel is the steadier base. `display::PanelSource` reads the panels. On Linux, `DrmPanels` reads each connected MIPI DSI connector in `/sys/class/drm`, as a standalone headset's panels connect: the first detailed timing of its EDID, or else the first line of its `modes`, which is the preferred mode. A mode of the form `2*2160x2160_120`, as the Steam Frame's DSI connector lists them, is two panels side by side, one per eye. A plain mode such as `2880x1600`, and an EDID's timing, are one picture both eyes share, so each eye gets half its width. Monitors on DP, HDMI or eDP are left out, because half of a 16:9 monitor, such as 1920x2160, has nearly the aspect ratio of a 1440x1600 view. `EyeBase::choose` takes the panel as the base when its aspect ratio is within 10% of the runtime's recommended view and no panel of another size also matches. The eye swapchains have the size of the stream's eye images, within the runtime's largest image size, so the picture is not scaled before the runtime's lens correction. They start at the base's size, and `XrSink::set_eye_size` replaces them when a stream of another eye size starts. If the runtime refuses the new size, the client keeps the swapchains it has and scales the picture to them. Whether an eye size above the panel's shows more detail through the Frame's lenses has not been checked on a headset.

On the Steam Frame, `card0-DSI-1` lists `2*2160x2160` at 120, 144, 108, 96, 90, 80 and 72 Hz and has no EDID, and Steam Linux Runtime 4 shows `/sys/class/drm` to the client. In lobby mode there on 2026-11-25, the client took 2160x2160 from the panel as its base. SteamVR recommended 2160x2160 too, from its setting for kestrel-client.

The renderer samples each picture through a `VkSamplerYcbcrConversion` with BT.709 full range ([encode.md](encode.md#colour)), and draws both eyes in one submission that it waits for. Pictures in system memory, from the `ffmpeg` decoder, are copied into a `G8_B8R8_2PLANE_420_UNORM` image of its own through a staging buffer. Pictures in dmabufs, from the `v4l2` decoder on Linux, and in hardware buffers, from the `mediacodec` decoder on Android, are sampled where the decoder wrote them. For both:

- The first frame in a buffer imports it, and later frames in the same buffer reuse the image, so steady state allocates nothing. Images no frame has used for 120 draws are destroyed.
- Each draw acquires the image from `VK_QUEUE_FAMILY_FOREIGN_EXT` into `SHADER_READ_ONLY_OPTIMAL` and releases it back in `GENERAL` after sampling, in the same command buffer.
- The core loop keeps a frame until a newer frame of that eye has been presented, and every draw has finished on the GPU when `present` returns, so a buffer goes back to the decoder only after the GPU has finished sampling it.

On Linux, dmabufs are imported this way:

- The device enables `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`, `VK_EXT_image_drm_format_modifier` and `VK_EXT_queue_family_foreign` when the GPU has all four. Without them, a dmabuf frame fails the draw with an error that names them.
- The import is an image with `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT`, the frame's modifier and the offset and stride of both planes, bound to memory imported from a duplicate of the dmabuf's fd. A buffer is known by the device and inode of its dmabuf, which every frame's fd shares. This needs a kernel that gives each dmabuf its own inode; `kestrel-decode` checks the CAPTURE buffers of the `v4l2` decoder and fails setup if two share one.
- The chroma position and filter of the conversion must be supported both in the upload tiling and with `DRM_FORMAT_MOD_LINEAR`, which the `v4l2` decoder outputs. The midpoint is used where both support it.

On Android, hardware buffers are imported through `VK_ANDROID_external_memory_android_hardware_buffer`:

- The device enables that extension and `VK_EXT_queue_family_foreign` when the GPU has both. Its other dependencies are core in Vulkan 1.1. Without them, a hardware buffer frame fails the draw with an error that names them.
- `vkGetAndroidHardwareBufferPropertiesANDROID` reports the buffer's format. On the Quest 3 it is `VK_FORMAT_UNDEFINED` with external format 0x1fa for 8-bit pictures and 0x28e for 10-bit ([results/quest3-probe.md](results/quest3-probe.md#hardware-buffers-in-vulkan)).
- The import is an image with that format, `VkExternalFormatANDROID` and the buffer's size from `AHardwareBuffer_describe`, bound to a dedicated allocation that imports the buffer. A buffer is known by its address. The imported memory holds a reference to the buffer, so no other buffer takes the address while the import lives.
- The conversion takes its components from the properties' suggestions. It takes the suggested chroma offsets where the format features allow them, else the midpoint or cosited offset. Its filter is linear where the features allow it. The model and range stay BT.709 full range, whatever the properties suggest ([quest.md](quest.md#client-behaviour-on-the-quest)).
- A conversion must be the immutable sampler of its descriptor set layout, so each format gets its own conversion, sampler, layout and pipeline. Once a draw samples only buffers of a new format, as after a change from 8-bit to 10-bit, the old format's images and pipeline are destroyed after that draw has finished on the GPU.
- A buffer can be larger than its picture. The fragment shader samples the picture's share of the image, from the image's size in its push constants. The `mediacodec` backend fails a picture whose crop rectangle does not start at the buffer's top left ([decode.md](decode.md#mediacodec-backend)).

### 10-bit pictures

A 10-bit stream decodes to P010: the `v4l2` decoder's dmabufs (`DRM_FORMAT_P010`) or the `ffmpeg` decoder's `FrameStorage::CpuP010` planes ([decode.md](decode.md)). The renderer samples them as `G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16` images through a conversion of their own, with the same model, range, chroma position and filter rules as NV12. `VK_SAMPLER_YCBCR_RANGE_ITU_FULL` scales the 10-bit codes by 1023 with chroma centred on 512, as ITU-T H.273 defines full range at 10 bits, so the fragment shader is the same for both formats. Each format has its own conversion, immutable sampler, descriptor sets and pipeline, and a draw binds those of the picture's format, so an eye can change format between frames. Where the GPU cannot sample P010, the renderer keeps NV12 alone.

The client offers H.265 10-bit and AV1 10-bit in `Hello` only where it can show them. `kestrel-client-linux` asks its decoder about each: `V4l2Decoder::decodes` for the V4L2 device it would open, or for H.265 `FfmpegDecoder::decodes_main_10` without one. Only the V4L2 decoder decodes AV1, so the client offers AV1 8-bit and 10-bit only where a V4L2 device takes them. It then asks the sink whether it draws P010 from that decoder's memory: `Headset::draws_ten_bit(PictureMemory::Dmabuf)` checks that the GPU lists `DRM_FORMAT_MOD_LINEAR` for the P010 format with two planes and the conversion's features, and imports it from a dmabuf; `PictureMemory::System` needs P010 copied into and sampled in linear tiling. The desktop window converts P010 on the CPU, and headless mode draws nothing, so both offer 10-bit where libavcodec decodes Main 10. The lobby's 10-bit color row then asks the PC for 10-bit or 8-bit ([lobby.md](lobby.md)), through `Hello` field 12 ([protocol.md](protocol.md) section 4.5). On Android, `Headset::draws_ten_bit(PictureMemory::HardwareBuffer)` holds wherever the renderer imports hardware buffers, since a buffer's external format is known only once the decoder has filled one, and `kestrel-client-android` offers each 10-bit codec whose 8-bit codec has a MediaCodec decoder ([quest.md](quest.md#client-behaviour-on-the-quest)).

On the RX 9070 XT with RADV, `draws_p010_pictures_as_bt709_colour` draws a P010 picture copied from system memory, after an NV12 one in the same eye, and `samples_p010_dmabufs_in_place` samples a P010 picture in a linear dmabuf exported from Vulkan. Both read back the four BT.709 colours within the tolerances of the NV12 tests: 2 of 255 in sRGB targets. With the samples left in the low bits instead of the top 10, the first test fails. `samples_v4l2_main_10_pictures_like_uploaded_copies` decodes `crates/kestrel-client/assets/main10-test.h265`, 60 frames of the gradient clip of [results/ten-bit.md](results/ten-bit.md) encoded at 2160x2160 by `kestrel-encode` in Main 10 with access unit delimiters added by ffmpeg's `hevc_metadata` filter, with the V4L2 decoder, and compares each dmabuf with its CPU copy as the 8-bit test does ([frame.md](frame.md#test-the-renderer-on-the-frame)). On the Frame with Turnip in Mesa 27.0.0-devel, all eight renderer tests pass. With the P010 image in optimal tiling, the copied picture showed wrong colours in its left half, and it was right with `TU_DEBUG=noubwc`, so P010 pictures are copied into a linear image.

A headset can offer 10-bit and still fail on real 10-bit frames. The client then stops using 10-bit for the rest of its run and reconnects for 8-bit, with `Client::start_new_session`, which offers the codecs without 10-bit and asks in `Hello` for `av1` after AV1 10-bit where it offers AV1, and for `h265` otherwise. It does this when a 10-bit decoder fails to open or fails in a way a keyframe does not fix, when a 10-bit decoder returns no picture within 3 s of the first frame it was given, not counting pauses in the stream, and when the sink cannot draw a picture: the OpenXR renderer returns `PictureError` when it cannot import or sample one. The state is `Reconnecting` until the new session starts, `Client::ten_bit_failure` holds the reason, and the client logs it. The same failures on an 8-bit stream end the render loop with an error as before.

`kestrel-client-linux` has two decoder features. `ffmpeg`, on by default, is the libavcodec software decoder. `v4l2` is the hardware decoder of a V4L2 memory-to-memory device, as on the Steam Frame; it opens the first decoder node that takes the stream's codec. With both, the client uses V4L2 and falls back to libavcodec where no V4L2 decoder opens. Without either, the binary exits with an error at start. `cargo xtask frame-build` builds `kestrel-client` with `v4l2` only for the Steam Frame ([frame.md](frame.md)).

`crates/kestrel-client-linux/tests/openxr.rs` runs `kestrel-client --openxr --frames 60` against `kestrel-test-server` with Monado's service, a simulated headset and the null compositor as the runtime. It checks that head and controller poses reach the server and that the left and right eye images read back from the swapchains differ in tint as the test server's do. It needs a GPU with Vulkan Video H.265 encode and `monado-service`, so it is ignored by default:

```sh
nix develop --command cargo nextest run -p kestrel-client-linux --run-ignored only -E 'binary(openxr)'
```

The renderer's GPU tests in `crates/kestrel-client/src/xr/renderer.rs` are ignored by default. `draws_nv12_pictures_as_bt709_colour` draws a CPU picture of four flat colours into each swapchain format and checks the colours. `samples_nv12_dmabufs_in_place` draws the same picture from host memory exported as a dmabuf, laid out with padded rows and chroma after padding as Iris writes it, checks that two frames in one buffer share one import, and that the import is destroyed after 120 draws without it. The hardware buffer import has no GPU test. The tests in `crates/kestrel-client/src/xr/external_format.rs` check its choice of conversion, when it replaces a format, and the crop scale with plain `cargo test`. On the desktop:

```sh
nix develop --command cargo nextest run -p kestrel-client --features openxr --run-ignored only -E 'not test(v4l2)'
```

Both pass on RADV with the Khronos validation layer and synchronization validation reporting nothing. `samples_v4l2_pictures_like_uploaded_copies` needs the Frame's decoder: it decodes `kestrel-probe`'s 2160x2160 clip with the `v4l2` backend, holding the last eight pictures, the most its decoder's buffers allow, and draws each picture from its dmabuf for one eye and from a CPU copy of it for the other in the same submission. The two images must match within 1 in every channel. `cargo xtask frame-tests` builds the test binary for the Frame and prints its path ([frame.md](frame.md#test-the-renderer-on-the-frame)).

## Audio

Every mode plays the server's audio stream through PipeWire with `kestrel-audio` ([audio.md](audio.md)). At start the client opens a `Playback` stream (application name `KestrelVR`, media role `Game`) and offers audio output in `Hello`; if PipeWire is not there it logs `audio is off` and offers none. `Client::take_audio` hands the stream's packets to a `kestrel-audio-in` thread, which puts them into the `Playout` jitter buffer and sends an audio playback report whenever the buffer ties a new sample to its play time, about once a second. Play times are converted from `CLOCK_MONOTONIC` to `XrTime` with the client's clock. With `--openxr` that clock calls into the OpenXR runtime, which process exit unloads, so the client stops the thread and waits for it, and for the transport's threads, before it destroys the OpenXR instance ([results/frame-client-exit.md](results/frame-client-exit.md)).

Every 5 s while packets arrive, the client logs the buffer level (`buffer_ms`), PipeWire's delay to the device (`output_ms`), the playback rate correction in parts per million, and counts of received, concealed, late and skipped packets and of underruns.

On the Steam Frame inside SLR4, the client reaches the Frame's PipeWire through the `pipewire-0` socket that pressure-vessel shares into the container, with SLR4's libpipewire 1.4.2.

### Microphone

The client offers the microphone in `Hello` only with `--microphone`, so the headset's user decides whether the PC can record it. A `kestrel-mic` thread follows the server's microphone setting ([audio.md](audio.md#microphone)): when the server turns it on, the thread opens a `Capture` stream (application name `KestrelVR`, media role `Communication`) on the default input, or on the node `--microphone-input` names, and logs `the PC turned the microphone on; recording`. It encodes what the stream records into 10 ms Opus packets, sends them with `MicrophoneLink::send`, and sends a capture report each second. When the server turns the microphone off, or the link is lost, it closes the stream and logs `the microphone is off`. Every 5 s while recording it logs the packets sent, the level of the recorded samples in dB below full scale (`rms_dbfs`, `peak_dbfs`) and PipeWire's delay from the device (`input_ms`).

## Desktop window

winit runs the event loop on the main thread. The render loop runs on its own thread and draws with softbuffer. The window shows the two eyes side by side, scaled to fit, above a status bar with the connection state, the server address, frames per second, mean decode time, latency and missing frames over the last second. Without frames, the middle of the window says what the client is doing: connecting, showing the pairing code to enter on the PC, waiting for the first keyframe, reconnecting after a lost link, or why it stopped.

NV12 and P010 to RGB conversion runs on the CPU (BT.709 full range, the colour space `kestrel-encode` signals). P010 codes are scaled to 8 bits in the same fixed-point step. Each window pixel averages a 2x2 luma block at its source position, so the cost follows the window size, and the work is split over up to 8 threads. A foveated frame is shown at the eye size its warp's scales give, with each pixel's source position taken through the inverse of the warp, and `--snapshot` saves it at that size the same way. Release build, Ryzen 7 7800X3D, one 1832x1920 eye:

| Shown at | Median | p95 |
|---|---|---|
| 636x666 (1280x720 window) | 0.32 ms | 0.44 ms |
| 956x1001 | 0.53 ms | 0.56 ms |
| 1832x1920, unscaled | 1.53 ms | 1.59 ms |

Both eyes at full size take about 3 ms of the 11.1 ms frame at 90 Hz, so a GPU path is not needed for a development tool. In an 8 s run of the window against the test server at 1832x1920 and 90 Hz, it presented 90 frames per second per eye. Converting, drawing and presenting took 0.97 ms median and 2.4 ms at most.

The desktop sinks have no display. A timer ticking at the refresh rate the PC streams at stands in for its refresh: the predicted display time is the tick time and the display period is the tick interval. A render loop that falls behind skips the ticks it missed, and later ticks keep their phase.

A frame is superseded when its decode ends just after a tick and the next frame's decode ends before the following one. On RADV both eyes share one encode queue, so in each frame the eye encoded second arrives 1.4 to 1.8 ms after the other. `kestrel-session` paces frames to the client's display timing so that both eyes are decoded before the tick they are meant for ([session.md](session.md#pacing)). In ten 30 s runs through the netsim relay, 0.04 to 0.52% of each eye's frames were superseded ([results/phase1-pacing.md](results/phase1-pacing.md)). `kestrel-test-server` does not pace.

Headless against the test server on loopback, release build: 90 presented frames per eye per second, decode 3.7 ms mean (software HEVC, libavcodec), latency 15 ms mean, and 12.5 ms from the first shard to display, most of which is waiting for the next 90 Hz tick.

## Tests

- `crates/kestrel-client/tests/loopback.rs` runs the core against a `kestrel-transport` server with a stand-in decoder: frame times and poses reach the server, controller records reach it only when its tracking set has their bit, haptics reach the pose source, a decoder error asks for a keyframe and decoding resumes at the next keyframe, a frame whose reference never arrived sends a `RecoveryRequest` that names the last frame decoded and a frame that references that one is presented, and the session resumes after the TCP connection is cut, also when the decoders take the resumed stream's keyframe before the render loop handles the resume. Decoders restarted for a codec change after the new keyframe has passed ask for another. A settings request reaches the server, and its answer shows in the client's state. These run with plain `cargo test`.
- `crates/kestrel-client/tests/discovery.rs` advertises a server with `mdns-sd` on loopback and on a UDP port of its own, and checks that the browser finds it by name, matches its fingerprint to a stored key and sees it withdrawn. A second test advertises two servers with the same name and checks that the one with a stored key is chosen.
- `crates/kestrel-client-linux/tests/pairing.rs` runs the `kestrel-client` binary against a `kestrel-transport` server: without a stored key it exits and names `--pair`, and with `--pair` it prints a code that, entered on the server side, leaves each side's key in the other's store. It needs no GPU.
- `crates/kestrel-client-linux/tests/loopback.rs` runs the `kestrel-client` binary headless against `kestrel-test-server` through `kestrel-netsim` relays. They need a GPU with Vulkan Video H.265 encode, so they are ignored by default:

  ```sh
  nix develop --command cargo nextest run -p kestrel-client-linux --run-ignored only --test-threads 1
  ```

  At 0% loss every one of 450 frames per eye is decoded, at least 75% are presented (server and client tick on separate 90 Hz timers, so when their phases nearly match about one frame in ten is superseded), every presented frame has all stage times, and no frame is counted as recovered or lost in reassembly. At 2% loss in both directions at least 95% are decoded, parity rebuilds at least 10 frames per eye, keyframe requests are answered, and the stream is decoding at the end. With `--corrupt-frame 100` the left eye reports frame 100 as undecodable, the server receives `RecoveryRequest` for frame 100, and the next frame is a keyframe (the test server answers a request with one unless it has sent a keyframe after the frame the request names) the client decodes; the client exits nonzero and names the missing frame. Against a test server with `--ten-bit`, the headless client, which decodes Main 10 with libavcodec, gets H.265 10-bit and decodes all 450 frames per eye, also when its `stream-settings.json` asks for `h265-10bit`; it gets 8-bit when the file asks for `h265`, and so does a client of a server without 10-bit.

`kestrel-decode` is built with `opt-level = 3` in dev builds. Unoptimized, its NV12 copy made decoding take 26 ms per frame at 1832x1920, so a debug client fell behind and the transport dropped frames it did not take in time.

## Not done

- The parts of a Quest stream not yet checked ([quest.md](quest.md#not-tested)).
- Checking the picture on a Frame's display. SteamVR asked for frames in the 30-minute run, but the images shown were not inspected ([results/phase1-frame.md](results/phase1-frame.md)).
- The desktop shows no vibration; it only logs it.
- `AHardwareBuffer` frames in the desktop window, which shows only CPU frames.
- The swapchains have 8 bits per channel. 10-bit and float swapchain formats are not tried.
- libavcodec does not flag every corrupt frame. Slice data overwritten with garbage decoded without an error in RADV streams, so the test server cuts the frame short instead. A corrupt frame that decodes is shown as is.
