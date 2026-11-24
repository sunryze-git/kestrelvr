# Server

`kestrel-server` is the long-lived daemon of [architecture.md](architecture.md) section 4. It listens for headsets, starts `kestrel-session` when one connects, owns pairing, the list of paired headsets and the settings, and tracks the session's state. All of it is on a D-Bus API on the session bus. The `kestrel` CLI and the dashboard ([dashboard.md](dashboard.md)) are clients of that API. The daemon holds no Vulkan device and links neither Monado nor an encoder.

| Crate | Job |
|---|---|
| `kestrel-server` | The daemon binary |
| `kestrel-cli` | The `kestrel` binary |
| `kestrel-dbus` | The API: bus names, the types of arguments and properties, error names, and `ServerProxy` for clients |
| `kestrel-session-link` | The private channel between the daemon and the session it starts |

## Running

During development, build the workspace and the session ([session.md](session.md#running)), then start the daemon in a terminal:

```sh
nix develop --command cargo build --workspace
nix develop --command cargo run -p kestrel-server -- --session build/session/kestrel-session
```

In a second terminal, `cargo run -p kestrel-cli -- status`, or `target/debug/kestrel status` after a build. To pair the desktop client, run `kestrel pair`, then `kestrel-client 127.0.0.1:9770 --pair --headless` in a third terminal and type its code at the `kestrel pair` prompt. Later runs of the client leave out `--pair`; each connection starts a session.

| Flag | Environment | Effect |
|---|---|---|
| `--session PATH` | `KESTREL_SESSION` | Program to start for each headset. Default: `kestrel-session` next to `kestrel-server`, else `kestrel-session` on `PATH`. |
| | `KESTREL_CONFIG_DIR` | Key and settings directory instead of `$XDG_CONFIG_HOME/kestrelvr` ([security.md](security.md), "Keys on disk"). The session inherits it. |
| | `DBUS_SESSION_BUS_ADDRESS` | The bus to serve on. |
| | `RUST_LOG` | Log filter, `info` by default. Logs go to standard error. |

The session inherits the daemon's environment, including `XDG_RUNTIME_DIR`, where Monado creates its IPC socket, and `PIPEWIRE_RUNTIME_DIR`.

Only one daemon may own the bus name. A second one exits with `cannot own io.github.sunryze_git.KestrelVR on the session bus; is kestrel-server already running?`. SIGTERM or SIGINT stops the session, then the daemon.

### systemd

`crates/kestrel-server/kestrel-server.service` is a user unit of `Type=dbus` that runs `/usr/bin/kestrel-server`; a package that installs elsewhere changes `ExecStart`. To use it with a build from this tree:

```sh
mkdir -p ~/.config/systemd/user
sed "s|/usr/bin/kestrel-server|$PWD/target/release/kestrel-server --session $PWD/build/session/kestrel-session|" \
  crates/kestrel-server/kestrel-server.service > ~/.config/systemd/user/kestrel-server.service
systemctl --user daemon-reload
systemctl --user start kestrel-server
journalctl --user -u kestrel-server -f
```

`systemctl --user enable kestrel-server` starts it with each login.

## Sessions

The daemon binds the `listen` setting and waits until a connection is pending on it, without accepting it. Then it starts the session program with two descriptors and the settings in its environment:

| Descriptor or variable | Value |
|---|---|
| 3, named by `KESTREL_LISTEN_FD` | The listening TCP socket |
| 4, named by `KESTREL_LINK_FD` | One end of a Unix socket pair, the link |
| `KESTREL_NAME` | The `name` setting |
| `KESTREL_UDP_PORT` | The `udp-port` setting |
| `KESTREL_ADVERTISE_UDP_PORT` | The `advertised-udp-port` setting, unset if empty |

The session accepts headsets on the listener with `Server::from_listener`, so the pending connection reaches it, and so do reconnects during its grace period. The daemon does not watch the listener while a session runs, and starts the next session when one is pending after the last one exited. A session runs as [session.md](session.md) describes: it waits for a headset, streams to it, and exits when the stream ends. A headset that fails to pair leaves the session waiting for the next one.

If the program cannot be started, the daemon closes the pending connections, so the headset fails at once instead of timing out, and sets `LastError`. If the session exits with a status other than 0 or a signal other than the daemon's SIGTERM, `LastError` names it. After a failure within 5 s of the start, the daemon waits 5 s before it starts another. `StopSession`, revoking the streaming headset and stopping the daemon send the session SIGTERM, and SIGKILL 10 s later if it is still running.

Settings apply to the next session. A new `listen` address is bound once no session runs.

### Link

Each side writes one JSON object per line. The daemon's first message is always `pairing`, and the session applies it before it accepts a headset.

| From | `type` | Fields | Meaning |
|---|---|---|---|
| Daemon | `pairing` | `on` | Turn pairing on or off. Off turns away the requests without a code. |
| Daemon | `code` | `request`, `code` | The code the user typed for a request |
| Daemon | `reject` | `request` | Turn the request away |
| Session | `waiting` | | Listening, no headset streams |
| Session | `pairing-request` | `request`, `name`, `address` | A headset asked to pair. `request` numbers requests within the session. |
| Session | `pairing-result` | `request`, `outcome` | `outcome.result` is `paired`, `wrong-code`, `timed-out`, `disconnected` or `failed` with `outcome.detail` |
| Session | `streaming` | `headset` with `name`, `address`, `public_key` | A headset authenticated and the session streams to it |
| Session | `link-lost`, `link-up` | | The headset's link was lost or resumed |
| Session | `telemetry` | The fields of `kestrel_session_link::Telemetry` | The stream's statistics over the last second, sent about once a second while a headset streams or its link is lost |

The session writes with `MSG_NOSIGNAL`, because the C++ `main` of `kestrel-session` does not ignore SIGPIPE. If the daemon closes the link, the session turns pairing off and keeps streaming.

## Pairing

The transport runs pairing on the connection that then streams ([protocol.md](protocol.md) section 9), so the session process runs CPace and stores the headset's key. The daemon decides when pairing is on and which code is used:

1. A client calls `StartPairing(seconds)`. The daemon sends `pairing on` to a running session, and to each session it starts while the window is open.
2. A headset sends `PairStart`. The session reports a `pairing-request`, and the daemon gives it an id, adds it to `PairingRequests` and emits `PairingRequested`.
3. The client calls `EnterPairingCode(id, code)`. The daemon checks that the code is six digits and passes it to the session, which runs the rest of the exchange. The call returns once the headset's key is stored, or with the error that ended the run.
4. One headset pairing closes the window. So do `StopPairing`, the end of the requested time, and the client that opened the window leaving the bus, as `kestrel pair` does when it is stopped with Ctrl+C.

A request without a code is turned away after 2 minutes, when the headset stops waiting (`PairingFinished` with `timed-out`). A wrong code ends the request; the headset has to start pairing again for a new code. The code passes from the client to the daemon on the session bus and from the daemon to the session over the link, never on a command line.

## D-Bus API

Bus name `io.github.sunryze_git.KestrelVR`, object `/io/github/sunryze_git/KestrelVR`, interface `io.github.sunryze_git.KestrelVR.Server1`. The names follow the D-Bus convention for a project hosted at `github.com/sunryze-git`, with the hyphen replaced by an underscore. A change that breaks a client gets a new interface version.

### Methods

| Method | Arguments | Errors |
|---|---|---|
| `StartPairing` | `u seconds`, 1 to 3600 | `InvalidArgument` |
| `StopPairing` | | |
| `EnterPairingCode` | `t id`, `s code` | `InvalidCode`, `NoSuchRequest`, `WrongCode`, `TimedOut`, `Disconnected`, `PairingFailed` |
| `RejectPairingRequest` | `t id` | `NoSuchRequest` |
| `RevokeDevice` | `s public_key`, 64 hex digits | `InvalidArgument`, `NoSuchDevice`, `Failed` |
| `SetSetting` | `s key`, `s value` | `InvalidSetting`, `Failed` |
| `ResetSetting` | `s key` | `InvalidSetting`, `Failed` |
| `StopSession` | | |

`RevokeDevice` removes the headset from `headsets.json` and ends its session if it is the one streaming. `StartPairing` while the window is open restarts its time and makes the caller its owner. Every method returns once its change is made.

### Properties

All are read-only and announce changes with `PropertiesChanged`, except `Version`, which does not change.

| Property | Type | Value |
|---|---|---|
| `Version` | `s` | The daemon's version |
| `Address` | `s` | The address headsets connect to, such as `0.0.0.0:9770`; empty while the daemon cannot listen |
| `State` | `s` | `idle` (no session runs), `starting`, `waiting` (no headset streams yet), `streaming` or `link-lost` |
| `Headset` | `(sss)` | Name, address and public key of the headset the session streams to; all empty without one |
| `LastError` | `s` | Why the listener or the last session failed; empty if neither did, and cleared when a headset streams |
| `Pairing` | `b` | Whether pairing is on |
| `PairingRequests` | `a(tss)` | Id, device name and address of each request that waits for a code |
| `Devices` | `a(sss)` | Public key, device name and pairing time (RFC 3339, UTC) of each paired headset, read from `headsets.json` |
| `Settings` | `a{ss}` | Every setting and its current value |
| `Telemetry` | `a{sd}` | The stream's statistics over the last second ([Telemetry](#telemetry)); empty unless `State` is `streaming` or `link-lost` |

Device names are empty when the headset sent none.

### Telemetry

The session measures the stream as [session.md](session.md#telemetry) describes and sends the daemon a summary of each second. The daemon sets `Telemetry` to it, so the property changes about once a second while a headset streams, and `PropertiesChanged` carries the new value; a summary equal to the last one is not announced. A key is left out when the second had no sample for it, for example decode times before the headset's first feedback.

| Key | Value |
|---|---|
| `frame-rate` | Frames sent per second, per eye |
| `video-mbps` | Video sent for both eyes in Mbit/s, before headers and parity |
| `encoder-mbps` | Each eye's encoder bitrate in Mbit/s, averaged over the second's frames |
| `send-rate-mbps` | The send rate the congestion controller allows in Mbit/s, headers and parity included |
| `received-mbps` | The rate the headset received over the last 0.5 s in Mbit/s |
| `loss-percent` | Share of the session's datagrams lost over the last second |
| `parity` | Parity shards per data shard for a frame of the bitrate's size |
| `rate-decreases` | Times the congestion controller lowered the send rate since the headset connected |
| `recovery-requests` | Recovery requests from the headset since the session started streaming |
| `recovery-frames` | Frames sent that reference an older frame than the one before them, to recover from a loss, since the session started streaming |
| `keyframes` | Keyframes sent for both eyes since the session started streaming |
| `STAGE-p50-ms`, `STAGE-p99-ms` | Median and 99th percentile of a stage in milliseconds |

The stages are those of the session's log, with both eyes' encodes as one: `commit-to-encode`, `encode`, `gpu-encode`, `send`, `commit-to-sent`, `commit-to-received`, `decode`, `commit-to-decoded`, `commit-to-presented` and `audio`. Over one second at 90 Hz a stage has about 180 samples, so its p99 is close to the slowest frame. `kestrel_dbus::telemetry` has the key names.

### Signals

| Signal | Arguments |
|---|---|
| `PairingRequested` | `t id`, `s name`, `s address` |
| `PairingFinished` | `t id`, `s result`, `s message`; `result` is `paired`, `wrong-code`, `timed-out`, `disconnected`, `rejected`, `cancelled` (pairing turned off first) or `failed` |

### Errors

Error names are `io.github.sunryze_git.KestrelVR.Error.` followed by the names in the method table, and each message is a sentence for the user, such as `The code did not match. Start pairing again on the headset to get a new code.`

## Settings

The daemon keeps the settings that were set in `settings.json` in the key directory, and replaces the file on each change.

| Key | Default | Value |
|---|---|---|
| `listen` | `0.0.0.0:9770` | TCP address headsets connect to; UDP binds the same IP |
| `udp-port` | `0`, any free port | UDP port the session binds |
| `advertised-udp-port` | empty | UDP port named to headsets instead of the bound one, for port forwarding or relays; `0` clears it |
| `name` | the host name | Server name shown on the headset, 1 to 255 bytes |

## kestrel

| Command | Effect |
|---|---|
| `kestrel status [--json] [--watch]` | Session state, listening address, pairing with each waiting request, the number of paired headsets and, while a headset streams, its statistics. `--watch` prints it again on each change, about once a second while a headset streams; with `--json`, one object per line |
| `kestrel pair [--timeout SECONDS]` | Turns pairing on (5 minutes by default), prompts for the code of each request and exits once a headset has paired |
| `kestrel pair stop` | Turns pairing off and turns away the waiting requests |
| `kestrel pair reject ID` | Turns away a request, by the number `kestrel status` shows |
| `kestrel devices [--json]` | Lists paired headsets with their pairing time and key |
| `kestrel devices revoke DEVICE` | Unpairs a headset named by its name, its key or at least 8 leading digits of its key |
| `kestrel config get [KEY] [--json]` | Prints every setting, or one value |
| `kestrel config set KEY VALUE` | Changes a setting |
| `kestrel config reset KEY` | Returns a setting to its default |
| `kestrel disconnect` | Ends the session; a streaming headset disconnects |

The exit status is 0 on success, 1 when the command failed, 2 for a usage error and 3 when the session bus or `kestrel-server` cannot be reached. Errors go to standard error as `kestrel: ` and the daemon's message. A pairing session looks like this:

```
$ kestrel pair
Pairing is on for 5 minutes. On the headset, connect to this PC on port 9770 and choose to pair.
Pairing request from Steam Frame (10.26.0.80). Enter the code shown on the headset: 483 920
Paired with Steam Frame.
```

`kestrel pair` reads codes from standard input, so a script can pipe one in. A malformed code prompts again; a wrong code ends that request and waits for the next.

While a headset streams, `kestrel status` adds its statistics:

```
$ kestrel status
Session:   streaming to Steam Frame at 10.26.0.80:41000
Listening: 0.0.0.0:9770
Pairing:   off
Paired:    1 headset

Video:    90.0 fps per eye, 41.2 Mbit/s
Network:  43.0 Mbit/s received, 0.50% loss, parity 0.10, rate lowered once
Recovery: 3 requests, 1 recovery frame, 2 keyframes

Latency                p50 ms    p99 ms
encode                   1.60      3.10
commit to presented      9.55     14.00
```

## Tests

- `crates/kestrel-server/tests/dbus.rs` starts `kestrel-server` on a private bus from `dbus-daemon` (in the dev shell) and checks settings, devices, the pairing window, code checks, a session program that cannot start, and a second daemon.
- `crates/kestrel-cli/tests/end_to_end.rs` runs `kestrel-server`, `kestrel pair` and `kestrel-client --pair` as separate processes on loopback and a private bus, then lists, inspects and revokes the headset with `kestrel`. The daemon's session program is the test binary itself, which pairs and accepts the headset through `kestrel-session-link` and `kestrel-transport` but streams nothing, so the test needs no GPU. It needs the workspace's binaries built, as `cargo nextest run --workspace` does.
- `crates/kestrel-session-link` tests pairing through the link against a transport server and client.

## Not done

- Runtime switching: the active OpenXR runtime and `openvrpaths.vrpath` are not set on session start (architecture.md section 4).
- The PipeWire sink belongs to the session, not the daemon, so it goes away between sessions.
- mDNS, `kestrel doctor` and a D-Bus activation file.
- A session that started for a headset that did not pair keeps waiting for the next headset; the daemon does not stop idle sessions.
