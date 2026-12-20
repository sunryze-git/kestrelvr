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
- [ ] Status and latency in kestrel-dashboard, frontend-design and Rust tests.
- [ ] Window, Headsets, Settings and VR View in kestrel-dashboard, frontend-design and Rust tests.
- [ ] Automatic tracker support and callers, Rust tests.
- [ ] Update documentation and changelog, verify and review.

## Progress
The user approved the four mockups. Base 2c00826.

## Friction
The checkout had no docs/plans directory.

## Later
Hardware verification on a worn headset.
