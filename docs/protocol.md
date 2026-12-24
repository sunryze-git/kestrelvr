# KestrelVR protocol

This is the wire format between `kestrel-session` on the PC (server) and the headset client (client). The design behind it is in [architecture.md](architecture.md) section 6, and the threat model in [security.md](security.md).

This document is version 1.12, which `kestrel-proto` and `kestrel-transport` implement. The TCP-only wired mode is not part of it.

## 1. Conventions

- All integers are little-endian. `f32` is IEEE 754 binary32, little-endian.
- Sizes and offsets are in bytes.
- `XrTime` is the headset's OpenXR time in nanoseconds, as `i64`. The server converts it with clock sync (section 8).
- Server times named `_ns` are the server's monotonic clock in nanoseconds, as `u64`.
- `_us` timestamps are the sender's monotonic clock in microseconds, as `u32` that wraps. They are only compared with other timestamps from the same sender.
- Poses and velocities are in one tracking space that the client chooses: right-handed, +Y up, in meters, like an OpenXR reference space. The client locates head and controllers in it (section 6) and submits each frame in it with the eye pose from the frame metadata (section 5.3), so the server never needs to know which space it is. OpenXR clients use `STAGE` where the runtime has one, else `LOCAL`.

## 2. Versioning

The protocol version is a major and a minor number, both `u16`.

- The client sends its version in `Hello`. If the majors differ, the server answers `Close` with reason `VERSION_MISMATCH` and its own version, and closes. Both sides show the user both versions and which side to update.
- With equal majors, each side uses only the features of the lower minor version.
- A minor version may only add: control message types, optional control fields, record tags, fields appended to fixed-layout records, datagram streams, bytes appended to the datagram header, and keys in the discovery record (section 10). A minor version may also add sender behavior that the receiver relies on only when the peer's minor version is at least that one (section 5.2). Every other change is a major bump.
- Tags and message types are never reused for a different meaning within a major version.

| Minor | Adds |
|---|---|
| 1 | the headset vendor id in `Hello` and the audio set in `Hello` and `Welcome` (section 4.5), early recovery requests (section 4.11), in-order shard sending (section 5.2), the audio output stream (section 5.4), the audio playback feedback record (section 7) |
| 2 | recovery from a reference frame: the reference field in `RecoveryRequest` (section 4.11) and in frame metadata (section 5.3) |
| 3 | the microphone: its bit in the audio set (section 4.5), the microphone setting (section 4.9), the microphone stream (section 5.4), the audio capture feedback record (section 7) |
| 4 | settings from the headset: the least bitrate, pacing and parity fields of `Settings` and `SettingsRequest`, and the server's answer to `SettingsRequest` (section 4.9) |
| 5 | the headset's display rate: the display refresh rate in `Hello` (section 4.5), and the server streaming at the headset's display rate (section 4.9) |
| 6 | foveation: the share the client asks for in `Hello` (section 4.5), the share in `Settings` (section 4.9) and the warp in frame metadata (section 5.3) |
| 7 | eye gaze: its bit in the tracking set (section 4.5), the eye gaze record (section 6), and the band and fixed gaze fields of `Settings` (section 4.9) |
| 8 | passthrough: the blend set in `Hello` (section 4.5), the alpha field of `Settings` (section 4.9), and the alpha-blend flag and alpha band in frames (section 5.3) |
| 9 | the headset's eyes: each eye's field of view and the IPD in `Hello` (section 4.5) |
| 10 | hand joints: their bit in the tracking set (section 4.5) and the hand joints record (section 6) |
| 11 | the UDP check before the first `Settings` (section 4.8), and the close reasons `STOPPED` and `UDP_BLOCKED` (section 4.12) |
| 12 | apps: `Apps` and `StartApp` (section 4.13) |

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
| `thousandths` | `u16`, a share from 0 to 1 in thousandths: 250 is 0.25 |
| `gaze_offset` | right and up from straight ahead in the head's view space, each `i16` in tenths of a degree: -50 up is 5 degrees down |
| `alpha_format` | the alpha band's scale, `u8`, 2 or 4, then the height of the picture above the band, `u16` |
| `fov[2]` | two fov (section 5.3), the left eye's first: 32 bytes |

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
| `0x0022` | `Sealed` | either |
| `0x0030` | `SessionRequest` | client to server |
| `0x0031` | `SessionAccept` | server to client |
| `0x0040` | `Settings` | server to client |
| `0x0041` | `SettingsRequest` | client to server |
| `0x0050` | `Heartbeat` | either |
| `0x0060` | `RecoveryRequest` | client to server |
| `0x0070` | `Apps` | server to client |
| `0x0071` | `StartApp` | client to server |

### 4.4 Connection flow

```
client                               server
  Hello             ------------->
                    <-------------   Welcome, or Close(VERSION_MISMATCH)

  first contact only:
  PairStart         ------------->
                                     user enters the code on the PC
                    <-------------   PairResponse
  PairFinish        ------------->
                    <-------------   PairComplete, or Close(PAIRING_FAILED)

  every connection:
  AuthInit          ------------->
                    <-------------   AuthResponse, or Close(AUTH_FAILED)

  sealed from here on:
  SessionRequest    ------------->
                    <-------------   SessionAccept
                                     UDP check
                    <-------------   Settings, or Close(UDP_BLOCKED)

  streaming: Heartbeat, Settings, SettingsRequest, RecoveryRequest, Apps, StartApp, Close
```

Before `AuthResponse`, only `Hello`, `Welcome`, `Close`, the pairing messages, `AuthInit` and `Heartbeat` are valid, in plaintext frames. Any other message in that state is a protocol error. After `AuthResponse`, every frame in both directions is `Sealed` and carries `SessionRequest`, `SessionAccept`, `Settings`, `SettingsRequest`, `Heartbeat`, `RecoveryRequest`, `Apps`, `StartApp` or `Close` inside (section 9.5). The server seals every frame it sends after `AuthResponse`. The client seals every frame from its first `Sealed` frame on, which it sends once `AuthResponse` has arrived. Until that frame arrives, the server also accepts plaintext `Heartbeat` frames.

A client may open a connection and close it without sending `Hello`, to time how fast an address answers. The server treats that as no connection.

