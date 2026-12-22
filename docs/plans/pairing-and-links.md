# Pairing and links

## Goal

A headset pairs with a PC once, and it shows each PC once with every link that reaches it, so the user can take the fastest one.

## Cause

Seen on 2026-12-21 with a PC on both the router and the Steam Frame's own Wi-Fi.

- The PC advertises on both links, and the headset finds both addresses. `DiscoveredServer::address` keeps only the first after sorting, which is the lowest IPv4 address. Here that is the router.
- The direct link's address has to be typed. The PC got 10.35.78.30 one day and 10.35.78.20 the next.
- A typed address finds its key only by that exact address (`Pc::find_key`), so a new address asks to pair again. `servers.json` held the same key three times.
- Ping from the PC while streaming over the direct link: 2.0 ms on average and 2.8 ms at most on the direct link, 4.4 ms and 15.4 ms through the router.

## Contract

- Goal: as above.
- Owned paths: crates/kestrel-{client,client-linux,client-android,transport,session,session-link,server,dbus,dashboard,cli}, CHANGELOG.md, docs/images, docs/{lobby,protocol,security,server,dashboard,client,flatpak}.md and this plan.
- Out of scope: moving a running stream from one link to another, how the stream's settings are agreed.
- Done when: the criteria below hold.
- Stop for: headset installs, or a change that breaks peers of protocol 1.10.

## Design

1. A PC is known by its key. The headset stores one entry per key and merges old duplicates. A typed address uses the key of a PC found at that address. For any other address it tries the stored key of the PC with the name in `Welcome`, and shows a code only if the PC does not hold that key.
2. The list shows a PC once, with its links below the name and the response time of each. Connect takes the fastest link. Choosing another link remembers it for that PC by the headset's network interface, since addresses change.
3. A pairing request shows on the PC while the dashboard is open, without choosing Pair a Headset first, and goes when the headset gives up. The six-digit code stays. Without the dashboard, `kestrel pair` works as now.

## Done criteria

1. A paired PC at a new address connects without a code, found or typed. Proof: tests that fail on a64fb01.
2. A PC that only claims a paired PC's name or fingerprint does not get a session. Proof: a test.
3. A `servers.json` with duplicates of a key loads as one PC. Proof: a test.
4. A PC with two addresses is one entry with two links, Connect takes the faster one, and a chosen link survives an address change. Proof: lobby tests and rendered screens.
5. With the dashboard open and pairing not started, a request shows there. With it closed, the headset is told what to do. Proof: daemon tests.
6. Format, Clippy, nextest, cargo deny and the Android check pass.
7. Manual (user): connect over both links on the Frame, and again after the direct link gets a new address.

## Later

- Move a stream to the other link when one fails.
