# Dashboard redesign

## Goal and contract
Goal: implement the approved Status, Headsets, Settings and VR View designs.
Owned paths: dashboard, server settings and SlimeVR callers, their tests and docs, changelog and this plan.
Out of scope: new wire formats, diagnostics history, installs and deployment.
Done when: the four pages work with existing session data and the checks below pass.
Stop for: hardware actions, protocol changes or unresolved device registration constraints.

## Done criteria
1. Status shows the connected headset, four metrics, latency breakdown and expandable details. Check dashboard tests and GTK rendering.
2. Headsets combines requests and paired devices. Check page names, legacy links, request badge and unpair confirmation.
3. Settings contains PC controls and advanced network limits. Check that stream choices stay in the lobby and VR View owns eye selection.
4. VR View keeps live video, error handling and pop-out. Check the native layout. Live frames and tracker hardware are manual (user).
5. SlimeVR needs no user setting. Check defaults and device exposure with and without a local server.
6. Run cargo fmt --all --check, cargo clippy --workspace --all-targets -- -D warnings, cargo nextest run --workspace and cargo deny check in the dev shell. Run the scope and repository gates.

## Chunks
- [x] Status and latency in kestrel-dashboard, frontend-design and Rust tests.
- [x] Window, Headsets, Settings and VR View in kestrel-dashboard, frontend-design and Rust tests.
- [x] Automatic tracker support and callers, Rust tests.
- [x] Update documentation and changelog, verify and review.

## Progress
The user approved the four mockups. Base 2c00826. The user chose ten permanent tracker slots, including when SlimeVR starts later.

bbb07e6 implements the dashboard. All 16 dashboard tests and dashboard Clippy passed. Inspected four GTK pages under Xvfb using a synthetic snapshot. The checked-in status screenshot comes from this run. The four latency contributions use median differences. Measured stages keeps the actual p99 values.

The user approved the separate tracker change in this branch. Before the tracker changes, the new session test saw zero slots and the server test found the retired settings key.

412bd66 registers every role, starts the client automatically and reads old settings files. A fresh Sonnet review found no blockers. The follow-up clarifies the startup log and the removed CLI setting.

The default workspace run passed 980 tests, with 81 skipped. Formatting, Clippy with warnings denied, dependency policy and the Monado build passed. The build emitted upstream warnings. In Xvfb with a private bus, the real dashboard, server and CLI and a stand-in session, the two legacy links rendered the same Headsets page as the new link. Alt+1 through Alt+4 selected all four pages at 390 pixels wide. Alt+A opened pairing and the CLI confirmed it. Live video, unpair confirmation and physical trackers remain unverified.

## Friction
The checkout had no docs/plans directory. Two Status workers returned without edits, so the parent implemented it. Clippy flagged a similar name and a string allocation. The first GTK capture clipped the Headsets label. A wider default and earlier breakpoint fixed it. Xvfb used software rendering and the desktop portals warned at shutdown. The stand-in session initially failed to acknowledge pairing, so the capture preceded the command result. Acknowledging it verified the timeout text with unchanged application code. The review worker had to return to the repository root after changing directories.

## Later
Hardware verification on a worn headset.
