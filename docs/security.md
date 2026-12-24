# Security

This is the threat model for pairing and encryption, and the reasons behind the design in [protocol.md](protocol.md) section 9. `kestrel-transport` implements it, in the modules `cpace`, `pairing`, `noise`, `seal` and `keys`.

## What is protected

- Confidentiality and integrity of everything after `AuthResponse`: every control frame and every datagram, so video, poses, input, feedback, clock sync, settings, session tokens and UDP ports.
- Mutual authentication. Each side proves it holds the static key the other side stored when they paired.
- Replay. Datagrams pass a 4096-counter replay window. Control frames use implicit nonces on an ordered stream. A replayed `AuthInit` gets a fresh handshake that the replayer cannot finish.
- Forward secrecy per connection, from the ephemeral X25519 keys of each Noise handshake. Within a connection, datagram keys move on every 2^20 datagrams through a one-way function, so a key read from memory does not decrypt earlier epochs.
- The pairing code. CPace allows no offline dictionary attack on a transcript, and an active attacker gets one guess per code, a 10^-6 chance.
- The client's static key. Noise IK sends it encrypted. The device name in `Hello` still travels in the clear.

## Adversaries

| Adversary | Can | Cannot |
|---|---|---|
| Passive observer on the LAN or Wi-Fi | See addresses, ports, sizes and timing of all packets. Read `Hello` and `Welcome` (versions, capabilities, device name, server name) and the pairing and handshake messages. | Read anything sealed or learn the pairing code. |
| Active attacker on the path (ARP spoofing, a rogue access point) | Drop, delay, reorder and replay packets, cut the link, make one guess per pairing code, and send a plaintext `AUTH_FAILED` before authentication to make the headset offer pairing again. | Read or forge sealed traffic, take over or end a session (an injected frame only cuts the link, which then resumes), or pair without the code. |
| Unpaired device on the LAN | Connect to port 9770, ask to pair while the dashboard is open or `kestrel pair` runs, and make the server run one Noise handshake per connection. | Pair without the user typing its code on the PC, or authenticate. |
| Another user account on the PC | See the process list. | Read the key files or the pairing code: the files are private to the owner, and the code is read from standard input instead of the command line. |

## Not protected