`SessionRequest` and `SessionAccept` are each sent once per connection. A second `SessionRequest`, or a second `SessionAccept` on the client, is a protocol error.

### 4.5 Handshake

`Hello`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | version | `version` | yes |
| 2 | codecs | `u32`, codec set | yes |
| 3 | fec | `u32`, FEC set | yes |
| 4 | tracking | `u32`, tracking set | yes |
| 5 | device name, for the server's device list | `string` | no |
| 6 | per-eye size the client asks the server to stream | `view_size` | yes |
| 7 | supported refresh rates, millihertz; empty if the headset runtime does not report them | `u32[]` | yes |
| 8 | headset vendor id | `u32` | no |
| 9 | audio | `u32`, audio set | no |
| 10 | display refresh rate the headset shows now, millihertz | `u32` | no |
| 11 | foveation share the client asks for (section 4.9) | `thousandths` | no |
| 12 | codec the client asks for, from the table below | `u8` | no |
| 13 | blend set: the blend modes the headset shows besides opaque | `u32` | no |
| 14 | field of view of each eye | `fov[2]` | no |
| 15 | IPD, the distance between the eyes, micrometers | `u32` | no |

`Welcome`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | version | `version` | yes |
| 2 | codecs | `u32`, codec set | yes |
| 3 | fec | `u32`, FEC set | yes |
| 4 | tracking | `u32`, tracking set | yes |
| 5 | server name | `string` | no |
| 6 | audio | `u32`, audio set | no |

A client on an OpenXR runtime sends the runtime's `XrSystemProperties` `systemName` as the device name and `vendorId` as the vendor id. The server presents the headset to apps under that name and vendor id where its runtime lets it.

Field 10 is from version 1.5. The client sets it to the rate of the display period its runtime predicted for its latest frame (`XrFrameState` `predictedDisplayPeriod`), or before its first frame to the rate its runtime reports (`xrGetDisplayRefreshRateFB`). It leaves the field out if it knows neither. Field 7 lists the rates the client can switch its display to.

Field 11 is from version 1.6. The client leaves it out to let the server choose. A server of version 1.6 or later encodes the session at the share field 11 names, held to its own least share, or at a share of its own without it.

Field 13 is from version 1.8. Bit 0 means the headset shows the room behind frames that an app alpha-blends (`XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND`). Other bits are reserved. A client leaves the field out when the set is empty. A server of version 1.8 or later that streams alpha to such a headset sets `Settings` field 14.

Field 12 has no protocol version of its own. The client leaves it out to let the server choose, and sets it to ask for a codec of the shared codec set, such as H.265 or AV1, 8-bit or 10-bit. A server whose own codec set holds a 10-bit codec streams the asked codec when both sides support it. `kestrel-session` streams an asked H.265 or AV1 codec and chooses for itself when asked for H.264. Older servers skip the field as an unknown tag and have no 10-bit codec, so a client learns from `Welcome`'s codec set whether the server reads it, and from `Settings` field 1 which codec it streams.

Fields 14 and 15 are from version 1.9. An OpenXR client takes them from `xrLocateViews` for its primary stereo view configuration: field 14 from each view's `fov`, and field 15 from the distance between the two views' positions. It leaves out field 15 while the runtime does not report the positions as valid (`XR_VIEW_STATE_POSITION_VALID_BIT`). The server renders for these fields of view and places the eyes at this distance. Without them it chooses its own.

Fields 2 to 4 and 6 of `Welcome` hold the bitwise AND of both sides' sets; an absent audio field is an empty set. Unknown bits are kept, so a newer peer's bits pass through an older one unchanged.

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
| 3 | eye gaze, from version 1.7 |
| 4 | hand joints, from version 1.10 |

Head pose is always supported and has no bit. Controller pose, controller buttons and axes, haptics, eye gaze and hand joints records (section 6) are sent only when their bit is in `Welcome`'s tracking set. A client sets bit 3 when it can report where the eyes look; it may report that they are not tracked for a while, such as while the runtime does not give the session input focus. A client sets bit 4 when it can report the joints of the hands holding the controllers.

Audio set:

| Bit | Feature |
|---|---|
| 0 | audio output: the server streams what the PC plays for the headset (section 5.4) |
| 1 | microphone: the client streams what the headset's microphone captures (section 5.4) |

The audio output stream and the audio playback record (section 7) are sent only when bit 0 is in `Welcome`'s audio set. The microphone setting (section 4.9), the microphone stream and the audio capture record (section 7) are sent only when bit 1 is in it.

### 4.6 Pairing

Pairing runs once per client and server pair. The client shows a six-digit code and the user types it on the PC. Both sides run CPace on the code, confirm the shared key, and exchange their long-term static public keys sealed under it. Section 9.3 defines the values and the rules that limit guessing.

| Message | Tag | Field | Type | Required |
|---|---|---|---|---|
| `PairStart` | 1 | PAKE suite | `u8` | yes |
| | 2 | client PAKE share, 32 bytes | `bytes` | yes |
| `PairResponse` | 1 | server PAKE share, 32 bytes | `bytes` | yes |
| | 2 | server key confirmation, 64 bytes | `bytes` | yes |
| `PairFinish` | 1 | client key confirmation, 64 bytes | `bytes` | yes |
| | 2 | client static public key, sealed, 48 bytes | `bytes` | yes |
| `PairComplete` | 1 | server static public key, sealed, 48 bytes | `bytes` | yes |

| Suite | Meaning |
|---|---|
| 1 | `CPACE-RISTR255-SHA512` with the inputs of section 9.3 |

The client can send `PairStart` at once, because it knows the code. The server sends `PairResponse` only after the user has entered the code. If the suite is unknown, a value has the wrong length, a PAKE share does not decode or `K` is the identity element, a confirmation or a sealed key does not verify, or the user cancels, the side that notices sends `Close` with `PAIRING_FAILED`. After `PairComplete`, the connection continues with `AuthInit`.

### 4.7 Authentication

Each connection authenticates with a Noise IK handshake using the stored static keys (section 9.4).

| Message | Tag | Field | Type | Required |
|---|---|---|---|---|
| `AuthInit` | 1 | Noise IK message 1 | `bytes` | yes |
| `AuthResponse` | 1 | Noise IK message 2 | `bytes` | yes |

