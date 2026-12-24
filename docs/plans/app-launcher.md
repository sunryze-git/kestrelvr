# App launcher and autostart

## Goal and contract
Goal: after a headset connects, the lobby lists the PC's VR apps and starts the one chosen. The dashboard sets which apps start by themselves.
Owned paths: kestrel-proto, kestrel-transport, kestrel-session, kestrel-session-link, kestrel-server, kestrel-dbus, kestrel-cli, kestrel-dashboard, the kestrel-client lobby and its callers, scripts/flatpak, their tests and docs, changelog and this plan.
Out of scope: stopping apps from the headset, cover art, changing the default OpenXR runtime automatically.
Done when: the criteria below pass and the PR is open with green CI.
Stop for: headset or Flatpak installs, and a protocol change beyond section Design.

## Starting point
`claude/vr-app-launcher-autostart-6adc24` (5 commits, 26 November, never pushed) implements a launcher with one autostart app. It is 160 commits behind and conflicts in 28 files. Its commits are ported onto this branch and changed as follows.

## Design
- Protocol 1.12 adds `Apps` (server to client) and `StartApp` (client to server). The old branch used 1.9, which has since been released with other fields. Each app record says whether it is starting, since several can start at once. Older peers get neither message.
- Apps come from three sources:
  - Installed Steam games that `steamapps.vrmanifest` lists or that `appinfo` marks with `openvrsupport` or `openxrsupport`. Both `appinfo` layouts are read: the single file and the shards of version 42. An unreadable `appinfo` leaves the manifest's games.
  - Desktop entries with the `X-WiVRn-VR` category, such as WayVR. `X-XR-Plugin-Exec` is used before `Exec`. This replaces the old branch's fixed WayVR entry.
  - Commands the user adds.
- A headset can start only ids from the list. It never sends a command.
- Apps can start without a headset, because the session now always runs.
- Autostart is a list. All of its apps start when a headset connects and no app runs. Resuming a lost link starts nothing.
- The PC Flatpak reads the Steam and desktop entry directories and starts apps with `flatpak-spawn --host`, which needs `--talk-name=org.freedesktop.Flatpak`. WiVRn's Flatpak does the same.

## Done criteria
1. Protocol: round trip, limits and older peers. `cargo nextest run -p kestrel-proto -p kestrel-transport`.
2. Discovery: both `appinfo` layouts, manifest, uninstalled games, desktop entries, added commands and damaged files, against temporary directories. `cargo nextest run -p kestrel-server`.
3. On a private bus with a scripted session, a headset starts a listed app, an unlisted id is ignored, and a failed start reports its reason. Same command.
4. Two autostart apps both start once when a headset connects. Neither starts after a resumed link or while an app runs. Same command.
5. The lobby opens the app list after connecting when no app runs, closes it when an app connects, and reaches it from the menu. `cargo nextest run -p kestrel-client --features lobby`, plus test renders.
6. The dashboard's Apps page starts, adds and removes apps and sets autostart, and `kestrel apps` does the same. Dashboard and CLI tests, plus a GTK render.
7. In the built PC Flatpak, `kestrel apps` lists this PC's VRChat, Resonite and WayVR. `scripts/flatpak/smoke.sh` covers a host start with a stand-in.
8. The default workspace checks, session build, clang-format, Android check, scope gate and repository gate pass, and CI is green on the PR.
9. Manual (user): on the Frame, connect, start a Steam game and WayVR from the list, and reconnect with autostart set.

## Chunks
- [x] Port the protocol and transport, then make starting a state of each app.
- [x] Port the server, session and CLI. Add `appinfo`, desktop entries and the autostart list.
- [x] Port the lobby page.
- [x] Port the dashboard page to the redesigned window, with an autostart switch per app.
- [x] Flatpak permissions and host starts.
- [x] Docs, changelog, full checks, one independent review, PR.

## Progress
Planned on d1cab82. On this PC `steamapps.vrmanifest` and `appinfo` (version 42 shards) both give VRChat and Resonite of 27 installed Steam apps.

All chunks are on the branch. Checked on the combined work: workspace tests (1031 passed), clippy, clang-format, session build, Android check, `cargo deny check`, and the PC Flatpak's build and smoke test. In the built bundle, with its read access to this PC, `kestrel apps` lists VRChat, Resonite and WayVR. The dashboard page was run in headless sway against the built `kestrel-session`, with apps that never open OpenXR: add, start, failed start, autostart and remove, partly by keyboard. No real VR app has been started, and nothing has run with a headset.

The independent review (gpt-6.3-astra) passed criteria 1 to 6 on 7100d56 and reproduced two defects in the start tracking: a failure lost when apps connect out of order, and an app added again under the id of a removed one that was starting. Both are fixed, each with a test that failed before the fix.

## Friction
- The guard blocked a `cp` with a shell variable in its path. A literal path worked.
- The old branch conflicted in 28 files, since it was never pushed or rebased.
- `kestrel_pair_pairs_the_desktop_client_and_revoke_unpairs_it` needs `cargo build --workspace` first, which `cargo nextest run -p kestrel-cli` does not do.
- `scripts/flatpak/smoke.sh` left its display server running after a failure, which made the next run fail on its port. Fixed on this branch.
- Scripted key presses in the dashboard once landed on the Start button of the real WayVR. It did not start. Later runs used a stand-in home directory.

## Later
- Cover art in the app list.
- Stop an app from the headset.
- `%i` and `%k` in a desktop entry's `Exec`, which are left out now.
- Save `apps.json` outside the daemon's state lock.
- Learn from Monado which process connected, instead of counting apps.
- Non-Steam games in Steam's `shortcuts.vdf` marked as VR.
