# Dashboard server startup

## Goal

Opening KestrelVR Dashboard connects to the local server or starts it. Closing the window leaves the server and any stream running.

## Contract

- Goal: make the dashboard the PC entry point.
- Owned paths: crates/kestrel-{dashboard,cli,dbus,server}, nix/package.nix, related tests, README.md, CHANGELOG.md and docs.
- Out of scope: changing login settings, switching the default runtime automatically and publishing packages.
- Done when: startup, recovery and session continuity meet the checks below.
- Stop for: host changes, hardware tests or a need to replace a running server.

## Done criteria

1. On an isolated session bus, opening the dashboard with an existing server preserves its owner. Opening it without a server starts one automatically. Concurrent launches leave one owner.
2. A failed launch shows an actionable reason and a Start Server button. An isolated bus test covers retry after failure and verifies that a later stop does not cause a restart loop. An unresponsive owner never triggers a second launch.
3. The CLI can request the same start. Verify from a clean session and again with a running server. Closing and reopening the dashboard preserves the server PID. Verify uninterrupted headset streaming manually with the user.
4. Run the default workspace checks listed below and check the updated launch instructions against the installed package.

## Chunks

- [ ] Implement shared startup and CLI support in kestrel-dbus and kestrel-cli, with package integration as needed. Prefer the installed user service where available. Test missing services and duplicate requests on a private bus. Use rust-testing and run targeted cargo nextest tests.
- [ ] Wire the dashboard bridge and window to start once on launch and offer manual retry. Use frontend-design and rust-testing. Exercise the window against the private bus.
- [ ] Update README.md, docs/dashboard.md, docs/server.md and CHANGELOG.md using declauding. Run cargo fmt --all --check, cargo clippy --workspace --all-targets -- -D warnings, cargo nextest run --workspace and cargo deny check in nix develop. Run scope and repository checks and obtain fresh review.

## Progress

Planning only. The Nix package includes both programs and the user unit. The dashboard already watches D-Bus ownership.

## Friction

flatpak-builder is absent from PATH. Check build tooling in the packaging scopes.

## Later

- PC Flatpak: ship Dashboard, server, CLI and session runtime together. Test startup without a host service, background lifetime, host game access to OpenXR, GPU, audio and discovery.
- Steam Frame ARM64 Flatpak: launch straight into the lobby. Verify the OpenXR loader, SteamVR runtime access, hardware decoding, pairing and a stream on the headset.