If `AuthInit` does not decrypt or the server does not know the client's key, the server sends `Close` with `AUTH_FAILED`. If `AuthResponse` does not decrypt, the client does the same. The client then offers to pair again on a new connection.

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

When the link is lost (section 4.10), the server keeps the session for a grace period (target 30 s) so the OpenXR app keeps running. A client that reconnects within it authenticates as on any connection and sends the token from its last `SessionAccept`. If the token names a live session that the same client key started, the server sets `resumed` and makes the next frame of every video stream a keyframe. If someone ended that session on the PC while the client was out of reach, the server answers `Close` with `NORMAL` and the reason. KestrelVR's server remembers the last session ended this way until it stops. Otherwise it starts a new session and sets `resumed` to false. Headset sleep, Wi-Fi drops and address changes all go through this path.

When both sides are of version 1.11 or later, the server checks after `SessionAccept` that datagrams pass in both directions. It sends clock sync queries (section 8), every 20 ms in `kestrel-transport`, and the check succeeds when the first answer arrives. Without an answer in 3 s the server closes the connection with `UDP_BLOCKED`. If the connection was to start a new session, that session ends with it. If it resumed one, it counts as a lost link and starts the grace period again.

A client that has not had `Settings` from this server since the user connected gives up on `UDP_BLOCKED` and names the server's UDP port to the user. One that has streamed keeps trying to reconnect, since a returning Wi-Fi link can carry TCP before UDP.

After the check, or right after `SessionAccept` with an older peer, the server sends `Settings` with every field of the lower of both versions set, field 6 aside (section 4.9). The session streams from then on. Packet counters (section 5.1) start at 0 in both directions at the connection's only `SessionAccept`, under the datagram keys of that connection (section 9.6). Frame indexes (section 5.2) continue across a resume, so frames the server dropped while the link was lost leave a gap; a new session starts them at 0. Audio sequence numbers and timestamps (section 5.4) may start anywhere.

### 4.9 Settings

`Settings` and `SettingsRequest` share one body. Absent fields are unchanged.

| Tag | Field | Type |
|---|---|---|
| 1 | codec, from the table in 4.5 | `u8` |
| 2 | per-eye stream size | `view_size` |
| 3 | display refresh rate, millihertz | `u32` |
| 4 | bitrate of each video stream in bit/s: fixed, or the upper bound when adaptive | `u64` |
| 5 | bitrate mode: 0 fixed, 1 adaptive | `u8` |
| 6 | microphone on | `bool` |
| 7 | least bitrate of each video stream in bit/s when adaptive | `u64` |
| 8 | pacing: share of the frame interval over which the server sends a frame of the bitrate's per-frame size. A smaller frame takes proportionally less time, a larger one the same time, and 0 sends each frame at once. | `thousandths` |
| 9 | least parity shards per data shard | `thousandths` |
| 10 | most parity shards per data shard | `thousandths` |
| 11 | foveation: the share of each eye's width and height encoded through the warp of section 5.3. 1000 encodes the whole eye without a warp. | `thousandths` |
| 12 | band: how far the full-resolution band of the warp reaches to each side of its center, as a share of the eye's width and height | `thousandths` |
| 13 | fixed gaze: the direction the band's center follows while the server has no tracked gaze from the client | `gaze_offset` |
| 14 | alpha: each picture carries an alpha band (section 5.3) | `alpha_format` |

Fields 7 to 10 are from version 1.4, field 11 from version 1.6, fields 12 and 13 from version 1.7, and field 14 from version 1.8. A side sends them only to a peer of a version that has them, so a client learns from `Welcome`'s version which settings it can ask for.

The server is authoritative. `Settings` states what is in effect; the codec is always one from the `Welcome` codec set. In adaptive mode the server sets each stream's bitrate between the least bitrate and the bound from the client's feedback (section 7) and sends no `Settings` for those changes. Each FEC block gets the parity that the loss the client reports calls for ([architecture.md](architecture.md) section 5), within the least and most parity; equal values fix it. The client sends `SettingsRequest` when the user changes a setting on the headset, and the server answers with `Settings` showing what it applied, which may differ from the request.

A server of version 1.4 or later answers each `SettingsRequest` with a `Settings` that sets every field it would send after `SessionAccept`. It handles the request in this order:

1. It ignores fields the client's version does not have, and fields 6 and 14, which only the PC changes. A server of version 1.5 or later also ignores field 3.
2. It lowers fields 8 to 10 to at most 1000 and holds fields 4 and 7 within the bitrates it supports, such as no more than its encoder was set up for. A server may take a field 4 above the most it supports as the bitrate the session started with, as KestrelVR's does. It holds field 12 to 100 to 250 and to at most a quarter of field 11, the widest band a side's encoded half takes around the middle of the eye, and each angle of field 13 to 15 degrees either way.
3. If the least bitrate is then above the bitrate, or the least parity above the most, it sets the one of the pair the request left out to the other's value. If the request set both, it lowers the least to the most.
4. It applies fields 4, 5, 7 to 10, 12 and 13 from the next frame it sends.
5. Fields 1 to 3 and 11 decide the encoder's setup and what apps render, so the server may keep them until the session ends. Its answer then holds the values in effect. A client that wants another eye size or foveation for its next session sends it in `Hello` field 6 or 11. The server may stream a smaller size than field 6 asks for, such as when its encoder takes no larger size at the display rate, and field 2 names the size it streams.

From version 1.5, field 3 is the rate the headset's display refreshes at, and the server streams at that rate. The server takes it from `Hello` field 10. Without field 10, it takes the rate in `Hello` field 7 if that field holds exactly one, or else a rate of its own. During the session it follows the display period of the client's display timing records (section 7). When the period has shown another rate for several records in a row, the server sends `Settings` with that rate in field 3. A client of version 1.5 or later changes its display rate on its own runtime, and does not ask the server for it.

The server sets field 14 in the `Settings` after `SessionAccept` when the client set bit 0 of `Hello` field 13 and the server encodes the alpha band, and leaves it out otherwise. It stays the same for the session.

The server sets field 6 in the `Settings` after `SessionAccept` when bit 1 is in `Welcome`'s audio set, and leaves it out otherwise. The client opens its microphone and sends the microphone stream only while the last field 6 it received is true; absent counts as false. When field 6 changes to false, the client stops capturing at once, and the server drops microphone packets that arrive after it sent the change.

