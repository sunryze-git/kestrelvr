# KestrelVR protocol v0

This is the wire format between `kestrel-session` on the PC (server) and the headset client (client). The design behind it is in [architecture.md](architecture.md) section 6. The `kestrel-proto` crate implements every layout here.

v0 has no encryption. Control frames and datagrams are plaintext; the crypto layer from architecture.md section 6 will wrap them, and that wrapping is not part of v0. Audio and the TCP-only wired mode are not part of v0 either.

## 1. Conventions

- All integers are little-endian. `f32` is IEEE 754 binary32, little-endian.
- Sizes and offsets are in bytes.
- `XrTime` is the headset's OpenXR time in nanoseconds, as `i64`. The server converts it with clock sync (section 8).
- Server times named `_ns` are the server's monotonic clock in nanoseconds, as `u64`.
- `_us` timestamps are the sender's monotonic clock in microseconds, as `u32` that wraps. They are only compared with other timestamps from the same sender.
- Poses and velocities are in one tracking space that the client chooses: right-handed, +Y up, in meters, like an OpenXR reference space. The client locates head and controllers in it (section 6) and submits each frame in it with the eye pose from the frame metadata (section 5.3), so the server never needs to know which space it is. OpenXR clients use `STAGE` where the runtime has one, else `LOCAL`.

## 2. Versioning

The protocol version is a major and a minor number, both `u16`. This document is version 0.1.

- The client sends its version in `Hello`. If the majors differ, the server answers `Close` with reason `VERSION_MISMATCH` and its own version, and closes. Both sides show the user both versions and which side to update.
- With equal majors, each side uses only the features of the lower minor version.
- A minor version may only add: control message types, optional control fields, record tags, fields appended to fixed-layout records, and bytes appended to the datagram header. Every other change is a major bump.
- Tags and message types are never reused for a different meaning within a major version.

These parts are frozen across all major versions, so any two builds can recognize a mismatch: the control framing (section 4.1), message types `0x0001` to `0x0003`, field 1 of `Hello` and `Welcome`, and fields 1 to 3 of `Close`.

## 3. Records

Control message bodies, frame metadata, input and feedback all use one record format:

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | tag, `u16` |
| 2 | 2 | value length `n`, `u16` |
| 4 | `n` | value |

Records are packed back to back with no padding. A record that runs past the end of its container is malformed.

Records are read in one of two ways:

- **Field set** (control bodies, frame metadata). Each tag appears at most once and names a field of fixed type. An unknown tag is skipped. A known tag that appears twice, a value of the wrong length for its type, and a missing required field are malformed.
- **Record list** (input, feedback). Tags may repeat and each record stands alone. An unknown tag is skipped. A fixed-layout record longer than this document defines is read up to its known fields and the rest is ignored. A malformed record ends decoding of the datagram; earlier records remain valid.

## 4. Control channel

The client opens one TCP connection to the server, on port 9770 unless the user configured another. It carries everything that needs reliable, ordered delivery.

### 4.1 Framing

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | length `L`, `u32`: bytes after this field, 2 to 65 536 |
| 4 | 2 | message type, `u16` |
| 6 | `L - 2` | body: a field set |

A length outside 2 to 65 536 is a protocol error. A receiver ignores frames with an unknown message type. A sender uses a message type from minor version `N` only if the peer's minor version is at least `N`.

A peer that receives a malformed frame, or a message it does not expect in the current state, sends `Close` with `PROTOCOL_ERROR` and closes the connection.

### 4.2 Field types

| Type | Encoding |
|---|---|
| `u8`, `u16`, `u32`, `u64`, `i64` | exactly 1, 2, 4, 8, 8 bytes |
| `bool` | `u8`, 0 or 1 |
| `string` | UTF-8, no terminator |
| `bytes` | opaque |
| `u32[]` | packed `u32` values; length is a multiple of 4 |
| `version` | major `u16`, minor `u16` |
| `view_size` | width `u16`, height `u16`, in pixels per eye |
| `token` | 16 bytes |

### 4.3 Message types

