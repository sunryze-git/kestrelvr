# Reliable connections

## Goal

A headset comes back by itself after the PC restarts, and it says why whenever a connection cannot work or the PC ends it.

## Contract

- Goal: as above.
- Owned paths: crates/kestrel-{proto,transport,client,client-linux,session,test-server}, crates/kestrel-audio/tests, CHANGELOG.md, docs/images/lobby, docs/{protocol,session,lobby,client,architecture}.md and this plan.
- Out of scope: how the stream's settings are agreed, the daemon's settings, the dashboard, changes during a stream.
- Done when: the criteria below hold.
- Stop for: headset installs, deploys, or a change that breaks peers of protocol 1.10.

## Design

Protocol 1.11 adds two close reasons and one check.

- `STOPPED` (6): the PC's server stopped. The client keeps trying for its reconnect window and gets a new session from the restarted server. `NORMAL` stays for an end someone chose. A 1.10 client already treats an unknown reason during a session as a lost link, so it reconnects too.
- UDP check: with a 1.11 client, the server sends `Settings` only after a clock sync answer has arrived over UDP, which proves both directions. Without one in 3 s it closes with `UDP_BLOCKED` (7). A client that has not streamed yet stops and names the port. One that has streamed keeps trying for its reconnect window, since Wi-Fi may be coming back. Peers of 1.10 skip the check.
- `kestrel-session` ends the connection with a reason when an eye's encoder cannot start.
- The lobby shows the reason of a `NORMAL` close that has one.

## Done criteria

1. After the PC's server stops cleanly and starts again within the reconnect window, the client streams again without user action. Proof: a transport test that fails on d53bea9.
2. With UDP blocked in either direction, a new connection ends with a cause that names the UDP port, within 5 s and without ever reporting `Connected`. Proof: a transport test per direction that fails on d53bea9.
3. With UDP blocked during a resume and then unblocked, the session resumes. Proof: a transport test.
4. When an eye's encoder cannot start, the headset's connection ends with a reason that names the eye, codec and size. Proof: a session test that fails on d53bea9.
5. The lobby shows the PC's reason for ending a stream, the stopped PC and the blocked port. Proof: lobby model tests and a look at the rendered screens.
6. A 1.10 client with a 1.11 server, and the reverse, connect, stream and resume. Proof: version tests.
7. The 10-bit to 8-bit fallback tests still pass unchanged.
8. Format, Clippy, nextest, cargo deny, the Android check and the session server build pass.
9. Manual (user): restart KestrelVR on the PC during a stream, and connect with the UDP port blocked in the PC's firewall.

## Chunks

- [ ] Transport and protocol: criteria 1, 2, 3, 6.
- [ ] Session: criterion 4, and an end chosen on the PC keeps `NORMAL`.
- [ ] Client and lobby: criterion 5.
- [ ] Docs, changelog, full checks and a review by another model family.

## Progress

The restart and the blocked port were reproduced on d53bea9 with throwaway tests. After a clean restart the client got `Close(NORMAL)` and did not return. With UDP blocked it connected 29 times in 60 s.

## Friction

None yet.

## Later

- Show a blocked UDP port on the PC's dashboard too.
- Keep state changes when the event queue overflows. Tracking alone did not fill it in a 2.9 s stall.
- The PC advertises a changed name or port before the running session uses it.
