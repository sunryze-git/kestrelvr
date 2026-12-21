# SlimeVR startup discovery

Superseded. The session registers all ten tracker slots again ([slimevr.md](../slimevr.md#devices)), because a list taken at startup missed trackers SlimeVR routed a moment later.

## Contract
Goal: register only SlimeVR roles exposed at startup and report late additions.
Owned paths: SolarXR client, session, Monado device registration comment, session link, server, D-Bus, CLI, dashboard, related tests and docs.
Out of scope: hotplug, automatic restarts, new settings and headset protocol changes.
Done when: no server yields zero devices, both servers select roles, and late roles show a restart notice without inflating counts.
Stop for: hardware or deployment actions.

## Checks and chunks
1. [x] Test the session without a server, then implement bounded discovery in kestrel-solarxr and kestrel-session. Test both server protocols with temporary Unix sockets.
2. [x] Freeze the list for Monado and show restart-required through the private session link, D-Bus, CLI and dashboard. Check registered pose counts, role changes, and the message formats.
3. [x] Update documentation, run cargo fmt --all --check, workspace Clippy, nextest, cargo deny, CMake and scope and hygiene checks. Review the diff. Physical tracker verification is manual.

## Progress
Approved as a follow-up to f2be812. This supersedes permanent slots in the dashboard plan. Use the existing SolarXR connection and return promptly after an empty socket search. Bound the initial wait for a listening but unresponsive server.

The initial regression test failed because the bridge returned all ten roles without a client. Temporary socket tests cover the two server versions, a silent server and a server started later. The dashboard and CLI showed the notice in a private bus test with a stand-in session reporting two registered trackers. No hardware was used.

The review of 6cbc503 found no blockers. Its split-metadata case reproduced a missing knee when Server 21 sent the waist first. The new test passes after waiting for all enabled roles or taking the confirmed subset at the deadline. A private-bus check verified that the banner clears when the extra role goes away.

Final checks passed. Nextest ran 987 tests with 81 skipped. Rust formatting, C++ formatting, workspace Clippy, dependency policy, the Monado build and scope checks passed.

## Friction
The SolarXR fixtures live under src/client/tests rather than a top-level tests directory. Clippy suggested two style changes and the fixture needed explicit quaternion and vector fields. A display-rate test timed out under cargo test and passed in isolation and under nextest. The first smoke fixture overwrote its own restart notice on the daemon’s initial pairing message. Keeping the fixture state fixed verified the notice.

## Later
Use hotplug when the Monado integration supports it.
