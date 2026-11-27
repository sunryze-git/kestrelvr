# Headset lobby

The lobby is what the headset shows before and around a stream: the PCs on the network, pairing, connecting, the stream settings and, during a stream, a menu and the apps the PC can start. `kestrel-client --openxr` without a server starts in it ([client.md](client.md#lobby)). The screens follow design direction A2, whose renders are in [images/lobby](images/lobby).

## Screens

| Screen | Design | Shows |
|---|---|---|
| PCs | [1-pcs](images/lobby/1-pcs.png) | The PCs that advertise over mDNS. Paired ones first with Paired and Connect, then Not paired with Pair, then Incompatible ones dimmed, with which side needs a newer KestrelVR and the PC's protocol version. A PC the headset reaches over more than one network shows its [links](#links). A "Searching for PCs" row with growing rings ends the list. Add Manually is at the top right. |
| PCs, two links | [1c-pcs-links](images/lobby/1c-pcs-links.png) | Under the PC's name, Fastest and up to three links, each with its address and response time. |
| PCs, none found | [1b-pcs-empty](images/lobby/1b-pcs-empty.png) | Only the searching row, which says "Turn on Advertise on the Network in the PC's KestrelVR settings, or add the PC by its address.", and Add Manually as the primary button. If browsing cannot start, the row says "Cannot search for PCs" and why. |
| Pairing | [2-pairing](images/lobby/2-pairing.png) | "Pair with *PC*", the six digits of the code in wells, two steps ("On *PC*, open the KestrelVR Dashboard or run `kestrel pair`." and "Enter this code."), "Code expires in 1:42" counting down from 2 minutes, and Cancel. |
| Connecting | [3a-connecting](images/lobby/3a-connecting.png) | "Connecting to *PC*" with the address and Cancel. After a lost link during a stream, or when KestrelVR stops on the PC, it says "Reconnecting to *PC*" for about 30 s. |
| PC not answering | [3b-unreachable](images/lobby/3b-unreachable.png) | "*PC* is not answering" after 15 s without an answer: "No reply from *address*. On the PC, check that:" `kestrel status` shows the server running, and the firewall lets in the TCP port. Try Again. |
| PC refused this headset | [3c-refused](images/lobby/3c-refused.png) | "*PC* refused this headset" when the PC has no key for it, with "It has no key for this headset. Pair again to connect." Pair Again. |
| UDP blocked | [3d-udp-blocked](images/lobby/3d-udp-blocked.png) | "Cannot stream from *PC*" when the PC answers but no datagrams pass on the first connection: "UDP port *port* is blocked, most likely by the PC's firewall. Allow it there, then connect again." Try Again. |
| PC ended the stream | [3e-ended-by-pc](images/lobby/3e-ended-by-pc.png) | "*PC* closed the connection" with the PC's reason, such as an eye it cannot encode or Disconnect on the PC. Try Again. |
| Other errors | | The same layout with the cause: pairing failed, with the PC's reason, the PC is busy with another headset, another headset took over, the PC runs another major version, the PC did not prove its key, the key could not be saved, KestrelVR stopped on the PC and did not come back, or the stream stopped. Try Again or Pair Again where either helps. |
| Settings | [4-settings](images/lobby/4-settings.png) | Stream: refresh rate, bitrate per eye in steps of 10 Mbit/s, microphone. Headset: passthrough. Advanced at the top right. |
| Settings, bitrate chosen | test render `4j-settings-bitrate-chosen` | Until a bitrate is chosen on the headset, the row says "For each eye. The PC's default." Once one is chosen, PC Default appears left of the stepper. A chosen bitrate makes the row say "For each eye. The most in adaptive mode." PC Default clears the choice from `stream-settings.json`, so later streams start at the PC's bitrate. During a stream it also asks the PC for more than any PC allows, which the PC answers with the bitrate its stream started with. |
| Settings, bitrate limit | test render `4i-settings-bitrate-limit` | During a stream, if the bitrate chosen on the headset is above the one the PC streams at, the PC's `bitrate` setting holds it there ([server.md](server.md#settings)). A PC whose `bitrate` is `auto` allows the stepper's whole range. The bitrate row then says "*PC* allows at most *N* Mbit/s." and its + button is off. |
| Settings, fixed rate | test render `4e-settings-fixed-rate` | Where the runtime lists fewer than two refresh rates, the refresh rate row shows the display's rate with "Set in SteamVR's settings for kestrel-client" under it, or "Set by *runtime*" for another runtime, and no control. |
| Advanced | [4b](images/lobby/4b-advanced.png), [4c](images/lobby/4c-advanced-scrolled.png), [4d](images/lobby/4d-advanced-older-pc.png) | Video: codec (Automatic, H.264, H.265, AV1; a codec the PC lacks is dimmed), 10-bit color (On, Off; On by default, asking the PC for 10-bit or 8-bit; the row is dimmed and shows Off with "This headset cannot play 10-bit video" or "*PC* streams 8-bit only" where one side has no 10-bit codec, or with "10-bit failed on this headset, so it streams 8-bit" after the client fell back to 8-bit ([client.md](client.md#10-bit-pictures)), eye resolution, foveated encoding (Off, Light, Medium, Strong; Medium by default, and a PC before protocol 1.6 dims it), foveation region (its size at full detail and whether eye tracking is on, with Adjust, which opens [Foveation calibration](#foveation-calibration); a PC before protocol 1.7 dims it). Bitrate: mode, minimum bitrate. Network: pacing, minimum and maximum error correction, in steps of 5%. Audio: audio buffer, in steps of 10 ms. Headset: performance (Saver, Low, High, Boost; High by default), the `XR_EXT_performance_settings` level asked for in the CPU and GPU domains, dimmed with "This headset's runtime sets its own performance level" where the runtime lacks the extension. Meta's runtime treats Boost as High. Reset Advanced Settings. The page scrolls with the thumbstick. |
| Advanced, eye resolution | test renders `4f-advanced-eye-size-limit`, `4g-advanced-recommended-size`, `4h-advanced-below-native` | The eye resolution row shows the pixels per eye in a stepper that moves in 5% steps from 50% to 200% of the base. Once another size is chosen, Native appears to its left and returns to 100%. The base is the panel's native size, or the runtime's recommended size where the client cannot read the panel ([client.md](client.md#eye-size)); the button then says Recommended. The line under the name gives the share and the base, such as "115% of the panel's native size". Each side is rounded to a multiple of 8 pixels. If the PC last streamed a smaller size than the headset asked for, because its encoder takes no more at that refresh rate, and the size chosen now is also larger, the line says "*PC* encodes at most *width* × *height*" instead. |
| Foveation region | [8](images/lobby/8-foveation-region.png), [8b](images/lobby/8b-foveation-region-before-stream.png) | [Foveation calibration](#foveation-calibration): "Look at the dot, then change the size until the shaded area covers what you see sharply.", a line on eye tracking and what the page can show, then Size, Up and down, Left and right, and Reset. |
| Add Manually | [6](images/lobby/6-add-manually.png), [6b](images/lobby/6b-add-manually-invalid.png) | IP address and port fields, a number pad with a dot, backspace, Clear and Next Field, and Connect. The fields start with the address entered last. A part over 255, a fifth part or a port outside 1 to 65535 turns the field red, names the rule and disables Connect. An empty port is 9770. |
| In-stream menu | [5-in-stream](images/lobby/5-in-stream.png) | "Streaming from *PC*", the median time over the last second from a frame's first packet reaching the headset to its display, the display's refresh rate as the render loop measures it, and the bitrate, then Disconnect, Apps where the PC offers apps (test render `5b-in-stream-apps`), Settings and Resume. During a stream, Settings has a back button to the menu instead of the PCs and Settings switcher. |
| Apps | test renders `9-apps`, `9b-apps-starting`, `9c-apps-failed`, `9d-apps-empty` | [Apps](#apps): "Apps on *PC*" with a Menu back button, a line on what runs, and a row per app with its name, "Steam game" or "App", and Start. While an app starts, its row says "Starting…". A failed start shows the PC's reason in red above the list. Without apps, one row says "No apps found" and how to add one. |

Settings marked "Next stream" apply when the next stream starts: codec, 10-bit color, eye resolution, microphone and audio buffer. The other stream settings, apart from the refresh rate, are asked for at once during a stream ([protocol.md](protocol.md) section 4.9), and the page then shows the PC's answer. A row the PC cannot take stays, dimmed, with the reason: "Needs a newer KestrelVR on *PC*" for a PC of protocol 1.3, "*PC* supports only H.265" under the codec, "Adaptive mode only" for the minimum bitrate in fixed mode. The PC the settings pages describe is the one streaming, or else the one streamed from last. Before the first stream, no row is dimmed for a PC. A bitrate nobody chose shows the PC's default for the display's refresh rate: 60 Mbit/s at 90 Hz and 80 at 120 Hz. Raising the minimum error correction above the maximum raises the maximum with it, and the other way round.

The refresh rate is the headset's: choosing one switches the display at once, and a PC of protocol 1.5 follows it during the stream ([client.md](client.md#display-rate)). With an older PC, which sets the display to the rate it streams at, the row is dimmed with "Needs a newer KestrelVR on *PC*". The lobby offers the rates the runtime lists, with the display's rate selected. SteamVR on the Frame lists only the rate it displays at, refused a request for 90 Hz while it displayed 120 Hz, and sets the rate per app in its own settings ([frame.md](frame.md#steamvr-settings-per-binary-name)).

## Links

A PC on two of the headset's networks, such as the router's and the Steam Frame's own Wi-Fi, advertises on both. The lobby lists it once, with one link for each of the headset's network interfaces. While the PC list shows, the lobby times three TCP connections to each address about every 2 s and keeps the fastest. A link's response time is the median of its last five measurements. A link that misses two in a row is left out.

With Fastest selected, Connect takes the link with the lowest response time. A link the user chooses is saved for that PC by its network interface, because addresses change. While that link is not there, Connect takes the fastest. A running stream stays on the link it started on.

A PC entered by address is matched to a paired PC as [security.md](security.md#keys-on-disk) describes, so a new address shows no code.

## Apps

A PC of protocol 1.12 or later sends the apps it can start ([protocol.md](protocol.md) section 4.13, [server.md](server.md#apps)). While no app runs on the PC, the Apps page takes the place of the empty stream, so the headset shows what to start instead of black. Start asks the PC for the app. Once an app connects, the page goes and the app shows. The page's Menu button opens the in-stream menu, whose Resume returns to the page while nothing runs. The menu's Apps button opens the page at any time, to start another app, such as WayVR over a game. Opened from the menu, it closes when a new app connects. While the page shows, the PC sees the controllers at rest, as with the menu.

## Foveation calibration

The Foveation Region page sets the foveation band's size and the fixed center it holds without eye tracking. Both are headset settings, kept in `stream-settings.json` as `fovea-thousandths` and `fixed-gaze-decidegrees` ([client.md](client.md#stream-settings)). During a stream with a PC of protocol 1.7, each change goes to the PC at once and applies from its next frame ([session.md](session.md#foveation)). The daemon has no setting for them. `kestrel status` and the dashboard show the size and whether the band follows the eyes.

- Size is the share of the view's width and height kept at full detail, 20% to 50% in steps of 2%, 30% by default. A band wider than its side's half of the encoded picture cannot be kept whole, so Light allows at most 40% and Strong 35%. The + button stops there, and the line under Size says "Strong foveated encoding fits at most 35% of the view" when the share in effect or chosen holds it back. A size saved with a weaker share stays saved, and the PC narrows it for a stronger one.
- Up and down, and Left and right, move the fixed center up to 15 degrees from straight ahead in steps of one degree, for people who look slightly down or aside at rest.
- Reset returns both to their defaults. Reset Advanced Settings does too.

During a stream whose frames carry the warp, the headset's renderer tints each eye's full-resolution band green and puts a white dot at its center ([client.md](client.md#foveation)). The tint is drawn from the warp in each frame's metadata, so it shows the band the PC encoded for that eye. While the page is open, the client does not send the gaze, so the PC moves the band to the fixed center: it starts 200 ms after the last gaze and is 95% of the way there about 450 ms later, and the dot stays where the user is told to look. The page says "Eye tracking: on. In the stream the region follows your eyes." on a headset whose runtime tracks the eyes with a PC that takes the gaze, and "Eye tracking: not available on this headset" otherwise. With a PC before protocol 1.7 it says the PC needs a newer KestrelVR, and the rows are dimmed. The panel then sits 44 degrees below the head's height and tilts back to face it, so its top edge stays below the largest band Light foveated encoding allows in Monado's 100-degree views. The grip does not move it there. When the page closes or the stream ends, the panel goes back to its usual place, where the grip last left it if it was moved. A fixed center moved down can still bring the band's lower edge behind the panel.

Without a stream the page says "Start a stream to see the region. Changes here apply to the next stream." and the panel stays in its usual place, where the grip can move it. The lobby does not draw the band itself, because only the PC's frames know each eye's field of view and warp. A stream without foveated encoding has no band, and the page says to choose Light, Medium or Strong and start a new stream.

## Input

The aim ray of the hand that last pulled its trigger or grip is the pointer; the right hand has it at first. Where the ray meets the panel, a white dot shows it, and the ray is drawn from the controller to the panel, or 0.6 m when it misses. The trigger clicks above 0.7 and lets go below 0.3. A press may move 24 points and still click. Pulling the thumbstick back scrolls down, up to 1400 points a second. Moving onto another control gives a 10 ms tick on that hand.

Pulling the grip past 0.7 picks the panel up if the trigger is up and the ray is on what the panel draws, which on the in-stream menu is the card. During a stream it does not pick up the Foveation Region page ([Foveation calibration](#foveation-calibration)). The hand gets a tick and a white outline shows round the panel (test render `8-pcs-held`). The point that was under the ray stays under it at the same distance, and the panel turns to face the head, tilting up or down by at most 45°. The thumbstick moves the held panel along the ray at up to 1 m a second, away when pushed forward. It takes the panel no nearer than 0.5 m and no farther than 4 m, and leaves a panel picked up outside that range where it is until moved into it. The grip lets go below 0.3. The grip never clicks, and controls get no pointer while the panel is held. A trigger still held when the grip lets go clicks nothing until it is released. The grip is the Touch controller profile's `squeeze/value`. The simple controller profile has no grip.

While the OpenXR session is `VISIBLE` without input focus, as when SteamVR's own menu is open, the runtime keeps the controllers and the panel gets no input. A line then says "SteamVR has the controllers. Close the SteamVR menu to use KestrelVR.", or "*runtime* has the controllers. Close its menu to use KestrelVR." on another runtime. It takes the place of the header, whose controls get no input then, and on the in-stream menu it sits below the card (test render `7-steamvr-menu`).

The left menu button opens and closes the in-stream menu. The PC never gets it, and while the menu is open the PC sees both controllers at rest: no buttons, triggers or thumbsticks. Head and controller poses still go to the PC.

## Panel

The screens are laid out on 1280 by 800 egui points, one point to a pixel of the design renders. The panel draws them at 1.25 pixels per point into a 1600 by 1000 pixel swapchain. It is shown as an `XrCompositionLayerQuad` 1.3 m wide and 0.81 m tall, 1.3 m in front of the head at its height, turned to face it. That spans 53° by 35°, at 30 pixels per degree. The Steam Frame shows about 21 on average, 2160 pixels over about 105°. The smallest controls, 72 points tall, are 73 mm or 3.2° there. It is placed when the head is first tracked and each time the panel appears again, such as when the menu opens. A panel moved with the grip stays where it was put. When it appears again, it takes the same place relative to the head's position and heading, the head's turn about the vertical, so the menu opens where it was left even after the player turned. The place lasts until the client exits. The ray is a second quad, 4 mm wide, turned about the ray to face the eye.

The panel draws only when something changed: the connection, the list, a setting, pointer input, or an animation that is due. The searching rings and the spinner draw every 33 ms, and the pairing countdown once a second. In frames between, the quad keeps showing the image released last. A draw is submitted without waiting for the GPU. The next draw first waits for the previous draw's fence.

The panel's background is 95% opaque, at alpha 242 of 255. Its text, rows and controls are opaque. The in-stream menu's card is 96% opaque in the middle, where its shadow lies under it. With Passthrough on and `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND` in the runtime's list for the view configuration, frames without the stream use that mode, and the room shows through the panel's background and around it. SteamVR on the Frame lists it. A connection from the lobby then asks the PC for each frame's alpha, and the stream's frames that an app alpha-blends show the room too ([passthrough.md](passthrough.md)). Otherwise, and in every other frame with the stream, the mode is `OPAQUE`. The background then shows the stream, or black without one. The quads have `XR_COMPOSITION_LAYER_BLEND_TEXTURE_SOURCE_ALPHA_BIT`. Their colours are premultiplied by alpha, so `XR_COMPOSITION_LAYER_UNPREMULTIPLIED_ALPHA_BIT` is off.

Text is Adwaita Sans, the face of the GNOME desktop and the dashboard, at weights 400 and 700 of its variable font, with Adwaita Mono for commands. They are read at start from `/run/host/fonts/Adwaita`, where Steam Linux Runtime 4 shows SteamOS's own fonts (checked on SteamOS 0.5.10). Elsewhere the lobby falls back to DejaVu Sans, DejaVu Sans Bold and DejaVu Sans Mono in `/usr/share/fonts/truetype/dejavu`, where the runtime ships them (checked in platform 4.0.20261021.265997). `KESTREL_FONT_DIR` names one directory to read either set from instead. The Nix dev shell sets it to its `adwaita-fonts`. Fonts that are not files in a directory, such as APK assets, are passed to `Fonts::from_bytes` as the bytes of the three DejaVu files. egui's own fonts are left out of the build. Without either set, lobby mode exits with an error that names the variable.

## Choices kept

The lobby saves the stream settings in `stream-settings.json` ([client.md](client.md#stream-settings)) and its own choices in `lobby.json`, both in the client's config directory:

| Key | Default | Meaning |
|---|---|---|
| `passthrough` | `true` | Show the room behind the panel and behind apps that alpha-blend their frames |
| `microphone` | `false` | Offer the microphone to the PC |
| `audio-buffer-ms` | `30` | How far audio plays behind the newest packet, 10 to 500 |
| `performance` | `sustained-high` | The CPU and GPU performance level: `power-savings`, `sustained-low`, `sustained-high` or `boost` |
| `manual-address` | none | The address last entered in Add Manually |
| `links` | none | The network interface chosen for each PC, by the fingerprint of the PC's key |

Unknown keys are ignored and missing ones take the default.

## Code

| Part | Where |
|---|---|
| State: the connection, the list, the choices and the commands for the application | `crates/kestrel-client/src/lobby/model.rs` |
| A PC's links and which one Connect takes, their response times | `lobby/pc.rs`, `lobby/meter.rs` |
| Screens, laid out at the design's pixel positions | `lobby/screens/`, with colours and controls in `lobby/kit.rs`. The Apps page is `screens/apps.rs` |
| Rays to panel points, the pointer's owner, scrolling, moving the panel, the ray's quad | `lobby/input.rs` |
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

- The state machine runs against a stand-in transport that carries out the lobby's commands and reports scripted connection states: pairing to streaming to Disconnect, a PC that does not answer, one that refuses the headset, a lost link that resumes, settings changed during a stream, an older PC, and the Apps page showing while no app runs, starting an app, and closing when one connects.
- `every_screen_renders_to_a_png` runs each screen of the design through the egui frames with a scripted controller ray, draws the output with a CPU rasterizer that blends as the painter does, and checks the panel's fill and its clear corners. With `KESTREL_LOBBY_SHOTS=DIR` it keeps the PNGs.
- The ray tests cover hits, misses, turned panels, the panel facing the head, trigger hysteresis, the owner hand, scrolling and the ray's quad. Address, `lobby.json` and driver tests cover the rest.
- The driver's connector carries the lobby's commands to a transport server on loopback: an address typed on the pad pairs with the code the lobby shows, the session starts, and Disconnect ends it on the PC.
- The grip tests move a held panel with scripted rays and check that the held point stays on the ray at its distance, that the panel faces the head and tilts at most 45°, that the thumbstick moves it along the ray, and that neither the grip nor a trigger pulled while holding clicks. A moved in-stream menu, closed and opened again after a quarter turn of the head, comes back turned with it.

`lobby_screens_on_the_headset` is ignored by default: it needs an OpenXR runtime. It draws every screen with the Vulkan painter into the panel's swapchain, submits the quad, reads the image back, compares it with the CPU render and, with `KESTREL_LOBBY_SHOTS`, saves it. Then it times 300 frames each of a still settings page, the searching list and a pointer sweeping the panel. On the desktop, run it with `monado-service` as `crates/kestrel-client-linux/tests/openxr.rs` does, and on the Frame from `cargo xtask frame-tests` ([frame.md](frame.md#test-the-renderer-on-the-frame)):

```sh
~/.local/share/Steam/steamapps/common/SteamLinuxRuntime_4-arm64/run -- \
  ./kestrel-client --ignored --exact xr::panel::tests::headset::lobby_screens_on_the_headset --nocapture
```

## Measurements

Steam Frame with the panel at 1280 by 800 pixels, SteamVR/OpenXR 2.19.4, Turnip, inside SLR4, headset not worn so the session stayed `SYNCHRONIZED`, release build of `lobby_screens_on_the_headset`. CPU time is egui's run and tessellation, copying meshes and textures, recording and submitting, for the frames that drew. Times in ms, median / p95 / max; the maxima include the first frame, which builds the font atlas:

| 300 frames of | Drawn | CPU | GPU | Fence wait |
|---|---|---|---|---|
| Settings, pointer still | 3 | 0.278 / 9.205 / 9.205 | 0.396, one sample | 0.012 / 0.109 / 0.109 |
| PCs, searching | 300 | 0.412 / 0.674 / 6.997 | 0.367 / 0.369 / 1.243 | 0.014 / 0.027 / 0.253 |
| PCs, pointer sweeping | 300 | 0.475 / 0.678 / 6.551 | 0.342 / 0.366 / 0.436 | 0.014 / 0.022 / 0.127 |

All 300 frames of the searching list drew, so the unworn session's frames came more than 33 ms apart. At 90 Hz the rings would draw in about every third frame; that was not measured. On every screen, 3,605 to 5,329 of the 1,024,000 pixels read back differed from the CPU render by more than 2 of 255, at most by 50, all at edges. The Frame's read backs and those from Monado on an RX 9070 XT differed in less than one pixel per screen, as ImageMagick counts them at 1% fuzz.

The panel at 1600 by 1000 pixels was not measured on the Frame. On the desktop, with `monado-service` and its null compositor on an RX 9070 XT, two runs of the same test at each size gave GPU medians of 0.042 ms at 1280 by 800 and 0.057 ms at 1600 by 1000 for the searching list, and 0.040 and 0.054 ms for the sweeping pointer, 1.36 times. A third run at the larger size gave 0.028 ms, so these medians are noisy. CPU medians stayed between 0.17 and 0.26 ms at both sizes. On the Frame, the spike's 1920 by 1200 panel took 2.05 times the GPU time of 1280 by 800 for 2.25 times the pixels ([headset-lobby.md](spikes/headset-lobby.md)). The same ratio per pixel, 1.5 times for 1.56 times the pixels, would put the Frame's GPU time at about 0.55 ms for the searching list and 0.51 ms for the sweeping pointer, up from 0.34 and 0.37 ms at 1280 by 800. At 1600 by 1000, with the background at 90% opacity, 3,257 to 5,651 of the 1,600,000 pixels read back differed from the CPU render by more than 2 of 255, at most by 71.

`kestrel-client` for the Frame, stripped with `llvm-strip`: 6,756,616 bytes before the lobby and 9,769,800 with it (+3,013,184).

In lobby mode on the Frame, the client listed `[OPAQUE, ALPHA_BLEND]` as blend modes, ran 25 s with Passthrough on, so with `ALPHA_BLEND` in each `xrEndFrame`, and logged no error. It found a PC advertising on the LAN 0.15 s after the OpenXR session was synchronized. On a worn Frame the room showed behind the lobby only while SteamVR's Room View was on, and the background was black with it off ([results/frame-worn-2.md](results/frame-worn-2.md#passthrough-in-the-lobby)).

## Differences from the design renders

- There is no PC audio setting. The client plays the PC's audio whenever the PC sends it.
- The Audio buffer row has the "Next stream" tag, because the audio buffer is set up when a connection starts.
- The in-stream menu's third box is the PC's bitrate setting, labelled "Bitrate limit" in adaptive mode. The client does not measure the bitrate it receives.
- The in-stream menu is centred on the panel.
- The refresh rate row has no "Next stream" tag, since the rate changes at once.
- Eye resolution is a stepper with a Native button in place of the four presets ([Advanced, eye resolution](#screens)).
- The bitrate stepper has a PC Default button ([Settings, bitrate chosen](#screens)).
- Segments, stepper buttons, switches and the number pad's keys show the hover outline too.
- Buttons other than the primary one, the number pad's keys and the address fields have a 1.5 pixel edge in #80878d, and the switch's off track is #7b8288. Against the rows and wells behind them, these reach the 3:1 that WCAG 1.4.11 asks of controls. The primary button's hover is a darker green, #076a4b, so its white text keeps 6.6:1.
- The port field's "Default: 9770" hint and the menu's last line use the secondary text colour, #aab1b6, in place of the design's #80878d. The panel holds linear colour and blends in linear light, so a white room or game frame behind the panel's background lifts it to mid grey. There, text in #eef0f1 reaches 7.7:1, #aab1b6 4.0:1 and #80878d 2.4:1. Over black they reach 13.3:1, 7.0:1 and 4.2:1. Text on rows and controls keeps its contrast.

## Not done

- On a worn Frame, the fovea and the fixed gaze were changed from the calibration during a stream, and the band followed the eyes ([results/frame-worn.md](results/frame-worn.md)). Whether the tint, the dot and the lowered panel look right was not checked. The renderer test draws the tint on a desktop GPU.
- The panel's size and distance, text legibility, the ray, the pointer and passthrough were not assessed in the one worn run. Clicks from a real controller connected and changed settings there. The grip was not tried. The scripted rays in the tests go through the same code.
- Connecting and streaming from the lobby worked on the worn Frame. Pairing was not tried there, since the Frame was already paired. The loopback test covers it on the desktop.
- The haptic tick was not felt; SteamVR ignores vibrations while the session is not focused.
- PCs paired before but not advertising do not appear in the list; enter them with Add Manually.
- No screen reader or other accessibility API reaches the panel.