- Traffic analysis. Packet sizes and timing show scene changes and head motion. Device and server names in `Hello` and `Welcome` travel in the clear.
- The mDNS advertisement, while the `advertise` setting is on ([server.md](server.md#discovery)). It sends the server name, which defaults to the host name, and a fingerprint of the PC's key that never changes to every network the PC listens on, so anyone on those networks can recognize the PC. The setting is off by default.
- Names found over mDNS. Any host can advertise any name and fingerprint. A client connecting by name prefers a server whose fingerprint matches a stored key, but a name only picks an address: the Noise handshake proves the key, and pairing needs the code. Before pairing by name, the Linux client prints the address and fingerprint it found, which `kestrel status` on the PC shows too.
- Denial of service. Anyone on the path can cut the link or jam the Wi-Fi. The session survives a cut for its grace period.
- A compromised endpoint. Malware running as the user on the PC can read the server key and add headsets to the paired list. A lost headset stays paired until its entry is removed on the PC.
- Someone who reads the code off the headset display and completes pairing first. The PC shows the name and address of the device that asks to pair, and the user should check them.
- A future quantum computer. X25519 and ristretto255 are not post-quantum, so recorded traffic could be decrypted later (draft-irtf-cfrg-cpace section 10.12).
- Apps on the PC, from a paired headset. It can start every app in the PC's list ([server.md](server.md#apps)), also while nobody is at the PC. It names an app by its id and cannot add one or send a command.
- OpenXR apps and Monado's IPC socket on the PC. They run as the same user and are outside this model.

## Design choices

**CPace for pairing.** CPace was one of the two balanced PAKEs that reached round 2 of the [CFRG PAKE selection](https://github.com/cfrg/pake-selection), and its draft, [draft-irtf-cfrg-cpace-21](https://datatracker.ietf.org/doc/draft-irtf-cfrg-cpace/), was with the RFC Editor in November 2026. Unlike SPAKE2 (RFC 9382) it needs no fixed points `M` and `N` whose discrete logarithms must stay unknown. The RustCrypto `spake2` crate (0.4.0, 2023) hashes its transcript the way python-spake2 does rather than as RFC 9382 specifies, has no key confirmation, and says it has never been audited.

**The ristretto255 suite.** The draft lists `CPACE-X25519-SHA512` first, and `CPACE-RISTR255-SHA512` as a secure alternative (section 5). `curve25519-dalek` exposes the RFC 9496 element derivation that the ristretto255 suite needs as `RistrettoPoint::from_uniform_bytes`, while its Elligator 2 map for Curve25519 is private to the crate. ristretto255 is a prime-order group, so a failed decode and the identity check are the only point validation needed.

**CPace written in KestrelVR.** The protocol is a generator hash, two scalar multiplications and a transcript hash on top of `curve25519-dalek` and `sha2`. The implementation has to pass the draft's test vectors in appendix B.3 and its invalid-point tests (sections 8.3.1 and 9). `pake-cpace` (last release 2023) implements draft-haase-cpace-01, which predates the CFRG draft, and `pakery-cpace` (first release March 2026) has one maintainer and little use.

**Inputs and key confirmation.** `CI` is the transcript hash of `Hello` and `Welcome`, which binds the run to the versions and capabilities both sides negotiated; section 4.1 of the draft suggests binding version information to prevent downgrades. `sid` is empty: `Hello` and `Welcome` repeat between runs, the draft says a `sid` should not be reused (section 10.9), and every code is used once. Key confirmation follows section 10.4, which recommends it when forward security is required.

**Six digits.** One guess per code at 10^-6, and each guess needs the user to start pairing on the headset or type a code on the PC. More digits cost typing for little gain.

**Sealed static keys.** The keys travel encrypted under keys derived from `ISK`, so only a peer that knew the code can place its key, and the Noise handshake that follows on the same connection proves possession of the private keys before either side stores anything.

**Noise IK.** After pairing the client knows the server's key, so IK authenticates both sides in one round trip and hides the client's key from passive observers (Noise section 7.8). With KK the server would need to know which client is connecting before the first message, so the client would have to name itself in the clear. XX takes 1.5 round trips. The code cannot be a Noise PSK, because Noise section 9 requires 32 uniformly random bytes.

**TLS 1.3 and DTLS 1.3 were not chosen.** TLS would need certificates, or raw public keys (RFC 7250) with a custom verifier, and still a PAKE before it: a TLS PSK made from a six-digit code is open to an offline dictionary attack. rustls does not implement DTLS ([rustls#40](https://github.com/rustls/rustls/issues/40) is open). Noise IK with keys exported to the datagram layer covers both channels with one round trip.

**ChaCha20-Poly1305 everywhere.** RFC 9001 section 6.6 gives it no practical confidentiality limit and an integrity limit of 2^36 forged packets per key. AES-GCM's confidentiality limit of 2^23 packets would force a new key about every 8 minutes at 200 Mbit/s with 1400-byte payloads. One AEAD serves the Noise handshake, control frames, datagrams and the sealed pairing keys. The Noise hash is SHA-256 so that `sha2` covers both it and CPace's SHA-512.

**Keys derived from the handshake.** Datagrams need the header as associated data, and snow's transport API takes none. Control frames and datagrams must not share a key, or the control frame number and the packet counter would produce the same nonces. Both sets of keys come from HKDF over the Noise Split() outputs, with the handshake hash as salt.

**Header in the clear, authenticated.** The receiver can demultiplex and run the replay check before decrypting, and `kestrel-netsim` relays and packet captures can still read the headers. The header carries stream ids, counters, frame indexes, FEC positions and send times, but no frame content or poses. The tag adds 16 bytes: a datagram with a 1400-byte shard payload is 1442 bytes, 1490 with IPv6 and UDP headers.

**Direction in the nonce.** The keys already differ per direction. The direction field also keeps a reflected datagram from decrypting if an implementation ever used one key for both.

**A 4096-datagram replay window.** Datagrams on the one socket arrive out of order because both encoder threads send at once and Wi-Fi can reorder. The window covers the transport's 100 ms reassembly deadline up to about 390 Mbit/s with 1200-byte payloads; older datagrams would arrive too late for their frame anyway.

**Rekeying every 2^20 datagrams.** A 64-bit counter cannot run out, so rekeying exists for forward secrecy inside long sessions: about once a minute in the video direction at 200 Mbit/s. The epoch follows from the counter, so rekeying needs no message and no header bit. The control channel is not rekeyed: it carries a few frames a second, and its keys end with the connection.

**Resume authenticates again.** A resumed session runs a full IK handshake on its new connection, one round trip and four X25519 operations per side. No key outlives its connection, so packet counters can restart at 0 on resume.

## Cost

On a Ryzen 7 7800X3D, release build, sealing the 458 datagrams of a 500 KB frame (1200-byte shards, 10% parity) takes 0.86 ms at p50 and opening them 0.85 ms, about 600 MB/s each way; `openssl speed` reaches 2.5 GB/s for ChaCha20-Poly1305 on 1200-byte messages on the same machine. In `kestrel-transport`'s `loopback_latency` example, a 500 KB frame takes 2.7 to 2.8 ms at p50 from `send_frame` until the client has reassembled it, against 1.9 to 2.0 ms without encryption, and a 100 KB frame 0.47 to 0.58 ms against 0.32 to 0.35 ms. At the session's default of 60 Mbit/s per eye at 90 Hz, a frame of the bitrate's per-frame size is about 83 KB.

## Keys on disk

On the PC, in `$XDG_CONFIG_HOME/kestrelvr/` (`~/.config/kestrelvr/` by default), mode 0700:

| File | Contents | Mode |
|---|---|---|
| `server.key` | X25519 private key, 32 bytes, created on first start | 0600 |
| `headsets.json` | Paired headsets, a JSON array of objects with `name` (device name from `Hello`, left out if it had none), `public_key` (64 hex digits) and `paired_at` (RFC 3339, UTC) | 0600 |

The Linux clients, on the Steam Frame and the desktop, use the same directory with `client.key` and `servers.json`, a JSON array with one object per server: `address` (as the user entered it), `name` (the server name from `Welcome`, left out if it had none) and `public_key`. An Android client keeps the same two files in `config/` in its app storage (`Context.getFilesDir()`). `servers.json` has one entry per key. An entry's `earlier_addresses` holds up to seven other addresses the PC had, newest first. An address belongs to the PC that was there last, and the PC before it keeps its key. The client looks up the server key by the address it connects to. From the lobby, an address with no key first tries the keys of paired PCs with the name in `Welcome`, and pairs only if the PC proves none of them. Connecting to a PC that advertises over mDNS, it instead uses the stored key whose fingerprint the advertisement carries ([protocol.md](protocol.md) section 10), so a PC whose address changed needs no new pairing.

`headsets.json` and `servers.json` are changed under an exclusive `flock` on a `.lock` file next to them (mode 0600), so `kestrel-server` and the session it started cannot overwrite each other's entries. A key file is created under the same kind of lock on its own `.lock` file, so two programs that start at once use one key. Every file is written to a temporary file in the same directory and renamed into place. A program refuses to use the directory, a key file or a list of paired devices that another user owns or that its group or other users can write, because whoever can write `headsets.json` or `servers.json` can add a key of their own. It also refuses a key file that its group or other users can read. The error names the file and the `chmod` command that fixes it. These checks also apply to a directory that already existed and to one named by `KESTREL_CONFIG_DIR`, which replaces the directory, for tests and for several instances on one machine.

## Pairing on the PC

`kestrel-server` owns pairing, and the session it starts for a headset runs the exchange on that headset's connection ([server.md](server.md#pairing)):

1. On the PC, the user opens the dashboard, which takes requests while it is open, or runs `kestrel pair`, which turns pairing on for 5 minutes. The steps below show `kestrel pair`.
2. On the headset, the user chooses the PC or enters its address. The headset shows a code such as `483 920` and connects.
3. When the headset's `PairStart` arrives, `kestrel pair` prints `Pairing request from Steam Frame (10.26.0.80). Enter the code shown on the headset:` and reads one line from standard input, ignoring whitespace. A line that is not six digits gets `A pairing code is six digits, such as 483 920.` and the prompt again; it does not use up the code.
4. Once the headset has authenticated with the new keys and its key is stored, `kestrel pair` prints `Paired with Steam Frame.`, pairing turns off, and the connection goes on to stream. If the code did not match, it prints `The code did not match. Start pairing again on the headset to get a new code.` and waits for the next request.

Pairing also turns off when its time runs out, on `kestrel pair` exiting, and on `StopPairing`. While it is off and no dashboard is open, a `PairStart` gets `PAIRING_FAILED` with the detail `Pairing is off on this PC. Open the KestrelVR Dashboard there or run kestrel pair, then try again.`, which the headset shows. A `kestrel-session` started without the daemon cannot pair and answers `Pairing needs kestrel-server on this PC. Start it and run kestrel pair.`

The code is read from standard input rather than taken as an argument because other users can read a process's command line in `/proc`; scripts pipe it in. It travels from `kestrel pair` to the daemon on the session bus and from the daemon to the session over a private socket pair. Any process of the same user can call the daemon's methods and watch the session bus, so it can turn pairing on, enter codes and revoke headsets; that is the compromised endpoint of [Not protected](#not-protected). `kestrel-test-server --pair` pairs on its own with a prompt on standard input, and `kestrel-client --pair` prints its code to standard output.

To unpair a headset, run `kestrel devices revoke` with its name or key. The daemon removes it from `headsets.json` and ends its session if it is streaming; a session reads the file on every connection, so the headset cannot connect again.

## Dependencies

| Crate | Version | License | Use |
|---|---|---|---|
| `snow` | 0.10.0 | Apache-2.0 OR MIT | Noise IK handshake; the `risky-raw-split` feature exposes the Split() outputs. Built without default features and without `std`, whose feature list would pull in `ring` |
| `curve25519-dalek` | 5.0 | BSD-3-Clause | ristretto255 for CPace |
| `chacha20poly1305` | 0.11 | Apache-2.0 OR MIT | Control frames, datagrams, sealed keys, REKEY |
| `sha2`, `hmac`, `hkdf` | 0.11, 0.13, 0.13 | MIT OR Apache-2.0 | Transcript hashes, CPace, key confirmation, key derivation |
| `zeroize` | 1.9 | Apache-2.0 OR MIT | Erasing keys |
| `getrandom` | 0.4 | MIT OR Apache-2.0 | Codes, scalars, static keys |
| `serde_json` | 1.0 | MIT OR Apache-2.0 | `headsets.json` and `servers.json` |

All licenses are on the `deny.toml` allow list. snow 0.10.0 (July 2025) still depends on `chacha20poly1305` 0.10, `sha2` 0.10, `curve25519-dalek` 4 and `getrandom` 0.3. Its main branch moved to `sha2` 0.11 in March 2026 but has no release yet, so until one ships the tree holds two versions of those crates and `cargo deny` warns about the duplicates.