| Type | Name | Direction |
|---|---|---|
| `0x0001` | `Hello` | client to server |
| `0x0002` | `Welcome` | server to client |
| `0x0003` | `Close` | either |
| `0x0010` | `PairStart` | client to server |
| `0x0011` | `PairResponse` | server to client |
| `0x0012` | `PairFinish` | client to server |
| `0x0013` | `PairComplete` | server to client |
| `0x0020` | `AuthInit` | client to server |
| `0x0021` | `AuthResponse` | server to client |
| `0x0030` | `SessionRequest` | client to server |
| `0x0031` | `SessionAccept` | server to client |
| `0x0040` | `Settings` | server to client |
| `0x0041` | `SettingsRequest` | client to server |
| `0x0050` | `Heartbeat` | either |
| `0x0060` | `IdrRequest` | client to server |

### 4.4 Connection flow

v0 has no encryption yet: until pairing and authentication land, `SessionRequest` follows `Welcome` directly.

```
client                               server
  Hello             ------------->
                    <-------------   Welcome, or Close(VERSION_MISMATCH)

  first contact only:
  PairStart         ------------->
                                     user enters the code in `kestrel pair`
                    <-------------   PairResponse
  PairFinish        ------------->
                    <-------------   PairComplete, or Close(PAIRING_FAILED)

  every connection:
  AuthInit          ------------->
                    <-------------   AuthResponse, or Close(AUTH_FAILED)
  SessionRequest    ------------->
                    <-------------   SessionAccept, Settings

  streaming: Heartbeat, Settings, SettingsRequest, IdrRequest, Close
```

Before `AuthResponse`, only `Hello`, `Welcome`, `Close`, the pairing messages, `AuthInit` and `Heartbeat` are valid. Any other message in that state is a protocol error.

### 4.5 Handshake

`Hello`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | version | `version` | yes |
| 2 | codecs | `u32`, codec set | yes |
| 3 | fec | `u32`, FEC set | yes |
| 4 | tracking | `u32`, tracking set | yes |
| 5 | device name, for the server's device list | `string` | no |
| 6 | recommended render size | `view_size` | yes |
| 7 | supported refresh rates, millihertz; empty if the headset runtime does not report them | `u32[]` | yes |

`Welcome`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | version | `version` | yes |
| 2 | codecs | `u32`, codec set | yes |
| 3 | fec | `u32`, FEC set | yes |
| 4 | tracking | `u32`, tracking set | yes |
| 5 | server name | `string` | no |

Fields 2 to 4 of `Welcome` hold the bitwise AND of both sides' sets. Unknown bits are kept, so a newer peer's bits pass through an older one unchanged.

Codec set bit `n` means codec value `n` is supported. The codec values are also used by `Settings`:

| Value | Codec |
|---|---|
| 0 | H.264 |
| 1 | H.265, 8-bit |
| 2 | H.265, 10-bit |
| 3 | AV1, 8-bit |
| 4 | AV1, 10-bit |

FEC set:

| Bit | Scheme |
|---|---|
| 0 | systematic Reed-Solomon over GF(2^16) as in Leopard-RS (`reed-solomon-simd`), `k` and `m` within the codec's limits, even shard payload |

Tracking set:

| Bit | Feature |
|---|---|
| 0 | controller poses |
| 1 | controller buttons and axes |
| 2 | haptics |

Head pose is always supported and has no bit. Controller pose, controller buttons and axes, and haptics records (section 6) are sent only when their bit is in `Welcome`'s tracking set.

### 4.6 Pairing

Pairing runs once per client and server pair. The client shows a short code; the user types it into `kestrel pair` on the PC. Both sides run a PAKE (CPace or SPAKE2) on the code, confirm the shared key, and exchange their long-term static public keys sealed under it. The values in these messages are opaque at this layer; the crypto design defines their contents and the suite numbers.

| Message | Tag | Field | Type | Required |
|---|---|---|---|---|
| `PairStart` | 1 | PAKE suite | `u8` | yes |
| | 2 | client PAKE share | `bytes` | yes |
| `PairResponse` | 1 | server PAKE share | `bytes` | yes |
| | 2 | server key confirmation | `bytes` | yes |
| `PairFinish` | 1 | client key confirmation | `bytes` | yes |
| | 2 | client static public key, sealed | `bytes` | yes |
| `PairComplete` | 1 | server static public key, sealed | `bytes` | yes |

