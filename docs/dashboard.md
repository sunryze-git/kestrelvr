# Dashboard

`kestrel-dashboard` is the desktop client of `kestrel-server` ([server.md](server.md)), in GTK 4 with libadwaita through `gtk4-rs` ([architecture.md](architecture.md) section 16). It uses the same D-Bus API as the `kestrel` CLI, and every control that acts on the daemon is also a `kestrel` command. Copy Key and `--page` only affect the desktop: `kestrel devices --json` prints the keys. Closing it does not stop the session.

![The status page while a headset streams](images/dashboard-status.png)

The screenshot uses sample telemetry and a pending pairing request.

## Running

Open **KestrelVR Dashboard**. It connects to the running server or starts it once. Closing the window leaves the server running. **Stop Server** at the bottom of Status stops it, and asks first while a headset or an app uses it. If the server stops, choose **Start Server** to reconnect.

For a development build, [build the session](server.md#running) and set `KESTREL_SESSION` to its absolute path. Build the server next to the dashboard before the first launch.

```sh
nix develop --command cargo build -p kestrel-server
export KESTREL_SESSION="$PWD/build/session/kestrel-session"
nix develop --command cargo run -p kestrel-dashboard
nix develop --command cargo run -p kestrel-dashboard -- --page headsets
```

`--page` opens `status`, `headsets`, `apps`, `settings` or `vr-view`. Older links to `pairing` and `devices` open Headsets. A second start raises the window that is already open, on the page it names. The dashboard needs GTK 4.16, libadwaita 1.6 and GLib 2.80 or later.

To add it to the desktop's application menu with a build from this tree:

```sh
nix develop --command cargo build --release -p kestrel-dashboard
install -Dm755 target/release/kestrel-dashboard ~/.local/bin/kestrel-dashboard
install -Dm644 crates/kestrel-dashboard/data/io.github.sunryze_git.KestrelVR.Dashboard.desktop -t ~/.local/share/applications
install -Dm644 crates/kestrel-dashboard/data/io.github.sunryze_git.KestrelVR.Dashboard.svg -t ~/.local/share/icons/hicolor/scalable/apps
```

The desktop file's "Pair a Headset" action opens Headsets. The application id, `io.github.sunryze_git.KestrelVR.Dashboard`, names the desktop file and the icon, which a Wayland compositor matches to the window.

## Pages

| Page | Shows | Controls | `kestrel` command |
|---|---|---|---|
| Status | Session state, errors, latency, frame rate, video sent and packet loss. Frame latency divides the median frame into four stages. Measured stages shows medians and 99th percentiles. Stream details includes the negotiated settings, network and recovery statistics and PC status. | Disconnect, Stop Server | `kestrel status --watch`, `kestrel disconnect`, `kestrel stop` |
| Headsets | Pending requests above the paired list, with a badge on the tab and a Streaming label on the active headset | Enter a six-digit code or reject a request. Each headset's menu offers Copy key and Unpair with confirmation. | `kestrel pair`, `kestrel pair stop`, `kestrel pair reject ID`, `kestrel devices`, `kestrel devices revoke DEVICE` |
| Apps | The apps the PC can start ([server.md](server.md#apps)), with their source, which of them start by themselves, and which are starting | Start and an Autostart switch on each app, Remove on an added app, and a form that adds an app by name and command | `kestrel apps`, `kestrel apps start ID`, `kestrel apps autostart ID on` or `off`, `kestrel apps add NAME COMMAND`, `kestrel apps remove ID` |
| Settings | PC name, discovery, microphone access, finger tracking and OpenXR runtime. Advanced holds the listen address and UDP ports. Choose bitrate, codec, color and foveation on the headset. | Apply an entry with Enter or the apply button, reset a field, change a switch, make KestrelVR the default runtime or restore the previous one | `kestrel config set KEY VALUE`, `kestrel config reset KEY`, `kestrel runtime make-default`, `kestrel runtime restore` |
| VR View | One eye from the session's `kestrelvr.view` PipeWire node | Left eye, Right eye, Pop out | `kestrel config set view-eye left` or `right`. `kestrel view snapshot PATH` saves one frame. |

The statistics come from the `Telemetry` property ([server.md](server.md#telemetry)) and change about once a second. The stream's settings come from the `StreamSettings` property ([server.md](server.md#stream-settings)). The band's size and fixed center are the headset's settings, chosen in its lobby ([lobby.md](lobby.md)), so the dashboard and `kestrel` show them without a control. Medians of different stages do not add up exactly, so each segment of the bar is the difference between two medians, and 0 when the later median is the smaller one.

While the dashboard is open, a headset can ask to pair at any time ([server.md](server.md#pairing)). A request that arrives while Status is open switches to Headsets, with the cursor in the code field. On the other pages a toast names the headset, and the Headsets tab shows a badge. A request waits 2 minutes for its code. With a server that lacks `AcceptPairingRequests`, Status and Headsets show Pair a Headset, which turns pairing on for 5 minutes, and Headsets shows Stop pairing.

While KestrelVR is not the default OpenXR runtime ([server.md](server.md#runtime-switching)), a banner under the header bar says "Kestrel is currently not the default OpenXR runtime." with a Make Default button, on every page. The banner goes away once the daemon reports KestrelVR as the default, also when another program made the change.

![Headsets with the OpenXR runtime banner](images/dashboard-runtime-banner.png)

Start works whenever the session runs, with or without a headset. The app's button says Starting until the app connects. If the start fails while the Apps page is open, the daemon's reason appears as a toast. Status shows it too. Without apps, the page says how to get one. With a server that lacks `AppList`, it asks for a server restart.

When a control fails, the daemon's error message appears as a toast at the bottom of the window, wrapped over as many lines as it needs. A call that gets no answer within 25 s fails with a message that says so.

Other states take the whole window:

| State | Window |
|---|---|
| Connecting to the daemon | A spinner |
| `kestrel-server` not on the bus | The startup error, if any, and a Start Server button. The window also connects if the server starts elsewhere |
| `kestrel-server` on the bus but not answering within 25 s | The window keeps trying to reach the same server |
| No session bus | The error, and that the dashboard has to run in a desktop session |

With no headset paired, the status page and Headsets say so and tell the user to open KestrelVR on the headset and choose this PC.

## VR View

The VR View page reads `kestrelvr.view` only while it is the open page and the window is shown, and the pop-out window reads it while it is open. The session scales a frame for the node only while something reads it ([view.md](view.md#session)). The page and the pop-out share one PipeWire stream, and the frames are copied into GTK textures on the stream's thread. When the GTK main loop falls behind, frames are dropped.

| State | Page and pop-out |
|---|---|
| No app runs in the session, from the daemon's `Apps` and `State` | "No VR app running" |
| Linked to the node, no frame yet | A spinner |
| An app runs and the session publishes no `kestrelvr.view` node | The `journalctl` command for the session's log, which says why, and that restarting `kestrel-server` starts a session that tries again |
| The PipeWire stream failed, or PipeWire is not running | The error, with Try Again, which starts a new stream |
| Frames arrive | The frame. On the page, a line naming the node for recorders, the Left and Right eye buttons and Pop Out |

Pop Out opens a "VR View" window, 960x540 by default, or raises it when it is open. It is a normal top-level window rather than a dialog of the main window, so a screen recorder's window capture lists it. F11, a double click on the frame or the header bar's fullscreen button makes it fullscreen and hides the header bar, so a window capture shows only the frame on black, and Escape, F11 or a double click leaves fullscreen. Closing the main window closes the pop-out. A second start of the dashboard raises the main window, also while the pop-out has the focus.

The picture's accessible name is "Headset view", and each change of state is sent to screen readers as an announcement.

## Keyboard

| Keys | Action |
|---|---|
| Alt+1 to Alt+5 | Status, Headsets, Apps, Settings, VR View |
| Alt and the underlined letter | The page or button with that letter, such as Alt+M for Make Default, or Alt+L and Alt+R for the VR View page's Left and Right. Where several buttons share it, such as Reject on two requests, it moves the focus between them |
| F11 | In the VR View pop-out, enter or leave fullscreen |
| Escape | In the VR View pop-out, leave fullscreen |
| Ctrl+W | Close the window |
| Ctrl+Q | Quit |

While Headsets is open, the first pairing request to arrive takes the focus, so its code can be typed at once. Each new request is also sent to screen readers as an announcement, whichever page is open. Rows read their values to screen readers through their accessible description, and the latency bar has a text description of its segments.

## Code

`crates/kestrel-dashboard`:

| File | Job |
|---|---|
| `bridge.rs` | The D-Bus connection: a worker thread runs zbus on a tokio runtime, waits for the daemon, mirrors its properties and runs the UI's commands. Events reach the GTK main loop over an `async-channel` that `glib::spawn_future_local` reads |
| `window.rs` | The window, its states, the runtime banner and the toasts |
| `pages/` | Page widgets, including the pairing and device sections of Headsets |
| `view_feed.rs` | The VR View's frames: a `kestrel_view::Viewer` that runs while the page or the pop-out is mapped, with frames turned into textures on the viewer's thread |
| `view_display.rs` | The VR View's picture and its states, shared by the page and the pop-out |
| `view_window.rs` | The VR View's pop-out window |
| `latency.rs` | The latency bar and its legend |
| `format.rs` | The text the pages show, with its tests |
| `data/` | The desktop file and the icon |

The crate links the system GTK, so it builds only where GTK 4 and libadwaita are installed, as in the dev shell. Crates without native dependencies still build and test with plain `cargo test -p`.

## Not done

- On KDE Plasma the dashboard looks like a GNOME app: libadwaita does not follow the Breeze style ([spikes/dashboard-toolkit.md](spikes/dashboard-toolkit.md)).
- No screen reader has been run against it. The accessible names, descriptions, states and announcements were read from the AT-SPI tree with a script, and the keyboard was driven with `wtype`, in a headless sway session against `kestrel-server` on a private bus.
- The runtime banner and the Settings controls were checked in the same kind of session against a daemon with temporary XDG directories: Alt+M on the banner with KestrelVR's manifest missing showed the error toast with its fix, with the manifest in place it made the link and the banner went away, and Alt+R put the earlier file back. Clicks did not reach the window in that session, so the banner's button was pressed through its keyboard shortcut only.
- The Apps page was checked in the same kind of session against `kestrel-session`, with apps that never open OpenXR. No VR app has been started from it.
- The VR View page and the pop-out have not been run against a session that publishes `kestrelvr.view`. The dashboard was started in a headless sway session with no daemon, where the page is not shown, and the frame handling and the state logic have unit tests. Fullscreen, the pop-out's window capture and the announcements are unchecked.
- The VR View copies each frame out of PipeWire's buffer into the viewer's memory, and GTK then uploads that memory as a texture. A DMA-BUF texture would avoid the copy and the upload.
