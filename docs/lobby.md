# Headset lobby

The lobby is what the headset shows before and around a stream: the PCs on the network, pairing, connecting, the stream settings and, during a stream, a menu. `kestrel-client --openxr` without a server starts in it ([client.md](client.md#lobby)). The screens follow design direction A2, whose renders are in [images/lobby](images/lobby).

## Screens

| Screen | Design | Shows |
|---|---|---|
| PCs | [1-pcs](images/lobby/1-pcs.png) | The PCs that advertise over mDNS. Paired ones first with Paired and Connect, then Not paired with Pair, then Incompatible ones dimmed, with the protocol version and which side to update. A "Searching for PCs" row with growing rings ends the list. Add Manually is at the top right. |
| PCs, none found | [1b-pcs-empty](images/lobby/1b-pcs-empty.png) | Only the searching row, which says "Turn on Advertise on the Network in the PC's KestrelVR settings.", and Add Manually as the primary button. If browsing cannot start, the row says "Cannot search for PCs" and why. |
| Pairing | [2-pairing](images/lobby/2-pairing.png) | "Pair with *PC*", the six digits of the code in wells, two steps ("On *PC*, choose Pair a Headset in the KestrelVR dashboard, or run `kestrel pair`." and "Enter this code."), "Code expires in 1:42" counting down from 2 minutes, and Cancel. |
| Connecting | [3a-connecting](images/lobby/3a-connecting.png) | "Connecting to *PC*" with the address and Cancel. After a lost link during a stream it says "Reconnecting to *PC*". |
| PC not answering | [3b-unreachable](images/lobby/3b-unreachable.png) | "*PC* is not answering" after 15 s without an answer: "No reply from *address*. On the PC, check that:" `kestrel status` shows the server running, and the firewall lets in the TCP port. Try Again. |
| PC refused this headset | [3c-refused](images/lobby/3c-refused.png) | "*PC* refused this headset" when the PC has no key for it. Pair Again. |
| Other errors | | The same layout with the cause: pairing failed, the PC is busy with another headset, another headset took over, the PC runs another major version, the PC did not prove its key, the key could not be saved, or the stream stopped. Try Again or Pair Again where either helps. |
| Settings | [4-settings](images/lobby/4-settings.png) | Stream: refresh rate, bitrate per eye in steps of 10 Mbit/s, microphone. Lobby: passthrough. Advanced at the top right. |
| Settings, fixed rate | test render `4e-settings-fixed-rate` | Where the runtime lists fewer than two refresh rates, the refresh rate row shows the display's rate with "Set in SteamVR's settings for kestrel-client" under it, or "Set by *runtime*" for another runtime, and no control. |
| Advanced | [4b](images/lobby/4b-advanced.png), [4c](images/lobby/4c-advanced-scrolled.png), [4d](images/lobby/4d-advanced-older-pc.png) | Video: codec, 10-bit color, eye resolution. Bitrate: mode, minimum bitrate. Network: pacing, minimum and maximum error correction, in steps of 5%. Audio: audio buffer, in steps of 10 ms. Reset Advanced Settings. The page scrolls with the thumbstick. |
| Advanced, eye resolution | test renders `4f-advanced-eye-size-limit`, `4g-advanced-recommended-size`, `4h-advanced-below-native` | The eye resolution row shows the pixels per eye in a stepper that moves in 5% steps from 50% to 200% of the base, with Native to its left, which returns to 100%. The base is the panel's native size, or the runtime's recommended size where the client cannot read the panel ([client.md](client.md#eye-size)); the button then says Recommended. The line under the name gives the share and the base, such as "115% of the panel's native size". Each side is rounded to a multiple of 8 pixels. If the PC last streamed a smaller size than the headset asked for, because its encoder takes no more at that refresh rate, and the size chosen now is also larger, the line says "*PC* encodes at most *width* × *height*" instead. |
| Add Manually | [6](images/lobby/6-add-manually.png), [6b](images/lobby/6b-add-manually-invalid.png) | IP address and port fields, a number pad with a dot, backspace, Clear and Next Field, and Connect. The fields start with the address entered last. A part over 255, a fifth part or a port outside 1 to 65535 turns the field red, names the rule and disables Connect. An empty port is 9770. |
| In-stream menu | [5-in-stream](images/lobby/5-in-stream.png) | "Streaming from *PC*", the median latency of the last second, the display's refresh rate as the render loop measures it, and the bitrate, then Disconnect, Settings and Resume. During a stream, Settings has a back button to the menu instead of the PCs and Settings switcher. |

Settings marked "Next stream" apply when the next stream starts: codec, 10-bit color, eye resolution, microphone and audio buffer. The other stream settings, apart from the refresh rate, are asked for at once during a stream ([protocol.md](protocol.md) section 4.9), and the page then shows the PC's answer. A row the PC cannot take stays, dimmed, with the reason: "Needs a newer KestrelVR on *PC*" for a PC of protocol 1.3, "*PC* supports only H.265" under the codec, "Adaptive mode only" for the minimum bitrate in fixed mode. The PC the settings pages describe is the one streaming, or else the one streamed from last. Before the first stream, no row is dimmed for a PC. Raising the minimum error correction above the maximum raises the maximum with it, and the other way round.

The refresh rate is the headset's: choosing one switches the display at once, and a PC of protocol 1.5 follows it during the stream ([client.md](client.md#display-rate)). With an older PC, which sets the display to the rate it streams at, the row is dimmed with "Needs a newer KestrelVR on *PC*". The lobby offers the rates the runtime lists, with the display's rate selected. SteamVR on the Frame lists only the rate it displays at, refused a request for 90 Hz while it displayed 120 Hz, and sets the rate per app in its own settings ([frame.md](frame.md#steamvr-settings-per-binary-name)).

## Input

The aim ray of the hand that last pulled its trigger is the pointer; the right hand has it at first. Where the ray meets the panel, a white dot shows it, and the ray is drawn from the controller to the panel, or 0.6 m when it misses. The trigger clicks above 0.7 and lets go below 0.3. A press may move 24 pixels and still click. Pulling the thumbstick back scrolls down, up to 1400 pixels a second. Moving onto another control gives a 10 ms tick on that hand.

While the OpenXR session is `VISIBLE` without input focus, as when SteamVR's own menu is open, the runtime keeps the controllers and the panel gets no input. A line then says "SteamVR has the controllers. Close the SteamVR menu to use KestrelVR.", or "*runtime* has the controllers. Close its menu to use KestrelVR." on another runtime. It takes the place of the header, whose controls get no input then, and on the in-stream menu it sits below the card (test render `7-steamvr-menu`).

The left menu button opens and closes the in-stream menu. The PC never gets it, and while the menu is open the PC sees both controllers at rest: no buttons, triggers or thumbsticks. Head and controller poses still go to the PC.

## Panel

The panel is 1280 by 800 pixels at one egui point per pixel, shown as an `XrCompositionLayerQuad` 1 m wide, 1.2 m in front of the head at its height, turned to face it. It is placed when the head is first tracked and each time the panel appears again, such as when the menu opens. The ray is a second quad, 4 mm wide, turned about the ray to face the eye.

The panel draws only when something changed: the connection, the list, a setting, pointer input, or an animation that is due. The searching rings and the spinner draw every 33 ms, and the pairing countdown once a second. In frames between, the quad keeps showing the image released last. A draw is submitted without waiting for the GPU. The next draw first waits for the previous draw's fence.

With Passthrough on and `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND` in the runtime's list for the view configuration, frames without the stream use that mode, and the room shows through the panel's 4% transparency and around it. SteamVR on the Frame lists it. Otherwise, and in every frame with the stream, the mode is `OPAQUE`, which composites the panel over black. The quads have `XR_COMPOSITION_LAYER_BLEND_TEXTURE_SOURCE_ALPHA_BIT`. Their colours are premultiplied by alpha, so `XR_COMPOSITION_LAYER_UNPREMULTIPLIED_ALPHA_BIT` is off.

Text is DejaVu Sans, DejaVu Sans Bold and DejaVu Sans Mono, read at start from `/usr/share/fonts/truetype/dejavu`, where Steam Linux Runtime 4 ships them (checked in platform 4.0.20261021.265997), or from the directory in `KESTREL_FONT_DIR`. The Nix dev shell sets that variable to its `dejavu_fonts`. Fonts that are not files in a directory, such as APK assets, are passed as bytes to `Fonts::from_bytes`. egui's own fonts are left out of the build. Without the fonts, lobby mode exits with an error that names the variable.

## Choices kept

The lobby saves the stream settings in `stream-settings.json` ([client.md](client.md#stream-settings)) and its own choices in `lobby.json`, both in the client's config directory:

| Key | Default | Meaning |
|---|---|---|
| `passthrough` | `true` | Show the room behind the panel |
| `microphone` | `false` | Offer the microphone to the PC |
| `audio-buffer-ms` | `30` | How far audio plays behind the newest packet, 10 to 500 |
| `manual-address` | none | The address last entered in Add Manually |

Unknown keys are ignored and missing ones take the default.

## Code

| Part | Where |
|---|---|
| State: the connection, the list, the choices and the commands for the application | `crates/kestrel-client/src/lobby/model.rs` |
| Screens, laid out at the design's pixel positions | `lobby/screens/`, with colours and controls in `lobby/kit.rs` |
| Rays to panel points, the pointer's owner, scrolling, the ray's quad | `lobby/input.rs` |
| egui frames: when to draw, the pointer dot, the hover tick | `lobby/ui.rs` |
| Address entry, `lobby.json`, fonts | `lobby/address.rs`, `lobby/prefs.rs`, `lobby/fonts.rs` |
| Painter and quad layers | `crates/kestrel-client/src/xr/panel/` |
| Driver: discovery, connections, audio and the microphone, the menu button, saving choices | `lobby/driver.rs` |
| Lobby mode of the binary: the DRM panel sizes, PipeWire audio, the command line's options | `crates/kestrel-client-linux/src/lobby.rs` |
| The lobby on the Quest: the runtime's recommended eye size, MediaCodec decoders, AAudio, the app's config directory | `crates/kestrel-client-android/src/lobby.rs`, with audio in `audio.rs` and `microphone.rs` beside it |

The platform creates the `Headset`, with the eye sizes its panel source reads, and passes the rest in `driver::Setup`: the config directory, keys, fonts, saved stream settings, codecs and decoder factory, and the network options. Audio goes through the `driver::StreamAudio` trait, which opens the output, plays a connection's audio and follows the PC's microphone setting. `kestrel-client-linux` implements it with PipeWire, and `kestrel-client-android` with AAudio. `driver::run` also takes a function that polls the platform's events: before each frame, and in place of the sink's sleep while the session is not running. It stops the lobby when it breaks. Linux sleeps there. Android polls the activity, whose lifecycle callbacks wait until they are polled ([quest.md](quest.md#client-behaviour-on-the-quest)).

The lobby is the `lobby` feature of `kestrel-client`, not a crate of its own. The painter uses the renderer's Vulkan device, buffers and read backs, which are private to `kestrel-client`. The state drives `kestrel_client::Client`, `discovery` and `settings`, so a separate crate would depend on `kestrel-client` while `kestrel-client`'s headset test needs the screens. Builds without the feature have no egui. The driver also needs the `openxr` feature. `kestrel-client-linux` and `kestrel-client-android` turn both on.

The painter is the spike's ([spikes/headset-lobby.md](spikes/headset-lobby.md)). It shares `xr/memory.rs` with the eye renderer: mapped buffers, read backs and the conversion of swapchain pixels to sRGB.

## Tests

```sh
nix develop --command cargo nextest run -p kestrel-client --features lobby,openxr lobby
```

- The state machine runs against a stand-in transport that carries out the lobby's commands and reports scripted connection states: pairing to streaming to Disconnect, a PC that does not answer, one that refuses the headset, a lost link that resumes, settings changed during a stream, and an older PC.
- `every_screen_renders_to_a_png` runs each screen of the design through the egui frames with a scripted controller ray, draws the output with a CPU rasterizer that blends as the painter does, and checks the panel's fill and its clear corners. With `KESTREL_LOBBY_SHOTS=DIR` it keeps the PNGs.
- The ray tests cover hits, misses, turned panels, the panel facing the head, trigger hysteresis, the owner hand, scrolling and the ray's quad. Address, `lobby.json` and driver tests cover the rest.
- The driver's connector carries the lobby's commands to a transport server on loopback: an address typed on the pad pairs with the code the lobby shows, the session starts, and Disconnect ends it on the PC.

`lobby_screens_on_the_headset` is ignored by default: it needs an OpenXR runtime. It draws every screen with the Vulkan painter into the panel's swapchain, submits the quad, reads the image back, compares it with the CPU render and, with `KESTREL_LOBBY_SHOTS`, saves it. Then it times 300 frames each of a still settings page, the searching list and a pointer sweeping the panel. On the desktop, run it with `monado-service` as `crates/kestrel-client-linux/tests/openxr.rs` does, and on the Frame from `cargo xtask frame-tests` ([frame.md](frame.md#test-the-renderer-on-the-frame)):

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client --ignored --exact xr::panel::tests::headset::lobby_screens_on_the_headset --nocapture
```

## Measurements

Steam Frame, SteamVR/OpenXR 2.19.4, Turnip, inside SLR4, headset not worn so the session stayed `SYNCHRONIZED`, release build of `lobby_screens_on_the_headset`. CPU time is egui's run and tessellation, copying meshes and textures, recording and submitting, for the frames that drew. Times in ms, median / p95 / max; the maxima include the first frame, which builds the font atlas:

| 300 frames of | Drawn | CPU | GPU | Fence wait |
|---|---|---|---|---|
| Settings, pointer still | 3 | 0.278 / 9.205 / 9.205 | 0.396, one sample | 0.012 / 0.109 / 0.109 |
| PCs, searching | 300 | 0.412 / 0.674 / 6.997 | 0.367 / 0.369 / 1.243 | 0.014 / 0.027 / 0.253 |
| PCs, pointer sweeping | 300 | 0.475 / 0.678 / 6.551 | 0.342 / 0.366 / 0.436 | 0.014 / 0.022 / 0.127 |

All 300 frames of the searching list drew, so the unworn session's frames came more than 33 ms apart. At 90 Hz the rings would draw in about every third frame; that was not measured. On every screen, 3,605 to 5,329 of the 1,024,000 pixels read back differed from the CPU render by more than 2 of 255, at most by 50, all at edges. The Frame's read backs and those from Monado on an RX 9070 XT differed in less than one pixel per screen, as ImageMagick counts them at 1% fuzz.

`kestrel-client` for the Frame, stripped with `llvm-strip`: 6,756,616 bytes before the lobby and 9,769,800 with it (+3,013,184).

In lobby mode on the Frame, the client listed `[OPAQUE, ALPHA_BLEND]` as blend modes, ran 25 s with Passthrough on, so with `ALPHA_BLEND` in each `xrEndFrame`, and logged no error. It found a PC advertising on the LAN 0.15 s after the OpenXR session was synchronized.

## Differences from the design renders

- There is no PC audio setting. The client plays the PC's audio whenever the PC sends it.
- The Audio buffer row has the "Next stream" tag, because the audio buffer is set up when a connection starts.
- 10-bit color is always dimmed with "This headset has no 10-bit decoder": the client decodes H.264 and H.265 only.
- The in-stream menu's third box is the PC's bitrate setting, labelled "Bitrate limit" in adaptive mode. The client does not measure the bitrate it receives.
- The in-stream menu is centred on the panel.
- The refresh rate row has no "Next stream" tag, since the rate changes at once.
- Eye resolution is a stepper with a Native button in place of the four presets ([Advanced, eye resolution](#screens)).
- Segments, stepper buttons, switches and the number pad's keys show the hover outline too.
- The "Default port" hint and the menu's last line use the secondary text colour, #aab1b6. In the design's #80878d they reach only 2.6:1 when a white room or game frame shows through the panel.

## Not done

- Nobody wore the headset, so the panel's size and distance, text legibility, the ray, the pointer and passthrough were not seen in the display, and no click came from a real controller. The scripted rays in the tests go through the same code.
- Connecting, pairing and streaming from the lobby on the Frame were not tried, since they need a click. The loopback test covers them on the desktop.
- The haptic tick was not felt; SteamVR ignores vibrations while the session is not focused.
- PCs paired before but not advertising do not appear in the list; enter them with Add Manually.
- No screen reader or other accessibility API reaches the panel.