### 4.10 Keepalive

`Heartbeat` has no fields. Each side sends one whenever it has sent no other frame for 500 ms. A side that receives no frame for 2 s treats the link as lost. More than 2 s without an authenticated datagram from the peer (section 9.6) also marks the link as lost, on both sides. So that the client always has datagrams to watch, the server sends a clock sync query (section 8) at least every 500 ms after `SessionAccept`. A lost link starts the grace period in section 4.8; it does not end the session.

### 4.11 Recovery request

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | stream id | `u8` | yes |
| 2 | first frame index the client could not decode | `u32` | no |
| 3 | reference: the frame index the server may predict the next frame from | `u32` | no |

The client sends `RecoveryRequest` when a frame of a stream cannot be reassembled or decoded, or when the frame it references (section 5.3) is not the last frame the client passed to its decoder. Until the stream recovers, the client drops its frames.

Without field 3, the server makes the next frame of that stream a keyframe. From version 1.2, the client sets field 3 to the last frame of the stream it passed to its decoder, provided no frame it passed there since the last keyframe failed to decode. The server may then predict the next frame from that frame alone, if it still holds it, instead of sending a keyframe. The client sets field 3 only for a server of version 1.2 or later.

The frame after a lost one is predicted from it and is lost too, unless the request reaches the server before that frame is encoded. So the client sends the request as soon as it knows a frame cannot be reassembled: with a server of version 1.1 or later, when a block has lost more shards than it has parity shards (section 5.2), without waiting for a later frame or the frame's deadline.

A server of version 1.2 or later ignores a request whose field 2 names a frame sent before the last keyframe of the stream, or, with field 3, before the last frame it sent in answer to a request. Such a request was sent before the answer arrived. So that a lost answer is noticed at once, a client of version 1.2 or later sends a request for every frame it cannot reassemble, and for the first frame after that it cannot decode because its reference is missing. It also repeats a request that has not been answered after the frame deadline, 100 ms in `kestrel-transport`.

### 4.12 Close

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | reason | `u16` | yes |
| 2 | sender's protocol version | `version` | no; set with `VERSION_MISMATCH` |
| 3 | detail for logs and the user | `string` | no |

| Reason | Name | Meaning |
|---|---|---|
| 0 | `NORMAL` | The session is over: someone ended it on either side, or the server cannot stream to this client. The detail, if set, is for the user. The server ends the session without a grace period, and the client does not reconnect on its own. |
| 1 | `VERSION_MISMATCH` | Major versions differ. |
| 2 | `PAIRING_FAILED` | Pairing did not complete: the code did not match, the user cancelled, or the PC is not accepting pairing. The detail says which. |
| 3 | `AUTH_FAILED` | The Noise handshake failed, or the server does not know the client's key. |
| 4 | `PROTOCOL_ERROR` | A frame was malformed or unexpected. |
| 5 | `BUSY` | Another headset is streaming. |
| 6 | `STOPPED` | The server is stopping, from version 1.11. The client keeps trying to reconnect, since the server may start again. |
| 7 | `UDP_BLOCKED` | The UDP check of section 4.8 failed, from version 1.11. |

Inside a session only `NORMAL` ends it. A `Close` with any other reason ends the connection and counts as a lost link (section 4.10), so the server keeps the session for the grace period and the client may reconnect. A client of version 1.10 treats `STOPPED` this way too. A receiver shows an unknown reason as its number. The sender closes the TCP connection after `Close`. Before `AuthResponse` a `Close` ends only its connection, since that connection belongs to no session yet; after it, `Close` is only accepted inside `Sealed`.

### 4.13 Apps

From version 1.12, the server can tell the client which apps the PC can start, and the client can ask for one. The user picks an app on the headset while no app runs, so the headset does not stay on an empty stream.

`Apps`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | running: OpenXR apps connected to the PC's runtime | `u16` | yes |
| 2 | apps: a record list (section 3) with one record of tag 1 per app, whose value is the app's field set below | `bytes` | yes |
| 3 | why the PC's last start failed, a sentence for the user | `string` | no |

An app's field set:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | id | `string` | yes |
| 2 | name | `string` | yes |
| 3 | source: 0 a game in the PC's Steam library, 1 any other app; other values read as 1 | `u8` | yes |
| 4 | the PC started the app and waits for it to connect | `bool`, false if left out | no |

Records of other tags in field 2 are skipped, so a later version can add to the list.

`StartApp`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | the id of an app in the last `Apps` | `string` | yes |

