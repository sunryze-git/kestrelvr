# SlimeVR startup discovery

## Contract
Goal: register only SlimeVR roles exposed at startup and report late additions.
Owned paths: SolarXR client, session, Monado device registration comment, session link, server, D-Bus, CLI, dashboard, related tests and docs.
Out of scope: hotplug, automatic restarts, new settings and headset protocol changes.
Done when: no server yields zero devices, both servers select roles, and late roles show a restart notice without inflating counts.
Stop for: hardware or deployment actions.

## Checks and chunks
1. [ ] Test the session without a server, then implement bounded discovery in kestrel-solarxr and kestrel-session. Test both server protocols with temporary Unix sockets.
2. [ ] Freeze the list for Monado and show restart-required through the private session link, D-Bus, CLI and dashboard. Check registered pose counts, role changes, and the message formats.
3. [ ] Update documentation, run cargo fmt --all --check, workspace Clippy, nextest, cargo deny, CMake and scope and hygiene checks. Review the diff. Physical tracker verification is manual.

## Progress
Approved as a follow-up to f2be812. This supersedes permanent slots in the dashboard plan. Use the existing SolarXR connection and return promptly after an empty socket search. Bound the initial wait for a listening but unresponsive server.

## Friction
The SolarXR fixtures live under src/client/tests rather than a top-level tests directory.

## Later
Use hotplug when the Monado integration supports it.
