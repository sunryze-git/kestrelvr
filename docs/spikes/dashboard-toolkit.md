# Dashboard toolkit spike

Spike for open question 1 in [architecture.md](../architecture.md) section 16. Each candidate got a one-window dashboard on the D-Bus API in [server.md](../server.md): show whether the daemon is running, show `State` and `Pairing`, and call `StartPairing`. Each ran on a KDE Plasma Wayland session (RADV) against `kestrel-server` on a private session bus. The spike code was throwaway and is not in the repository. Versions and release dates are from crates.io on 2026-11-24.

Candidates:

- GTK 4.24 and libadwaita 1.10 through `gtk4` 0.11.5 and `libadwaita` 0.9.2
- Qt 6 and QML through `cxx-qt` 0.10.0
- `egui` and `eframe` 0.37.0 (wgpu, AccessKit)
- Slint 1.19.1 (winit, FemtoVG)
- iced 0.14.0; libcosmic, System76's toolkit on an iced fork, was read about but not built

## Comparison

"Unverified" marks claims taken from documentation or issue trackers rather than observed in the spike.

| | GTK 4 + libadwaita | Qt 6 + cxx-qt | egui | Slint | iced |
|---|---|---|---|---|---|
| Native look | Native on GNOME. On KDE it looks like a GNOME app: libadwaita ignores Breeze ([KDE bug 507722](https://bugs.kde.org/show_bug.cgi?id=507722)) | Native on KDE through `qqc2-desktop-style` or Kirigami (unverified; the spike ran Qt's Basic style). Foreign on GNOME | Own theme on every desktop | Own styles. Near-native on KDE only through the Qt style, which brings in Qt | Own theme. libcosmic looks like COSMIC |
| Accessibility | AT-SPI by default, keyboard navigation mature, toasts announced (unverified, no Orca run) | AT-SPI tree read from the running spike: frame, alert, labels, button. Hidden items stayed in the tree. No Orca run | AccessKit. Open issues: wrong-widget actions ([#8917](https://github.com/emilk/egui/issues/8917)), no live regions ([#2647](https://github.com/emilk/egui/issues/2647)), weak IME ([#7975](https://github.com/emilk/egui/issues/7975)) | AccessKit, live regions since 1.17; panics and a leak fixed in 1.10 to 1.19. Runtime tree not checked | None on mainline ([iced#552](https://github.com/iced-rs/iced/issues/552) open). libcosmic `a11y` is experimental |
| Rust maturity | gtk-rs bindings, generated, broad coverage. Breaking minor every 6 to 12 months | Pre-1.0, breaking minors (0.7 to 0.10 in two years). No `QQuickWindow` or render-control bindings. Generated code tripped one `clippy::pedantic` lint | Very active, breaking minor every 2 to 3 months | 1.x semver, release every 2 to 3 months; wgpu interop behind `unstable-wgpu-NN` features | Breaking release about once a year; libcosmic is git-only |
| Async D-Bus | Worker thread with a tokio runtime, `async-channel` to `glib::spawn_future_local`. About 60 lines | Worker thread, `CxxQtThread::queue` to the Qt thread. List properties need `QAbstractListModel` glue (untested) | Worker thread, channel, `request_repaint`. The window did not visibly repaint after an update (cause not found) | Worker thread, `upgrade_in_event_loop`. `zbus::block_on` worked without tokio | Best fit: a `Subscription` stream on iced's own tokio runtime |
| Packaging | Links the system GTK. Flatpak on `org.gnome.Platform`. Nix needs `wrapGAppsHook4`. Needs system dev packages | Links the system Qt. Flatpak on `org.kde.Platform`, which reaches end of life months after each release. Nix needed a merged Qt and a `qmake` wrapper. Needs a C++ compiler | Cargo only. Wayland, xkbcommon and Vulkan are loaded with `dlopen`, so packages need an rpath or a wrapper | Cargo only; links fontconfig and freetype, loads the rest with `dlopen` | Cargo only, same `dlopen` set as egui |
| Stripped binary, cold release build | 2.7 MB, 3m19s | 4.1 MB, 69 s with crates already downloaded | 23 MB, about 2m | 22 MB, 2m50s | 17.6 MB, 2m35s |
| License | LGPL-2.1-or-later toolkit, MIT bindings | LGPL-3.0 Qt, MIT OR Apache-2.0 bindings | MIT OR Apache-2.0 | GPL-3.0-only option, which makes the dashboard binary GPL-3.0-only | MIT; libcosmic MPL-2.0 |
| Headset lobby reuse | Not suitable: needs a display server and its own `VkDevice`, no ray-input API | Possible on paper through `QQuickRenderControl` with a Vulkan image, but needs hand-written C++ and Qt on the aarch64 sysroot (unverified) | Plausible: `epaint` meshes or `egui_wgpu` into an offscreen target (unverified on Turnip) | Plausible through `render_to_texture` or the software renderer (unverified) | Plausible through `iced_wgpu` with an external device (unverified) |
| Contributor ease | Well documented, GTK Inspector. GObject idioms. Whole spike UI about 100 lines | Three layers: Rust, bridge macros, QML. Designers can edit QML | Easiest for Rust developers; layout and theming are hand-rolled | `.slint` DSL with live preview; fewer Linux desktop developers know it | Elm-style and testable; sparse docs, API changes per release |
| Spike outcome | Built, ran, followed daemon start and stop. No screenshot, button not clicked | Built, ran, followed daemon start and stop and `Pairing` changes; `startPairing` driven by a QML timer. No screenshot | Built, ran, screenshot of the idle state. Button not clicked, repaint after `Pairing` changed not seen | Built, ran, followed daemon start and stop; `StartPairing` driven by a timer. No screenshot | Built, ran, followed daemon and `Pairing` changes. No screenshot, button not clicked |

No spike ran Orca, so no candidate's screen-reader speech was heard.

Every candidate needs the dashboard crate kept out of plain `cargo test` for the workspace or built only where its dependencies exist: GTK and Qt need system libraries, the others need Wayland and Vulkan at run time. The GUI must also hold one long-lived D-Bus connection, because the daemon closes the pairing window when the caller that opened it leaves the bus.

## Recommendation

Dashboard: GTK 4 with libadwaita through `gtk4-rs`. It is the only candidate with mature Linux accessibility, mature Rust bindings that break less often than the others (one minor every 6 to 12 months), and a small binary that links the system toolkit. Its widgets cover the states AGENTS.md asks for (`AdwStatusPage` for empty and error, preference groups, toasts), and the D-Bus bridge is small. Plain `gtk4-rs` was enough; `relm4` is optional and not needed.

The main risk is KDE. SteamOS desktop mode and the maintainer's PC run Plasma, where a libadwaita app looks like a GNOME app and Breeze does not style it. That falls short of the native-look goal in AGENTS.md. GTK 4 without libadwaita can pick up the Breeze GTK theme on KDE, at the cost of the libadwaita widgets (unverified).

Runner-up: Qt 6 through `cxx-qt`, if a native look on KDE matters more than the Rust stack. It is the only candidate whose AT-SPI tree was read from a running window, but `cxx-qt` is pre-1.0, adds a C++ and Qt build dependency, needed a Qt merge workaround in Nix, and leaves list models to hand-written glue.

egui, Slint and iced are cargo-only but draw their own widgets on every desktop. egui and iced also lack working screen-reader support today, and Slint narrows the dashboard's license to GPL-3.0-only.

Headset lobby: no toolkit covers both. GTK needs a display server and its own `VkDevice`, and Qt would bring C++ and Qt into the client's aarch64 build. The lobby is a small quad layer drawn on the client's own `ash` device, so `egui` with its `epaint` meshes and a small Vulkan renderer is the likeliest fit, with Slint's software renderer as the fallback. Neither was tested on Turnip here; [headset-lobby.md](headset-lobby.md) tests egui there.