The server sends `Apps` after the session's `Settings` when it has apps to offer, and again whenever one of its fields changes. A client that resumes gets the last `Apps` again after `Settings`. Each `Apps` replaces the last. KestrelVR's server keeps the message within a control frame by sending at most 200 apps, with ids, names and the error at most 120 bytes each ([server.md](server.md#apps)). A server that sends none offers no apps, and the client shows no list.

The client sends `StartApp` when the user chooses an app. For an app in its list, the server answers with an `Apps` that marks the app as starting. A later `Apps` clears the mark once an app connects, or when the start failed, with field 3 saying why. Several apps can be starting at once. The server ignores an id it did not list. A side sends neither message to a peer older than 1.12.

## 5. Datagrams

One UDP socket on each side carries every stream. Each datagram is one header followed by a body.

### 5.1 Common header

| Offset | Size | Field |
|---|---|---|
| 0 | 1 | version: the protocol major version |
| 1 | 1 | header length `H`: offset of the body |
| 2 | 1 | stream id |
| 3 | 8 | packet counter, `u64` |

The packet counter counts every datagram one side sends in a session, across all streams. The first datagram has counter 0, and a counter never repeats within a connection. Counters start at 0 at the connection's only `SessionAccept`, so a resumed session starts again from 0 on its new connection. The receiver uses it for loss detection, feedback and replay protection, and it is part of the AEAD nonce (section 9.6). Counter 2^64 - 1 is never sent.

`H` is 11 for non-media streams, 19 for audio streams and 26 for media streams. A minor version may append header fields, making `H` larger; a receiver skips bytes between the fields it knows and `H`. The receiver drops a datagram whose version differs from its own major, whose `H` is smaller than its stream requires, or that is shorter than `H` plus the 16-byte tag. The body is encrypted and the tag follows it (section 9.6); the sizes and layouts in sections 5.2 to 8 are those of the decrypted body.

| Stream id | Stream | Direction | Body |
|---|---|---|---|
| `0x00` | clock sync | both | section 8 |
| `0x01` | input | both | record list, section 6 |
| `0x02` | feedback | client to server | record list, section 7 |
| `0x10` | video, left eye | server to client | shard payload |
| `0x11` | video, right eye | server to client | shard payload |
| `0x20` | audio output | server to client | Opus packet, section 5.4 |
| `0x21` | microphone | client to server | Opus packet, section 5.4 |

Ids `0x10` to `0x1f` are media streams and use the shard header. Ids `0x20` to `0x2f` are audio streams and use the audio header. Datagrams on unknown streams are dropped.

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

Shards `0` to `k - 1` of a block are data shards and `k` to `k + m - 1` are parity shards. A datagram with `k = 0` or a shard index of `k + m` or more is dropped. Without FEC, `m` is 0. The server chooses `m` for each block, so it may differ between blocks and frames.

From version 1.1, the server sends the shards of a frame in order: block by block, and within a block by shard index. Each therefore has a higher packet counter than the shards before it. A shard that has not arrived when a later shard of the same frame has is lost, unless the network reorders datagrams. A client that has seen datagrams arrive out of counter order allows for that reordering before it counts such a shard as lost. It relies on the order only when the server's version is 1.1 or later.

### 5.3 Frame payload

The server builds one frame payload per encoded frame and stream:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | frame length `F`, `u32`, including these 7 bytes |
| 4 | 1 | block count, at least 1 |
| 5 | 2 | metadata length `M`, `u16` |
| 7 | `M` | metadata: a field set |
| `7 + M` | `F - 7 - M` | encoded bitstream |

The encoded bitstream of an H.264 or H.265 frame is one access unit in Annex B form, with the parameter sets before a keyframe. An AV1 frame is one temporal unit of OBUs that carry their size fields: a temporal delimiter, the sequence header before a key frame, and the frame.

The payload is cut into shards of one size `S` for the whole frame, zero-padding the last one. Consecutive data shards form blocks, numbered from 0; each block gets its own `k` and `m`, and parity is computed per block. Reassembly concatenates the data shards of all blocks in order and truncates to `F`. `S` is at least `7 + M`, so the first data shard of block 0 holds the prefix and metadata, and the receiver learns the block count from that shard.

Metadata:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | predicted display time the frame was rendered for | `XrTime` | yes |
| 2 | eye pose the frame was rendered with | pose | yes |
| 3 | field of view | fov | yes |
| 4 | flags: bit 0 set for a keyframe, bit 1 for an alpha-blended frame | `u8` | yes |
| 5 | reference: index of the frame this frame is predicted from | `u32` | no |
| 6 | foveation: the warp from the eye image to the encoded picture | foveation | no |

A frame that is not a keyframe references one earlier frame of its stream. From version 1.2, the server sets field 5 on every such frame for a client of version 1.2 or later, and a frame without it references the frame before it. A client passes a frame that is not a keyframe to its decoder only if the frame it references is the last frame of the stream it passed there. The frames in between never reach the decoder, so it sees a stream in which every frame references the frame decoded before it and needs no more picture buffers than an unbroken stream.

A server that paces to the client (section 7) sets the display time to a headset display time, and a client may hold the frame until then.

From version 1.8, a server whose `Settings` field 14 is set sets flag bit 1 on each frame the app ended with `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND`. The frame's colour is then premultiplied by its alpha, and its alpha band holds the alpha. The client shows such a frame alpha-blended with the room, and every other frame opaque.

#### Alpha band

With `Settings` field 14, each picture is taller than its colour: the colour fills rows 0 to `H - 1`, where `H` is the field's height, and an alpha band lies below it in the luma plane. For a picture `W` wide and the field's scale `n`:

- The alpha image is `floor(W / n)` texels wide and `ceil(H / n)` tall. Each texel is the mean alpha of the `n` by `n` block of picture pixels it covers, in the picture's coordinates, so the foveation warp maps alpha as it maps colour.
- The band starts at row `B`, `H + 4` rounded up to a multiple of 16, and has `R` rows: `ceil(ceil(H / n) / n)` rounded up to an even number. The picture is `B + R` rows tall.
- The alpha image is cut into `n` strips of `R` rows, top to bottom. Strip `s` lies in columns `s * floor(W / n)` onward. Columns past the last strip repeat its last column.
- Alpha 0 to 1 maps to luma codes 0 to the largest code. The band's chroma is the neutral value. Rows `H` to `B - 3` repeat the colour's last row. Rows `B - 2` and `B - 1` repeat the band's first row with neutral chroma, so a decoder's chroma filter at the band's first row does not reach the colour.
- A frame without flag bit 1 has a band of alpha 1, which the client ignores.

`kestrel-proto`'s `AlphaBand` computes the layout.

Pose, 28 bytes, after `XrPosef`:

| Offset | Size | Field |
|---|---|---|
| 0 | 16 | orientation quaternion `x, y, z, w`, `f32` each |
| 16 | 12 | position `x, y, z` in meters, `f32` each |

Fov, 16 bytes, after `XrFovf`: `angle_left`, `angle_right`, `angle_up`, `angle_down` in radians, `f32` each.

From version 1.6, a server whose `Settings` field 11 is below 1000 sets field 6 on every frame to a client of version 1.6 or later. A frame without it is the eye image itself, or the eye image scaled uniformly if the picture is smaller. The client draws a frame with field 6 by mapping each position of the eye image to the picture through the warp, so that the picture is shown at the eye's size.

Foveation, 24 bytes or more, `f32` each:

| Offset | Field |
|---|---|
| 0 | x center |
| 4 | y center |
| 8 | x scale |
| 12 | y scale |
| 16 | x band |
| 20 | y band |

A receiver ignores bytes after the first 24, which a later version may append, and rejects a record whose values are not finite or out of range. Positions are fractions of the image's width or height from its left or top edge, the same in the eye image and the picture. On each axis, the center lies above 0 and below 1. The scale is the picture's length over the eye image's, above 0 and at most 1. The band, 0 to 0.5, is how far the full-resolution band reaches to each side of the center in the eye image.

The warp is separable. On each axis and each side of the center, with `L` the side's length (the center, or 1 minus it) and `s` the scale, the band is `r = min(band, s * L / 2)`, and `k = L * (1 - s) / ((s * L - r) * (L - r))`, or 0 when `s` is 1. A distance `d` from the center in the eye image lands at distance `e` from the center in the picture, on the same side:

```text
e = d / s                                for d <= r
e = r / s + t / (s * (1 + k * t))        for d > r, t = d - r
```

Each side's edge lands on the picture's edge. The inverse is `d = s * e` for `e <= r / s`, and `d = r + s * u / (1 - s * k * u)` with `u = e - r / s` past it. `kestrel-foveation` implements both ([encode.md](encode.md#foveation)).

### 5.4 Audio

| Offset | Size | Field |
|---|---|---|
| 0 | 11 | common header, `H` >= 19 |
| 11 | 4 | sequence number, `u32`, wrapping, per stream |
| 15 | 4 | timestamp, `u32`, wrapping: position of the packet's first sample in the sender's stream, in 48 kHz sample periods |
| 19 | `H - 19` | extension, skipped |
| `H` | rest | one Opus packet |

Both audio streams use this header and body: the audio output stream from the server and, from version 1.3, the microphone stream from the client. The microphone stream carries what the headset's default capture device records; a mono microphone fills both channels with the same samples.

The body is one Opus packet ([RFC 6716](https://www.rfc-editor.org/rfc/rfc6716)) holding 10 ms of audio, 480 samples per channel at 48 kHz, in two channels, left then right. Each packet's sequence number is one more than the previous packet's. Its timestamp is 480 more, or more than that where the sender discarded samples instead of sending them.

The receiver orders packets by sequence number and plays them after a short, fixed delay. It conceals a packet that is missing when its turn comes with Opus packet loss concealment (decoding without a packet, RFC 6716 section 4.4), and drops a packet that arrives after its turn. Audio has no FEC. Concealment covers isolated 10 ms losses, and Opus in-band FEC works only in the SILK and hybrid modes, which a sender in the CELT-only low-delay mode (`OPUS_APPLICATION_RESTRICTED_LOWDELAY`) does not use.

The sender's and the receiver's audio clocks drift apart. The receiver resamples by a fraction of a percent to hold its delay, so its buffer neither grows nor drains.

## 6. Input

The input stream body is a record list. The client sends head and controller records as soon as it samples them, each datagram carrying the latest full state rather than changes. The server sends haptics records on the same stream. A lost haptics record is not resent.

| Tag | Record | Direction | Length |
|---|---|---|---|
| 1 | head pose | client to server | 61 |
| 2 | controller pose | client to server | 90 |
| 3 | controller buttons and axes | client to server | 29 |
| 4 | haptics | server to client | 17 |
| 5 | eye gaze, from version 1.7 | client to server | 21 |
| 6 | hand joints, from version 1.10 | client to server | 400 |

Velocity, 24 bytes, after `XrSpaceVelocity`: linear `x, y, z` in m/s, then angular `x, y, z` in rad/s, `f32` each. Both are at the sample time and in the tracking space; the angular velocity is the rotation axis scaled by the rate. A part whose valid flag is clear holds no information.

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
| 13 | 4 | amplitude, `f32`; the client clamps it to 0 to 1 and treats a value that is not finite as 0 |

A haptics record replaces any vibration running on that hand, as `xrApplyHapticFeedback` does.

Eye gaze, one direction for both eyes:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | sample time, `XrTime` |
| 8 | 1 | pose flags |
| 9 | 12 | direction `x, y, z`, `f32` each: a unit vector in the view space of the head, -Z straight ahead, +X right, +Y up |

The direction is a tracked gaze when the orientation valid and orientation tracked flags are both set. An OpenXR client takes it from `XR_EXT_eye_gaze_interaction`'s gaze pose located in the `VIEW` reference space, with that pose's flags. The server moves the warp's band toward where a tracked gaze meets each eye's image and back to the fixed gaze of `Settings` field 13 when the gaze is not tracked or has not come for a while. The client sends the record with each head pose while the gaze action is active.

Hand joints, the hand holding one controller:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | sample time, `XrTime`: the time of the controller pose record sampled with it |
| 8 | 1 | hand |
| 9 | 1 | flags |
| 10 | 390 | 26 joints of 15 bytes each, in `XrHandJointEXT` order from the palm to the little finger's tip |

Joint, located in the controller's grip space at the sample time:

| Offset | Size | Field |
|---|---|---|
| 0 | 6 | position `x, y, z`, `i16` each, in tenths of a millimeter |
| 6 | 8 | orientation quaternion `x, y, z, w`, `i16` each, scaled by 32767 |
| 14 | 1 | radius, `u8`, in tenths of a millimeter |

A sender rounds each value and saturates it at the field's range. A receiver divides the orientation by its length, and takes an orientation of all zeros as the identity.

Flags bit 0 means active: the joints hold the hand's current pose. Other bits are reserved. While bit 0 is clear the joints hold no information and are sent as zeros. A client sends the record with the controller pose of the same hand while it tracks that hand from the controller and knows every joint's position and orientation. It may send one with bit 0 clear when it stops. The server treats a hand as inactive when bit 0 is clear or when no record has come for that hand for a while.

An input datagram with a head pose, an eye gaze and, for each hand, a controller pose, controller buttons and axes and hand joints is 1179 bytes: the 11-byte header, 1152 bytes of records and the 16-byte tag. It fits a 1500-byte MTU, as does a media datagram with the largest shard payload `kestrel-transport` allows (1400 bytes of payload, 1442 in all).

## 7. Feedback

The client sends at least one feedback datagram per received frame, and one display timing record per frame it composes. The body is a record list.

| Tag | Record | Length |
|---|---|---|
| 1 | loss report | `8 + n` |
| 2 | receive times | `12 * n` |
| 3 | frame times | 53 |
| 4 | display timing | 24 |
| 5 | audio playback | 12 |
| 6 | audio capture | 12 |

Loss report:

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | highest packet counter received, `u64` |
| 8 | `n` | bitmap |

Bit `j` of bitmap byte `i`, least significant bit first, is set if packet counter `highest - 1 - (8i + j)` was received. The client picks `n` to cover the packets since its previous report.

Receive times: `n` entries of packet counter `u64` and client receive time `_us`, for a sample of datagrams. The server uses them with the send timestamps for delay-gradient congestion control, so the sample should cover every frame; `kestrel-transport` reports every fourth media datagram, timed when the socket returned it. Loss report and receive times have variable length, so they cannot grow; the receive times length must be a multiple of 12.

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

Audio playback ties a sample of the audio output stream (section 5.4) to the time the headset plays it:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | timestamp of a sample, as in section 5.4 |
| 4 | 8 | when the headset's audio output plays that sample, `XrTime` |

While it plays audio, the client sends one at least once a second, for a sample it has just handed to its audio output. Timestamps count decoded samples, and Opus delays decoded audio by the encoder's lookahead, so the sample played at timestamp `t` is the one the server captured at `t` minus its encoder's lookahead. The server compares the play time with that capture time to measure audio latency.

Audio capture, from version 1.3, ties a sample of the microphone stream (section 5.4) to the time the headset captured it:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | timestamp of a sample, as in section 5.4 |
| 4 | 8 | when the headset's microphone captured the sample a decoder outputs at that timestamp, `XrTime` |

While it sends the microphone stream, the client sends one at least once a second. The decoder's output at timestamp `t` is the sample the client encoded at `t` minus its encoder's lookahead, so the client states the capture time of that earlier sample and the server need not know the client's encoder. The server compares the time its output takes in the sample at `t` with the capture time to measure microphone latency.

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

With `t3` the server's receive time, the round trip is `(t3 - t0) - (t2 - t1)` and the offset from server time to `XrTime` is `((t1 - t0) + (t2 - t3)) / 2`. The server keeps the offset from the sample with the smallest round trip in a sliding window. The window length is an implementation choice, and the query rate too, as long as queries are at most 500 ms apart (section 4.10).

## 9. Security

Pairing turns a short code into an exchange of long-term static keys. Every connection then runs a Noise handshake with those keys and derives fresh keys for the control channel and the datagrams.

### 9.1 Primitives

| Use | Primitive | Specification |
|---|---|---|
| Static and ephemeral keys | X25519 | RFC 7748 |
| Pairing | CPace, cipher suite `CPACE-RISTR255-SHA512` | [draft-irtf-cfrg-cpace-21](https://datatracker.ietf.org/doc/draft-irtf-cfrg-cpace/) |
| Authentication | Noise protocol `Noise_IK_25519_ChaChaPoly_SHA256` | [Noise revision 34](https://noiseprotocol.org/noise.html) |
| Encryption | ChaCha20-Poly1305, 16-byte tag | RFC 8439 |
| Key derivation | HKDF-SHA256 | RFC 5869 |

HKDF labels are ASCII strings without a terminator. `||` is concatenation.

### 9.2 Handshake transcript

```
th = SHA-256(Hello frame || Welcome frame)
```

Each frame is taken as it was on the wire, from the start of its length field to the end of its body. Pairing (section 9.3) and authentication (section 9.4) both depend on `th`, so a changed version or capability set in `Hello` or `Welcome` makes them fail.

### 9.3 Pairing

The client generates the code: six decimal digits, uniformly random, shown to the user in two groups of three. CPace runs in the initiator-responder setting with the client as initiator A and the server as responder B:

| CPace input | Value |
|---|---|
| `PRS` | the code as six ASCII digits |
| `CI` | `th` |
| `sid` | empty |
| `ADa`, `ADb` | empty |

1. The client computes `Ya` as in draft sections 7 and 8.3 and sends `PairStart` with suite 1 and `Ya`.
2. After the user has entered the code on the PC, the server computes `Yb` and `ISK`, aborting if `Ya` does not decode or `K` is the identity element. It sends `PairResponse` with `Yb` and `Tb`.
3. The client computes `ISK`, with the same aborts for `Yb`, and checks `Tb`. It sends `PairFinish` with `Ta` and its static public key sealed under `seal_c`.
4. The server checks `Ta` and opens the client's key. It sends `PairComplete` with its static public key sealed under `seal_s`.
5. The client opens the server's key.

Key confirmation follows draft section 10.4, with HMAC-SHA512 as the MAC. With `sid` and the associated data empty:

```
mac_key = SHA-512("CPaceMac" || ISK)
Ta      = HMAC-SHA512(mac_key, lv_cat(Ya, ""))
Tb      = HMAC-SHA512(mac_key, lv_cat(Yb, ""))
seal_c  = HKDF-SHA256(salt = "", IKM = ISK, info = "KestrelVR 1 pair client", L = 32)
seal_s  = HKDF-SHA256(salt = "", IKM = ISK, info = "KestrelVR 1 pair server", L = 32)
```

An abort sends `Close` with `PAIRING_FAILED` and ends the run like a mismatch: the code is used up. Both sides compare tags in constant time. A sealed key is the ChaCha20-Poly1305 encryption of the 32-byte X25519 public key with an all-zero nonce and empty associated data: 32 bytes of ciphertext followed by the tag. Each sealing key encrypts one message, so the nonce is never reused.

The connection continues with section 9.4, using the keys just exchanged. The client stores the server's key once `AuthResponse` has been verified on that connection, and uses it for the server address it connected to from then on. The server stores the client's key once a `SessionRequest` from the client has arrived in a `Sealed` frame, which shows that the client finished the handshake. It adds an entry for that public key, or updates the entry that already has it; it never replaces an entry because a device name matches, since `Hello` names are chosen by the sender.

Guessing is limited to one online guess per code, a 10^-6 chance:

- The client generates a new code for every `PairStart` and discards it after that run, whatever the outcome. It starts pairing only when the user asks and does not retry on its own.
- The server accepts `PairStart` only while a program that asks the user for the code is open on the PC, and runs one pairing at a time; another `PairStart` meanwhile gets `Close` with `PAIRING_FAILED`. A code the user enters serves one run, failed or not. The server gives up with `PAIRING_FAILED` after 2 minutes without a code.

### 9.4 Authentication

The client is the Noise initiator and the server the responder. The client takes the server's static key from pairing as the IK pre-message.

| Parameter | Value |
|---|---|
| Protocol name | `Noise_IK_25519_ChaChaPoly_SHA256` |
| Prologue | `th` |
| Payload of both messages | a field set (section 3), empty in this version |

With empty payloads, `AuthInit` carries 96 bytes and `AuthResponse` 48. A receiver skips unknown tags in a payload.

The server reads message 1, which reveals the client's static key, and checks it against its paired clients, or on a pairing connection against the key from `PairFinish`, before it writes message 2. It changes no session state until a `SessionRequest` has arrived in a `Sealed` frame, so a replayed `AuthInit` costs it one handshake and nothing else.

After message 2, both sides take the two 32-byte Split() outputs of Noise section 5.2, `k1` and `k2`, and the handshake hash `h`, and derive the connection keys:

```
PRK = HKDF-Extract(salt = h, IKM = k1 || k2)
key = HKDF-Expand(PRK, info = label, L = 32)
```

| Label | Key |
|---|---|
| `KestrelVR 1 control c2s` | control frames, client to server |
| `KestrelVR 1 control s2c` | control frames, server to client |
| `KestrelVR 1 datagram c2s` | datagram key for epoch 0, client to server |
| `KestrelVR 1 datagram s2c` | datagram key for epoch 0, server to client |

`k1` and `k2` are not used for anything else.

### 9.5 Sealed control frames

`Sealed`:

| Tag | Field | Type | Required |
|---|---|---|---|
| 1 | Noise transport message | `bytes` | yes |

The transport message is the ChaCha20-Poly1305 encryption of the inner message under the sender's control key, with empty associated data, as a Noise `CipherState` produces it (Noise sections 5.1 and 12.3). The nonce is 4 zero bytes followed by the frame number `n` as `u64`. `n` counts the sender's `Sealed` frames from 0.

Inner message:

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | message type, `u16` |
| 2 | rest | body: a field set |

The inner message is at most 65 514 bytes, so the outer frame stays within the limit of section 4.1. It follows the rules of a plaintext frame: an unknown type is ignored, and a message not valid after `AuthResponse` is a protocol error.

After `AuthResponse`, a frame that is not `Sealed` or does not decrypt ends the connection without `Close` and counts as a lost link (section 4.10). An injected frame can therefore cut the link but not end the session.

### 9.6 Datagram protection

| Offset | Size | Field |
|---|---|---|
| 0 | `H` | header (sections 5.1, 5.2 and 5.4), in the clear |
| `H` | `b` | body, encrypted |
| `H + b` | 16 | Poly1305 tag |

Each datagram is ChaCha20-Poly1305 encrypted under the sender's datagram key for the counter's epoch. The associated data is the header, the first `H` bytes of the datagram (offsets 0 to `H - 1`), including extension bytes the receiver does not understand. The nonce:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | direction, `u32`: 0 client to server, 1 server to client |
| 4 | 8 | packet counter, `u64` |

The keys change every 2^20 datagrams. The epoch of a datagram is its counter shifted right by 20 bits. Epoch 0 uses the datagram key from section 9.4, and each later epoch's key is REKEY of the previous one (Noise section 4.2): the first 32 bytes of the ChaCha20-Poly1305 encryption of 32 zero bytes under the previous key, with nonce 4 zero bytes followed by 8 bytes of `0xff` and empty associated data. A sender erases a key once it has sent the first datagram of the next epoch.

The receiver keeps the highest authenticated counter `hi`, a 4096-bit replay window below it, and the keys of the epoch of `hi`, `E`, and of `E - 1`. For each datagram with counter `c`:

1. Drop it if it fails the checks of section 5.1.
2. Drop it if `c + 4096 <= hi` or `c` is marked in the window.
3. Drop it unless its epoch is `E - 1`, `E` or `E + 1`. Before the first authenticated datagram, `E` is 0 and the window is empty.
4. Decrypt it, deriving the key of `E + 1` if needed. Drop it if the tag does not verify.
5. Mark `c` in the window. If `c > hi`, set `hi` to `c`. If the epoch was `E + 1`, erase the key of `E - 1`.

Only datagrams that pass all five steps count for loss reports, receive times and link liveness. A receiver that has counted 2^36 failed decryptions on one connection closes it with `PROTOCOL_ERROR`.

Counters start at 0 only at a connection's single `SessionAccept` (section 4.8), and a resumed session runs on a new connection with new keys, so no key and nonce pair repeats. Datagrams from the previous connection fail to decrypt and are dropped.

## 10. Discovery

A server may advertise itself with multicast DNS ([RFC 6762](https://www.rfc-editor.org/rfc/rfc6762)) and DNS-SD ([RFC 6763](https://www.rfc-editor.org/rfc/rfc6763)) so that a client can list the PCs on its network. A client never depends on it: an address entered by the user works the same way.

| Record | Value |
|---|---|
| Service type | `_kestrelvr._udp.local.` |
| Instance name | The server name, cut to 63 bytes at a character boundary. A responder that finds the name taken appends ` (2)`, ` (3)` and so on. |
| SRV | Port: the TCP control port of section 4. Target: `kestrelvr-` followed by the first 8 hex digits of `fp`, in `.local.`, so it does not collide with the host name another responder publishes. |
| A, AAAA | The address the server listens on; for an unspecified address, the addresses of the interface the answer goes out on |
| TXT | The keys below |

| Key | Value |
|---|---|
| `txtvers` | `1`, the format of this record |
| `name` | The server name, as in `Welcome`, cut to 250 bytes at a character boundary |
| `proto` | The server's protocol version, as `MAJOR.MINOR` in decimal |
| `fp` | The key fingerprint: the first 16 bytes of the SHA-256 of the server's 32-byte static public key (section 9), as 32 lowercase hex digits |
| `udp` | The UDP port of section 4.8 in decimal, present only when the server uses a fixed one |

A client ignores keys it does not know and a record whose `txtvers` is not `1` or that lacks `proto` or `fp`. It may list a server with a different major version, but must say that it cannot connect to it.

The fingerprint only tells a client which stored server key to use (section 9.4) when the server's address has changed. Anyone on the network can advertise any fingerprint, so a client never treats a record as proof of a key: a server that does not hold the private key fails the Noise handshake, and pairing still needs the code. The record holds nothing that `Welcome` does not already send in the clear, apart from the fingerprint and a fixed UDP port, which a passive observer sees in the datagrams of any session.