The client can send `PairStart` at once, because it knows the code. The server sends `PairResponse` only after the user has entered the code. If either confirmation fails, or the user cancels, the server sends `Close` with `PAIRING_FAILED`. A code allows one attempt: the client shows a new code for the next one, so an attacker gets one online guess per code.

### 4.7 Authentication

Each connection authenticates with a Noise IK handshake using the stored static keys.

| Message | Tag | Field | Type | Required |
|---|---|---|---|---|
| `AuthInit` | 1 | Noise IK message 1 | `bytes` | yes |
| `AuthResponse` | 1 | Noise IK message 2 | `bytes` | yes |

If the server does not know the client's key, it sends `Close` with `AUTH_FAILED`. The client then offers to pair again on a new connection.

### 4.8 Session start and resume

`SessionRequest`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | client UDP port | `u16` | yes |
| 2 | token of the session to resume | `token` | no |

`SessionAccept`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | session token | `token` | yes |
| 2 | resumed | `bool` | yes |
| 3 | server UDP port | `u16` | yes |

Each side sends datagrams to the peer's TCP address and the UDP port the peer named.

When the link is lost (section 4.10), the server keeps the session for a grace period (target 30 s) so the OpenXR app keeps running. A client that reconnects within it sends the token from its last `SessionAccept`. If the token names a live session, the server sets `resumed` and makes the next frame of every video stream a keyframe. Otherwise it starts a new session and sets `resumed` to false. Headset sleep, Wi-Fi drops and address changes all go through this path.

After `SessionAccept`, the server sends `Settings` with every field set. Packet counters (section 5.1) restart at 0 in both directions after `SessionAccept`. Frame indexes (section 5.2) continue across a resume, so frames the server dropped while the link was lost leave a gap; a new session starts them at 0.

### 4.9 Settings

`Settings` and `SettingsRequest` share one body. Absent fields are unchanged.

| Tag | Field | Type |
|---|---|---|
| 1 | codec, from the table in 4.5 | `u8` |
| 2 | per-eye stream size | `view_size` |
| 3 | display refresh rate, millihertz | `u32` |
| 4 | bitrate in bit/s: fixed, or the upper bound when adaptive | `u64` |
| 5 | bitrate mode: 0 fixed, 1 adaptive | `u8` |

The server is authoritative. `Settings` states what is in effect; the codec is always one from the `Welcome` codec set. The client sends `SettingsRequest` when the user changes a setting on the headset, and the server answers with `Settings` showing what it applied, which may differ from the request.

### 4.10 Keepalive

`Heartbeat` has no fields. Each side sends one whenever it has sent no other frame for 500 ms. A side that receives no frame for 2 s treats the link as lost. On the server, more than 2 s without datagrams from the client also marks the link as lost. A lost link starts the grace period in section 4.8; it does not end the session.

### 4.11 IDR request

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | stream id | `u8` | yes |
| 2 | first frame index the client could not decode | `u32` | no |

The client sends `IdrRequest` when a frame cannot be reassembled or decoded. The server makes the next frame of that stream a keyframe. Until it arrives, the client drops frames of that stream.

### 4.12 Close

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | reason | `u16` | yes |
| 2 | sender's protocol version | `version` | no; set with `VERSION_MISMATCH` |
| 3 | detail for logs and the user | `string` | no |

| Reason | Name | Meaning |
|---|---|---|
| 0 | `NORMAL` | The user ended the session. The server ends it without a grace period. |
| 1 | `VERSION_MISMATCH` | Major versions differ. |
| 2 | `PAIRING_FAILED` | The code did not match, or the user cancelled. |
| 3 | `AUTH_FAILED` | The server does not know the client's key. |
| 4 | `PROTOCOL_ERROR` | A frame was malformed or unexpected. |
| 5 | `BUSY` | Another headset is streaming. |

Any `Close` ends the session without a grace period; only a lost link starts one. A receiver shows an unknown reason as its number. The sender closes the TCP connection after `Close`.

## 5. Datagrams

One UDP socket on each side carries every stream. Each datagram is one header followed by a body.

### 5.1 Common header

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | version: the protocol major version |
| 1 | 1 | header length `H`: offset of the body |
| 2 | 1 | stream id |
| 3 | 8 | packet counter, `u64` |

The packet counter counts every datagram one side sends in a session, across all streams. The first datagram has counter 0, and a counter never repeats within a connection; it restarts at 0 after every `SessionAccept`, including on resume. The receiver uses it for loss detection and feedback; with encryption it becomes part of the AEAD nonce.

`H` is 11 for non-media streams and 26 for media streams in v0. A minor version may append header fields, making `H` larger; a receiver skips bytes between the fields it knows and `H`. The receiver drops a datagram whose version differs from its own major, whose `H` is smaller than its stream requires, or that is shorter than `H`.

| Stream id | Stream | Direction | Body |
|---|---|---|---|
| `0x00` | clock sync | both | section 8 |
| `0x01` | input | both | record list, section 6 |
| `0x02` | feedback | client to server | record list, section 7 |
| `0x10` | video, left eye | server to client | shard payload |
| `0x11` | video, right eye | server to client | shard payload |

Ids `0x10` to `0x1f` are media streams and use the shard header. Datagrams on unknown streams are dropped.

### 5.2 Media shard header

| Offset | Size | Field |
|---|---|---|
| 0 | 11 | common header, `H` >= 26 |
| 11 | 4 | frame index, `u32`, wrapping, per stream |
| 15 | 1 | FEC block index within the frame, `u8` |
| 16 | 2 | shard index within the block, `u16` |
| 18 | 2 | data shard count `k`, `u16` |
| 20 | 2 | parity shard count `m`, `u16` |
| 22 | 4 | send timestamp, `_us` |
| 26 | `H - 26` | extension, skipped |
| `H` | rest | shard payload |

Shards `0` to `k - 1` of a block are data shards and `k` to `k + m - 1` are parity shards. A datagram with `k = 0` or a shard index of `k + m` or more is dropped. Without FEC, `m` is 0.

### 5.3 Frame payload

The server builds one frame payload per encoded frame and stream:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | frame length `F`, `u32`, including these 7 bytes |
| 4 | 1 | block count, at least 1 |
| 5 | 2 | metadata length `M`, `u16` |
| 7 | `M` | metadata: a field set |
| `7 + M` | `F - 7 - M` | encoded bitstream |

The payload is cut into shards of one size `S` for the whole frame, zero-padding the last one. Consecutive data shards form blocks, numbered from 0; each block gets its own `k` and `m`, and parity is computed per block. Reassembly concatenates the data shards of all blocks in order and truncates to `F`. `S` is at least `7 + M`, so the first data shard of block 0 holds the prefix and metadata, and the receiver learns the block count from that shard.

Metadata:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | predicted display time the frame was rendered for | `XrTime` | yes |
| 2 | eye pose the frame was rendered with | pose | yes |
| 3 | field of view | fov | yes |
| 4 | flags: bit 0 set for a keyframe | `u8` | yes |

A server that paces to the client (section 7) sets the display time to a headset display time, and a client may hold the frame until then.

Pose, 28 bytes, after `XrPosef`:

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | orientation quaternion `x, y, z, w`, `f32` each |
| 16 | 12 | position `x, y, z` in meters, `f32` each |

Fov, 16 bytes, after `XrFovf`: `angle_left`, `angle_right`, `angle_up`, `angle_down` in radians, `f32` each.

## 6. Input

The input stream body is a record list. The client sends head and controller records as soon as it samples them, each datagram carrying the latest full state rather than changes. The server sends haptics records on the same stream. A lost haptics record is not resent.

| Tag | Record | Direction | Length |
|---|---|---|---|
| 1 | head pose | client to server | 61 |
| 2 | controller pose | client to server | 90 |
| 3 | controller buttons and axes | client to server | 29 |
| 4 | haptics | server to client | 17 |

Velocity, 24 bytes, after `XrSpaceVelocity`: linear `x, y, z` in m/s, then angular `x, y, z` in rad/s, `f32` each.

Hand: 0 left, 1 right. Any other value makes the record malformed.

Head pose:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | sample time, `XrTime` |
| 8 | 1 | pose flags |
| 9 | 28 | pose |
| 37 | 24 | velocity |

Controller pose:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | sample time, `XrTime` |
| 8 | 1 | hand |
| 9 | 1 | pose flags |
| 10 | 28 | grip pose |
| 38 | 28 | aim pose |
| 66 | 24 | grip velocity |

Pose flags, after `XrSpaceLocationFlags` and `XrSpaceVelocityFlags`:

| Bit | Meaning |
|---|---|
| 0 | orientation valid |
| 1 | position valid |
| 2 | orientation tracked |
| 3 | position tracked |
| 4 | linear velocity valid |
| 5 | angular velocity valid |

Controller buttons and axes:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | sample time, `XrTime` |
| 8 | 1 | hand |
| 9 | 4 | buttons, `u32` |
| 13 | 4 | trigger, 0 to 1, `f32` |
| 17 | 4 | squeeze, 0 to 1, `f32` |
| 21 | 8 | thumbstick `x, y`, -1 to 1, `f32` each |

Buttons follow the Oculus Touch profile; primary is A or X and secondary is B or Y:

| Bit | Button |
|---|---|
| 0 | primary click |
| 1 | primary touch |
| 2 | secondary click |
| 3 | secondary touch |
| 4 | menu click |
| 5 | thumbstick click |
| 6 | thumbstick touch |
| 7 | trigger touch |
| 8 | thumbrest touch |

Haptics, after `XrHapticVibration`:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | hand |
| 1 | 8 | duration in ns, `i64`; 0 stops any running vibration, and a negative value asks for the shortest vibration the headset supports, as `XR_MIN_HAPTIC_DURATION` (-1) does |
| 9 | 4 | frequency in Hz, `f32`; 0 lets the headset runtime choose |
| 13 | 4 | amplitude, 0 to 1, `f32` |

## 7. Feedback

The client sends at least one feedback datagram per received frame, and, to servers of version 0.1 or later, one display timing record per frame it composes. The body is a record list.

| Tag | Record | Length |
|---|---|---|
| 1 | loss report | `8 + n` |
| 2 | receive times | `12 * n` |
| 3 | frame times | 53 |
| 4 | display timing, from version 0.1 | 24 |

Loss report:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | highest packet counter received, `u64` |
| 8 | `n` | bitmap |

Bit `j` of bitmap byte `i`, least significant bit first, is set if packet counter `highest - 1 - (8i + j)` was received. The client picks `n` to cover the packets since its previous report.

Receive times: `n` entries of packet counter `u64` and client receive time `_us`, for a sample of datagrams. The server uses them with the send timestamps for delay-gradient congestion control. Loss report and receive times have variable length, so they cannot grow; the receive times length must be a multiple of 12.

Frame times record when one frame passed each client stage. A time of 0 means the frame did not reach that stage.

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | stream id |
| 1 | 4 | frame index |
| 5 | 8 | first shard received, `XrTime` |
| 13 | 8 | all blocks reassembled, after FEC recovery |
| 21 | 8 | decode start |
| 29 | 8 | decode end |
| 37 | 8 | composited into the swapchain image |
| 45 | 8 | display time of the submitted frame |

The server joins these with its own encode and send times by frame index to build the latency timeline. Decode end minus decode start is the decoder load signal the server cannot measure itself.

Display timing describes one frame of the client's render loop, after `XrFrameState`:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | predicted display time of the frame being composed, `XrTime` |
| 8 | 8 | predicted display period in ns, `i64` |
| 16 | 8 | latch time: when the client took the newest decoded frame of each eye for this display time, `XrTime` |

A decoded frame can be shown at a display time only if its decode ended before that display time's latch. Later frames of the render loop follow at multiples of the period. The server paces the app so that both eyes of a frame are decoded before a latch, and sets the frame's predicted display time (section 5.3) to that latch's display time. The server ignores a record whose period is outside 1 ms to 100 ms, or whose display time or latch time is more than one second from the server's clock after clock sync.

## 8. Clock sync

The server sends queries; the client answers each one as soon as it arrives. Bytes after the fields below are ignored, so fields can be appended.

Query, server to client:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | kind: 0 |
| 1 | 8 | server send time `t0`, `_ns` |

Response, client to server:

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | kind: 1 |
| 1 | 8 | `t0`, echoed |
| 9 | 8 | query receive time `t1`, `XrTime` |
| 17 | 8 | response send time `t2`, `XrTime` |

With `t3` the server's receive time, the round trip is `(t3 - t0) - (t2 - t1)` and the offset from server time to `XrTime` is `((t1 - t0) + (t2 - t3)) / 2`. The server keeps the offset from the sample with the smallest round trip in a sliding window. The query rate and window length are implementation choices.
