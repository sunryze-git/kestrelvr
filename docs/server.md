# Server

`kestrel-server` is the long-lived daemon of [architecture.md](architecture.md) section 4. It listens for headsets, advertises itself over mDNS if the user turns that on, keeps `kestrel-session`, the OpenXR runtime, running for them, owns pairing, the list of paired headsets and the settings, tracks the session's state, starts VR apps, and makes KestrelVR the default OpenXR runtime when the user asks. All of it is on a D-Bus API on the session bus. The `kestrel` CLI and the dashboard ([dashboard.md](dashboard.md)) are clients of that API. The daemon holds no Vulkan device and links neither Monado nor an encoder.

| Crate | Job |
|---|---|
| `kestrel-server` | The daemon binary |
| `kestrel-cli` | The `kestrel` binary |
| `kestrel-dbus` | The API: bus names, the types of arguments and properties, error names, and `ServerProxy` for clients |
| `kestrel-session-link` | The private channel between the daemon and the session it starts |
| `kestrel-doctor` | The checks of `kestrel doctor` |
| `kestrel-runtime` | Finds the active OpenXR runtime as the loader does, and makes KestrelVR's the user's default |

## Running

Open **KestrelVR Dashboard** or run `kestrel start`. Both check for an owner on the session bus first. A native installation starts the systemd user unit when available. Without the unit, or in the [PC Flatpak](flatpak.md), the launcher runs the server next to its own executable. A masked or failed unit reports an error. Starting the server does not enable it at login.

During development, build the workspace and the session ([session.md](session.md#running)), then start the daemon in a terminal:

```sh
nix develop --command cargo build --workspace
nix develop --command cargo run -p kestrel-server -- --session build/session/kestrel-session
```

In a second terminal, `cargo run -p kestrel-cli -- status`, or `target/debug/kestrel status` after a build. To pair the desktop client, run `kestrel pair`, then `kestrel-client 127.0.0.1:9770 --pair --headless` in a third terminal and type its code at the `kestrel pair` prompt. Later runs of the client leave out `--pair`. The session is already running when the client connects, so an app can start first.

| Flag | Environment | Effect |
|---|---|---|
| `--session PATH` | `KESTREL_SESSION` | The session program. Default: `kestrel-session` next to `kestrel-server`, else `kestrel-session` on `PATH`. |
| `--mdns-port PORT` | `KESTREL_MDNS_PORT` | UDP port of the mDNS advertisement, 5353 by default. Tests use another port to stay off the network's mDNS. |
| `--runtime-manifest PATH` | `KESTREL_RUNTIME_MANIFEST` | KestrelVR's OpenXR runtime manifest, which `MakeDefaultRuntime` selects ([Runtime switching](#runtime-switching)) |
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

### NixOS

The flake's `nixosModules.default` installs the package and sets up the user unit:

```nix
{
  inputs.kestrelvr.url = "github:sunryze-git/kestrelvr";

  outputs = { nixpkgs, kestrelvr, ... }: {
    nixosConfigurations.pc = nixpkgs.lib.nixosSystem {
      modules = [
        kestrelvr.nixosModules.default
        {
          services.kestrelvr = {
            enable = true;
            openFirewall = true;
            defaultRuntime = true;
          };
        }
      ];
    };
  };
}
```

| Option under `services.kestrelvr` | Default | Effect |
|---|---|---|
| `enable` | `false` | Installs the package, links its `share/openxr` into the system profile and adds `kestrel-server.service` as a user unit |
| `package` | the flake's package | The package to install |
| `autoStart` | `true` | Starts the unit with each login, except for system users |
| `openFirewall` | `false` | Opens TCP for `settings.listen`, UDP `settings.udp-port`, and UDP 5353 for mDNS unless `settings.advertise` is `false` |
| `defaultRuntime` | `false` | Writes `/etc/xdg/openxr/1/active_runtime.json`. A user-level `active_runtime.json` still takes precedence ([Runtime switching](#runtime-switching)). |
| `steam.importOXRRuntimes` | `false` | Sets `PRESSURE_VESSEL_IMPORT_OPENXR_1_RUNTIMES=1` for the login session, like the WiVRn module's option of the same name |
| `settings` | `{ udp-port = 9771; }` | [Settings](#settings) applied with `kestrel config set` each time the unit starts. A setting left out or null keeps the value from `kestrel config` or the dashboard. Booleans become `on` and `off`. |

`settings.udp-port` is 9771 by default, since the server's own default of 0 picks a new port for each session, which a firewall cannot allow in. `openFirewall` fails the build when `udp-port` is 0 or null.

The unit sets `KESTREL_RUNTIME_MANIFEST` to `/run/current-system/sw/share/openxr/1/openxr_kestrel.json`. The link that `kestrel runtime make-default` creates points at that path, so it keeps working after the package is upgraded.

## Sessions

Once the daemon has bound the `listen` setting, it starts the session program, before any headset connects, with two descriptors and the settings in its environment:

| Descriptor or variable | Value |
|---|---|
| 3, named by `KESTREL_LISTEN_FD` | The listening TCP socket |
| 4, named by `KESTREL_LINK_FD` | One end of a Unix socket pair, the link |
| `KESTREL_NAME` | The `name` setting |
| `KESTREL_UDP_PORT` | The `udp-port` setting |
| `KESTREL_ADVERTISE_UDP_PORT` | The `advertised-udp-port` setting, unset if empty |
| `KESTREL_MICROPHONE` | The `microphone` setting, `on` or `off` |
| `KESTREL_VIEW_EYE` | The `view-eye` setting, `left` or `right` |
| `KESTREL_FINGER_TRACKING` | The `finger-tracking` setting, `on` or `off` |
| `KESTREL_BITRATE` | The `bitrate` setting, unset if `auto` |
| `KESTREL_FOVEATION` | The `foveation` setting |
| `KESTREL_TEN_BIT` | The `ten-bit` setting |
| `KESTREL_SLIMEVR` | Always `on` for older session binaries |

The session runs as [session.md](session.md) describes: apps can connect to it at once, and it accepts headsets on the listener with `Server::from_listener`, one after another, until the daemon stops it. When a headset disconnects, fails to pair, or its link stays lost for the 30 s grace period, the session waits for the next headset, and its apps keep running.

If the program cannot be started, the daemon sets `LastError` and tries again 5 s later, and meanwhile closes each connection that arrives, so the headset fails at once instead of timing out. If the session exits with a status other than 0 or a signal other than the daemon's SIGTERM, `LastError` names it. The daemon starts the session again when it exits, and waits 5 s first if it exited within 5 s of its start. Stopping the daemon sends the session SIGTERM, and SIGKILL 10 s later if it is still running.

`StopSession` and revoking the streaming headset end the headset's connection, through the link, and leave the session running. `microphone`, `view-eye`, `finger-tracking`, `bitrate`, `foveation` and `ten-bit` reach the running session over the link: the first three at once, the others from the next headset on. `listen`, `udp-port`, `advertised-udp-port` and `name` belong to the session's transport server, which it creates at start. For them the daemon starts the session again, binding a new `listen` address first, once the session reports no app and no headset. It does the same when the session reports that a headset's display differs from the one Monado's system was created for ([session.md](session.md#connections)). Until then the session keeps running with what it started with.

### Link

Each side writes one JSON object per line. The daemon's first message is always `pairing`, and the session applies it before it accepts a headset.

| From | `type` | Fields | Meaning |
|---|---|---|---|
| Daemon | `pairing` | `on` | Turn pairing on or off. Off turns away the requests without a code. |
| Daemon | `code` | `request`, `code` | The code the user typed for a request |
| Daemon | `reject` | `request` | Turn the request away |
| Daemon | `microphone` | `on` | Turn the headset's microphone on or off in the running session |
| Daemon | `view-eye` | `eye` (`left` or `right`) | Show that eye in the VR View from the next frame on |
| Daemon | `finger-tracking` | `on` | Give apps the hand joints the headset sends with its controllers, or stop |
| Daemon | `stream` | `bitrate_mbps` (`null` for `auto`), `foveation`, `ten_bit` | The `bitrate`, `foveation` and `ten-bit` settings for the next headset |
| Daemon | `disconnect` | | End the streaming headset's connection |
| Daemon | `app-list` | `apps`, each with `id`, `name`, `steam` and `starting`; `error` | The apps the headset can start and why the last start failed ([Apps](#apps)). Sent when the session starts and whenever one of them changes |
| Session | `pairing` | `on` | Pairing is on or off as the daemon's last `pairing` message said. `StartPairing` waits up to 2 s for it, so a headset that connects at once finds pairing on. |
| Session | `waiting` | | Listening, no headset streams. Sent at start and after each headset's connection ends. |
| Session | `apps` | `count` | The number of OpenXR apps connected to Monado, sent when it changes |
| Session | `start-app` | `id` | The headset asked to start an app of the last `app-list` |
| Session | `display-changed` | | The streaming headset's display differs from the one Monado's system was created for |
| Session | `pairing-request` | `request`, `name`, `address` | A headset asked to pair. `request` numbers requests within the session. |
| Session | `pairing-result` | `request`, `outcome` | How a request ended, except for one the daemon rejected. `outcome.result` is `paired`, `wrong-code`, `timed-out`, `disconnected` or `failed` with `outcome.detail` |
| Session | `streaming` | `headset` with `name`, `address`, `public_key` | A headset authenticated and the session streams to it |
| Session | `link-lost`, `link-up` | | The headset's link was lost or resumed |
| Session | `telemetry` | The fields of `kestrel_session_link::Telemetry` | The stream's statistics over the last second, sent about once a second while a headset streams or its link is lost |
| Session | `settings` | The fields of `kestrel_session_link::StreamSettings` | The settings the stream runs with, sent when a headset starts streaming, after each change the headset asks for, and when the headset's display rate changes |
| Session | `slimevr` | `state`, `trackers` | The SlimeVR client's state, `off`, `no-server`, `unsupported-server`, `driver-off`, `driver-taken` or `connected`, and the number of trackers apps get a pose for ([slimevr.md](slimevr.md#status)). Sent at start and on each change. |

The session writes with `MSG_NOSIGNAL`, because the C++ `main` of `kestrel-session` does not ignore SIGPIPE. If the daemon closes the link, the session turns pairing off and keeps running.

## Discovery

While the daemon listens and the `advertise` setting is `on`, it advertises the PC as `_kestrelvr._udp` with the record of [protocol.md](protocol.md) section 10: the `name` setting, the protocol version, the fingerprint of `server.key` and the UDP port when `udp-port` or `advertised-udp-port` fixes one. A change to the listener or to one of those settings replaces the advertisement, and stopping the daemon withdraws it with goodbye packets.

The responder is the `mdns-sd` crate (0.22, MIT OR Apache-2.0), in the daemon's process, so the daemon does not need Avahi. It binds UDP port 5353 with `SO_REUSEPORT` and runs next to Avahi; the record's own host name, `kestrelvr-` and 8 hex digits of the fingerprint, keeps it from contesting the host name Avahi publishes. With `listen` on `0.0.0.0`, each IPv4 interface answers with its own address; with one address, only that address is advertised, on its interface. A headset finds the PC only if the PC's firewall lets in UDP port 5353 from the headset's network. If the advertisement cannot start, the daemon logs it and keeps listening; headsets can still connect by address.

## Runtime switching

OpenXR apps started without `XR_RUNTIME_JSON` load the runtime that `active_runtime.json` selects. The `OpenXRRuntime` property shows whether that is KestrelVR's, and `MakeDefaultRuntime` makes it so when the user asks, from the dashboard's banner or with `kestrel runtime make-default`. Starting or ending a session leaves the runtime alone.

The daemon finds the manifest as the OpenXR loader does: `openxr/1/active_runtime.x86_64.json`, then `openxr/1/active_runtime.json`, in `$XDG_CONFIG_HOME` (or `~/.config`), in each entry of `XDG_CONFIG_DIRS` (or `/etc/xdg`), then in `/etc`. The architecture in the first name is the daemon's own. The runtime is KestrelVR's when its library is `libopenxr_kestrel.so`. The daemon's own `XR_RUNTIME_JSON` does not count, since apps started elsewhere do not see it. It reads the files every 2 s and after each of its own changes, so `OpenXRRuntime` follows changes by other programs within 2 s. WiVRn's server, for example, points the same file at WiVRn while a headset is connected to it and puts the old file back afterwards.

`MakeDefaultRuntime` replaces the user-level file the loader reads first, `active_runtime.x86_64.json` if it exists and `active_runtime.json` otherwise, with a symbolic link to KestrelVR's manifest. The link is created under a temporary name and renamed over the old file. Unless the old file already selects KestrelVR, the daemon first records it in `previous-openxr-runtime.json` in the key directory: the target of a symbolic link, the content of a file, or that there was none. A link stays a link, because the loader resolves a relative `library_path` from the link's target. `RestorePreviousRuntime` writes the recorded link or file back the same way, or removes KestrelVR's link if there was no file, then deletes the record. It fails with `NothingToRestore` when there is no record, and when the user-level file no longer selects KestrelVR because another runtime was chosen after `MakeDefaultRuntime`. Files in `XDG_CONFIG_DIRS` and `/etc` are only read.

KestrelVR's manifest is the first of these that exists:

1. `--runtime-manifest` or `KESTREL_RUNTIME_MANIFEST`.
2. `openxr_kestrel-dev.json` in the directory of the session program. The session build writes it to `build/session/` with the library's absolute path in the build tree, so a daemon started with `--session build/session/kestrel-session` selects the dev build.
3. `openxr/1/openxr_kestrel.json` in `$XDG_DATA_HOME` (or `~/.local/share`) and `XDG_DATA_DIRS` (or `/usr/local/share:/usr/share`), where Monado's install rules put the manifest of an installed build.

## Apps

The daemon finds the VR apps on the PC and starts them for the headset, the dashboard and the CLI. It looks for apps when it starts, every 10 s, and after `AddApp` and `RemoveApp`. `AppList` has them in this order, each source sorted by name:

| Source | Id | Found in | Started with |
|---|---|---|---|
| `steam` | `steam:` and the Steam app id | Installed apps, from the `apps` blocks of `steamapps/libraryfolders.vdf`, that `config/steamapps.vrmanifest` lists or whose `openvrsupport` or `openxrsupport` is set in Steam's app cache | `steam` and the manifest's `steam://` address, or `steam://launch/ID/VR` |
| `installed` | `desktop:` and the desktop file id | Desktop entries with the category `X-WiVRn-VR`, such as WayVR's, in `applications` of `$XDG_DATA_HOME` and `XDG_DATA_DIRS`. Entries with `Hidden` or `NoDisplay` are left out | `X-XR-Plugin-Exec`, or `Exec` without it, in the folder `Path` names |
| `added` | `added:` and the name in lowercase, with hyphens for other characters than letters and digits | `apps.json` in the key directory | `/bin/sh -c` and the command |

The Steam installations are `~/.local/share/Steam`, `~/.steam/steam` and the Steam Flatpak's, whose games start with `flatpak run com.valvesoftware.Steam`. Steam writes `steamapps.vrmanifest` for SteamVR. The app cache also marks games installed since. It is `appcache/appinfo.vdf` in versions 40 and 41, and a folder of shards, `appcache/appinfo/`, in version 42. The daemon reads it again only when it or the set of installed apps has changed. WiVRn finds apps in the same places.

An app can start whenever a session runs, with or without a headset. It runs in its own process group with its output discarded, and `XR_RUNTIME_JSON` names KestrelVR's manifest ([Runtime switching](#runtime-switching)), so it finds the session also while another runtime is the default. Steam starts its games in its own environment, so they find KestrelVR only as the default runtime. In the [PC Flatpak](flatpak.md) the daemon starts apps on the host with `flatpak-spawn --host`.

An app's `starting` flag is set until the session reports one more connected app. With several starting, the one started first counts as connected, since the session does not tell which app it was. If its process then fails while no app has disconnected, the next one counts as connected instead. A start fails when the process exits with a status other than 0 before that, or when no app connects within 2 minutes. `LastError` then says why, and so does the headset's list. After an ambiguous connection, the message for a start that ran out of time names each app it may be.

`SetAutostart` chooses apps that start by themselves. All of them start when a headset connects, unless an app is connected or starting. A link that resumes starts nothing. An autostart app that is not installed is skipped and keeps its place in `apps.json`.

The headset can name only the id of a listed app. It cannot add apps or send a command. Its list holds the first 200 apps and leaves out those with an id over 120 bytes. Names and errors are cut to 120 bytes.

## Pairing

The transport runs pairing on the connection that then streams ([protocol.md](protocol.md) section 9), so the session process runs CPace and stores the headset's key. The daemon decides when pairing is on and which code is used:

1. A client calls `StartPairing(seconds)`. The daemon sends `pairing on` to a running session, and to each session it starts while the window is open.
2. A headset sends `PairStart`. The session reports a `pairing-request`, and the daemon gives it an id, adds it to `PairingRequests` and emits `PairingRequested`.
3. The client calls `EnterPairingCode(id, code)`. The daemon checks that the code is six digits and passes it to the session, which runs the rest of the exchange. The call returns once the headset's key is stored, or with the error that ended the run.
4. One headset pairing closes the window. So do `StopPairing`, the end of the requested time, and the client that opened the window leaving the bus, as `kestrel pair` does when it is stopped with Ctrl+C.

A client that calls `AcceptPairingRequests`, as the dashboard does, gets requests without a window until it leaves the bus. `Pairing` stays false. While such a client is on the bus, a window that closes turns no request away.

A request without a code is turned away after 2 minutes, when the headset stops waiting (`PairingFinished` with `timed-out`). The request also ends when the headset gives up or leaves (`disconnected`). A wrong code ends the request; the headset has to start pairing again for a new code. The code passes from the client to the daemon on the session bus and from the daemon to the session over the link, never on a command line.

## D-Bus API

Bus name `io.github.sunryze_git.KestrelVR`, object `/io/github/sunryze_git/KestrelVR`, interface `io.github.sunryze_git.KestrelVR.Server1`. The names follow the D-Bus convention for a project hosted at `github.com/sunryze-git`, with the hyphen replaced by an underscore. A change that breaks a client gets a new interface version.

### Methods

| Method | Arguments | Errors |
|---|---|---|
| `StartPairing` | `u seconds`, 1 to 3600 | `InvalidArgument` |
| `StopPairing` | | |
| `AcceptPairingRequests` | | |
| `EnterPairingCode` | `t id`, `s code` | `InvalidCode`, `NoSuchRequest`, `WrongCode`, `TimedOut`, `Disconnected`, `PairingFailed` |
| `RejectPairingRequest` | `t id` | `NoSuchRequest` |
| `RevokeDevice` | `s public_key`, 64 hex digits | `InvalidArgument`, `NoSuchDevice`, `Failed` |
| `SetSetting` | `s key`, `s value` | `InvalidSetting`, `Failed` |
| `ResetSetting` | `s key` | `InvalidSetting`, `Failed` |
| `StopSession` | | |
| `StartApp` | `s id` | `NoSuchApp`, `Failed` |
| `AddApp` | `s name`, one line of 1 to 100 bytes, `s command`; returns `s id` | `InvalidArgument`, `Failed` |
| `RemoveApp` | `s id` of an added app | `NoSuchApp`, `Failed` |
| `SetAutostart` | `s id`, `b on` | `NoSuchApp`, `Failed` |
| `MakeDefaultRuntime` | | `Failed` |
| `RestorePreviousRuntime` | | `NothingToRestore`, `Failed` |

`RevokeDevice` removes the headset from `headsets.json` and disconnects it if it is the one streaming. `StopSession` disconnects the streaming headset; the session and its apps keep running. `StartPairing` while the window is open restarts its time and makes the caller its owner. Every method returns once its change is made.

### Properties

All are read-only and announce changes with `PropertiesChanged`, except `Version` and `Fingerprint`, which do not change.

| Property | Type | Value |
|---|---|---|
| `Version` | `s` | The daemon's version |
| `Fingerprint` | `s` | The fingerprint of the PC's key that the mDNS advertisement carries, 32 hex digits; does not change |
| `Address` | `s` | The address headsets connect to, such as `0.0.0.0:9770`; empty while the daemon cannot listen |
| `State` | `s` | `idle` (no session runs: it cannot start, or the daemon starts it again), `starting`, `waiting` (the session runs and no headset streams), `streaming` or `link-lost` |
| `Apps` | `u` | The number of OpenXR apps connected to the session |
| `AppList` | `a(sssbb)` | Id, name, source (`steam`, `installed` or `added`), whether it starts by itself, and whether it is starting, of each app the headset can start ([Apps](#apps)) |
| `Headset` | `(sss)` | Name, address and public key of the headset the session streams to; all empty without one |
| `LastError` | `s` | Why the listener, the last session or the last start of an app failed; empty if none did, and cleared when a headset streams |
| `Pairing` | `b` | Whether a pairing window is open |
| `PairingRequests` | `a(tss)` | Id, device name and address of each request that waits for a code |
| `Devices` | `a(sss)` | Public key, device name and pairing time (RFC 3339, UTC) of each paired headset, read from `headsets.json` |
| `Settings` | `a{ss}` | Every setting and its current value |
| `Telemetry` | `a{sd}` | The stream's statistics over the last second ([Telemetry](#telemetry)); empty unless `State` is `streaming` or `link-lost` |
| `StreamSettings` | `a{ss}` | The settings the stream runs with ([Stream settings](#stream-settings)); empty unless `State` is `streaming` or `link-lost` |
| `OpenXRRuntime` | `(bsssb)` | Whether the active OpenXR runtime is KestrelVR's, its name from its manifest, the path of that manifest, the path of KestrelVR's manifest, and whether `RestorePreviousRuntime` has a runtime to return to ([Runtime switching](#runtime-switching)). A path is empty when there is no such file. |
| `SlimeVR` | `(su)` | The session's SlimeVR client: `off` (no client is running), `no-server`, `unsupported-server` (a server the client cannot read), `driver-off` (the rewrite with its driver setting off), `driver-taken` (another driver named `KestrelVR` is connected to the rewrite) or `connected`, and the number of trackers apps get a pose for ([slimevr.md](slimevr.md#status)) |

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

The stages are those of the session's log, with both eyes' encodes as one: `commit-to-encode`, `encode`, `gpu-encode`, `send`, `commit-to-sent`, `commit-to-received`, `decode`, `commit-to-decoded`, `commit-to-presented`, `audio` and `microphone`. Over one second at 90 Hz a stage has about 180 samples, so its p99 is close to the slowest frame. `kestrel_dbus::telemetry` has the key names.

### Stream settings

The session starts each stream with its own settings ([session.md](session.md#running)), a headset can change some of them during the stream ([session.md](session.md#settings-from-the-headset)), and the refresh rate follows the headset's display ([session.md](session.md#display-rate)). The session sends the daemon the settings in effect at the start and after each change, and the daemon sets `StreamSettings` to them. The daemon's own settings do not change.

| Key | Value |
|---|---|
| `codec` | `h264`, `h265`, `h265-10bit`, `av1` or `av1-10bit` |
| `eye-size` | Each eye's size in pixels, such as `2160x2160` |
| `refresh-rate` | Display refresh rate in Hz |
| `bitrate` | Each eye's bitrate in Mbit/s: fixed, or the most in adaptive mode |
| `bitrate-mode` | `adaptive` or `fixed` |
| `min-bitrate` | Each eye's least bitrate in Mbit/s in adaptive mode |
| `pacing` | Share of the frame interval, 0 to 1, over which a frame of the bitrate's per-frame size is sent |
| `min-parity`, `max-parity` | Least and most parity shards per data shard, 0 to 1 |
| `foveation` | Share of each eye's width and height encoded through the foveation warp, 0 to 1; 1 is off |
| `fovea` | How far the warp's full-resolution band reaches to each side of its center, as a share of the eye's width and height |
| `foveation-center` | `eye-tracked` while the band follows the headset's gaze, else `fixed`, where it holds the fixed gaze the headset chose |

Numbers have at most three decimals. `kestrel_dbus::stream_settings` has the key names.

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
| `listen` | `0.0.0.0:9770` | TCP address headsets connect to; UDP binds the same IP. Applies when the session starts again ([Sessions](#sessions)). |
| `udp-port` | `0`, any free port | UDP port the session binds. Applies when the session starts again ([Sessions](#sessions)). |
| `advertised-udp-port` | empty | UDP port named to headsets instead of the bound one, for port forwarding or relays; `0` clears it. Applies when the session starts again ([Sessions](#sessions)). |
| `name` | the host name | Server name shown on the headset, 1 to 255 bytes. Applies when the session starts again ([Sessions](#sessions)). |
| `advertise` | `off` | `on` advertises the PC over mDNS on every network it listens on, so headsets can find it by name ([Discovery](#discovery)); without it they connect by address |
| `microphone` | `off` | `on` streams the headset's microphone to the "KestrelVR headset microphone" source while a headset that offers it streams ([audio.md](audio.md#microphone)). Off by default, since it records the room around the headset. Takes effect at once, also in a running session. |
| `bitrate` | `auto` | Each eye's bitrate in Mbit/s, 10 to 200: fixed, or the most in adaptive mode. `auto` leaves the session's default of two thirds of a megabit per frame at the display rate the stream starts at, 60 Mbit/s at 90 Hz and 80 at 120 Hz, which holds when the display rate changes during the stream ([session.md](session.md#running)). A headset can ask for another bitrate during the stream. The session holds what it asks for to at most this one, or with `auto` to 200 Mbit/s ([session.md](session.md#settings-from-the-headset)). |
| `foveation` | `medium` | `light`, `medium` or `strong` encodes each eye at 0.8, 0.75 or 0.7 of its width and height, and `off` encodes the whole eye, with the edges at lower resolution and the center at full resolution ([session.md](session.md#foveation)). A headset of protocol 1.6 or later can choose its own, and from 1.7 also the band's size and the fixed center it uses without eye tracking, which have no daemon setting. Medium by default, between the 0.8 a wearer did not notice ([results/frame-worn.md](results/frame-worn.md)) and the 0.7 that blurred the edges more than it sharpened the center at 60 Mbit/s ([results/foveation.md](results/foveation.md)). Applies from the next headset on. |
| `ten-bit` | `on` | `on` streams H.265 10-bit to a headset that leaves the bit depth to the PC, where the GPU encodes Main 10 and the headset decodes and shows it ([session.md](session.md#bit-depth)). A headset can ask for 8-bit or 10-bit itself, and the headset lobby always does. On by default, since 10-bit cost no encode time and cut banding in gradients ([results/ten-bit.md](results/ten-bit.md)). Applies from the next headset on. |
| `view-eye` | `left` | `right` shows the headset's right eye in the VR View ([view.md](view.md)). Takes effect at once, also in a running session. |
| `finger-tracking` | `off` | `on` gives apps hand tracking through `XR_EXT_hand_tracking` from the hand joints a headset sends with its controllers. The Steam Frame client sends them ([session.md](session.md#hands)). Takes effect at once, also in a running session. OpenVR apps through stock xrizer, such as VRChat, then ignore controller gestures ([session.md](session.md#hands)). |

## kestrel

| Command | Effect |
|---|---|
| `kestrel status [--json] [--watch]` | Session state, the number of apps connected to it, listening address, key fingerprint, pairing with each waiting request, the number of paired headsets, whether the `microphone` setting is on, SlimeVR's state, the last error if there is one and, while a headset streams, the stream's settings and statistics. `--watch` prints it again on each change, about once a second while a headset streams; with `--json`, one object per line |
| `kestrel pair [--timeout SECONDS]` | Turns pairing on (5 minutes by default), prompts for the code of each request and exits once a headset has paired |
| `kestrel pair stop` | Turns pairing off and turns away the waiting requests |
| `kestrel pair reject ID` | Turns away a request, by the number `kestrel status` shows |
| `kestrel devices [--json]` | Lists paired headsets with their pairing time and key |
| `kestrel devices revoke DEVICE` | Unpairs a headset named by its name, its key or at least 8 leading digits of its key |
| `kestrel apps [--json]` | Lists the VR apps the headset can start, with their source, autostart and id |
| `kestrel apps start ID` | Starts an app |
| `kestrel apps add NAME COMMAND` | Adds an app that runs `COMMAND` with `/bin/sh -c` |
| `kestrel apps remove ID` | Removes an app that `kestrel apps add` added |
| `kestrel apps autostart ID on\|off` | Chooses whether an app starts when a headset connects and no app runs |
| `kestrel config get [KEY] [--json]` | Prints every setting, or one value |
| `kestrel config set KEY VALUE` | Changes a setting |
| `kestrel config reset KEY` | Returns a setting to its default |
| `kestrel disconnect` | Disconnects the streaming headset. The session and its apps keep running. |
| `kestrel runtime [--json]` | The default OpenXR runtime and its manifest, KestrelVR's manifest, and whether an earlier runtime is saved |
| `kestrel runtime make-default` | Makes KestrelVR the default OpenXR runtime |
| `kestrel runtime restore` | Returns to the runtime that `make-default` replaced |
| `kestrel doctor [--json]` | Checks that this PC can stream ([below](#kestrel-doctor)) |
| `kestrel view snapshot PATH` | Saves the next frame of the VR View as an 8-bit RGB PNG and prints its size ([view.md](view.md#cli)). It reads the PipeWire node, not the daemon, and fails if no frame comes within 5 seconds |

The exit status is 0 on success, 1 when the command or a doctor check failed, 2 for a usage error and 3 when the session bus or `kestrel-server` cannot be reached. Errors go to standard error as `kestrel: ` and the daemon's message. A pairing session looks like this:

```
$ kestrel pair
Pairing is on for 5 minutes. On the headset, connect to this PC on port 9770 and choose to pair.
Pairing request from Steam Frame (10.26.0.80). Enter the code shown on the headset: 483 920
Paired with Steam Frame.
```

`kestrel pair` reads codes from standard input, so a script can pipe one in. A malformed code prompts again; a wrong code ends that request and waits for the next.

While a headset streams, `kestrel status` adds the stream's settings and statistics, with the codec's bit depth on the Stream line:

```
$ kestrel status
Session:     streaming to Steam Frame at 10.26.0.80:41000
Apps:        1
Listening:   0.0.0.0:9770
Fingerprint: c6380a4426eaac917ecd5106ff622781
Pairing:     off
Paired:      1 headset
Microphone:  off
SlimeVR:     connected, 6 trackers

Stream:    H.265 10-bit, 2160x2160 per eye at 90 Hz
Bitrate:   adaptive, 10 to 60 Mbit/s per eye
Pacing:    0.25 of the frame interval
Parity:    0.1 per data shard
Foveation: eye-tracked, 0.75 of each eye, full detail over 0.3 of its width and height
Video:     90.0 fps per eye, 41.2 Mbit/s
Network:   43.0 Mbit/s received, 0.50% loss, parity 0.10, rate lowered once
Recovery:  3 requests, 1 recovery frame, 2 keyframes

Latency                p50 ms    p99 ms
encode                   1.60      3.10
commit to presented      9.55     14.00
```

## kestrel doctor

`kestrel doctor` runs each check below and prints `pass`, `warn` or `fail` with a one-line reason, and under each check that did not pass, a one-line fix. `--json` prints an array of objects with `id`, `title`, `status`, `reason` and `fix`. It changes nothing on the system.

| Id | Checks |
|---|---|
| `vulkan` | ICD manifests where the Vulkan loader looks for them (or `VK_DRIVER_FILES`), and the GPUs the loader finds; CPU renderers are left out |
| `h265-encode` | Per GPU: `VK_KHR_video_queue`, `VK_KHR_video_encode_queue` and `VK_KHR_video_encode_h265`, a queue family that encodes H.265, and `vkGetPhysicalDeviceVideoCapabilitiesKHR` for the H.265 Main 8-bit 4:2:0 profile `kestrel-encode` uses. A GPU that cannot encode fails only if no GPU can. The GPU marked as used is the one `kestrel-session` would pick among those that encode, a discrete one first. |
| `firewall` | With firewalld running, `firewall-cmd --query-port` for the TCP port of `listen`, the `udp-port` and UDP 5353. ufw and other firewalls need root to read, so they get a warning that names the ports to open. With `udp-port` at 0 the fix asks for a fixed port. |
| `mdns` | That `kestrel-server` runs, listens and has `advertise` on, then browses for 3 s for an advertisement with the daemon's `Fingerprint`. Seen from the PC itself, this does not show that the headset's network gets it. |
| `pipewire` | A connection to PipeWire's socket, `PIPEWIRE_REMOTE` (default `pipewire-0`) in `PIPEWIRE_RUNTIME_DIR` or `XDG_RUNTIME_DIR` |
| `openxr-runtime` | The manifest the OpenXR loader would use (`XR_RUNTIME_JSON`, else `openxr/1/active_runtime.x86_64.json` or `openxr/1/active_runtime.json` in `XDG_CONFIG_HOME`, `XDG_CONFIG_DIRS` and `/etc`, as [Runtime switching](#runtime-switching) describes), that its library exists, and whether it is `libopenxr_kestrel.so` |
| `openvr-runtime` | The first `runtime` in `~/.config/openvr/openvrpaths.vrpath`: that it has `bin/linux64/vrclient.so`, and whether its path names xrizer or OpenComposite |
| `slimevr` | A `SlimeVRRpc` socket that accepts a connection, in the directories the session searches ([slimevr.md](slimevr.md#sockets)), and whether the `SlimeVRInput` socket next to it accepts one, which means server 21. Otherwise it asks the rewrite for its driver setting, without shaking hands ([slimevr.md](slimevr.md#status)). It warns when the server says nothing it can read. It warns when the rewrite's driver setting is off. SlimeVR is optional. |

The checks run in the `kestrel` process, in the `kestrel-doctor` crate, so they work while the daemon is down; only the mDNS, firewall and SlimeVR checks read the daemon's settings, and without the daemon the firewall check uses the defaults. They are not on the D-Bus API: the daemon keeps Vulkan out of its process (architecture.md section 4), and the Vulkan checks load it; the dashboard can link `kestrel-doctor` the same way. `KESTREL_MDNS_PORT` changes the port the mDNS check browses on, as it does for the daemon.

## Tests

- `crates/kestrel-server/tests/dbus.rs` starts `kestrel-server` on a private bus from `dbus-daemon` (in the dev shell), with its home and XDG directories in a temporary directory, and checks settings, devices, the pairing window, code checks, a session program that cannot start, that the session starts with the daemon and gets the stream settings and `disconnect` over the link, that it starts again for a `name` or `udp-port` change only once no app is connected, the `SlimeVR` property a session reports, a second daemon, the mDNS advertisement, browsed on a port of its own, and making KestrelVR the default OpenXR runtime and restoring the earlier one.
- Two more tests in `dbus.rs` have a scripted session. In one the headset starts an added app, names an app that is not listed, and hears why another failed. In the other two autostart apps start for a new headset, and not after a resumed link or while an app runs. `crates/kestrel-server/src/apps` tests the Steam files, desktop entries and commands against generated files in temporary directories, including damaged app caches.
- `crates/kestrel-cli/tests/end_to_end.rs` runs `kestrel-server`, `kestrel pair` and `kestrel-client --pair` as separate processes on loopback and a private bus, then lists, inspects and revokes the headset with `kestrel`, which disconnects it while the session keeps running. The daemon's session program is the test binary itself, which pairs and accepts headsets one after another through `kestrel-session-link` and `kestrel-transport`, answers its settings requests and reports the stream's settings, but streams nothing, so the test needs no GPU. It needs the workspace's binaries built, as `cargo nextest run --workspace` does.
- `crates/kestrel-cli/tests/end_to_end.rs` also runs `kestrel doctor --json` without and with a daemon on a private bus and mDNS port, and checks the `mdns` check. `crates/kestrel-doctor` tests the other checks against files in temporary directories.
- `crates/kestrel-cli/tests/end_to_end.rs` runs `kestrel runtime`, `make-default` and `restore` against a daemon with temporary XDG directories, and checks that `kestrel doctor` then passes `openxr-runtime`. `crates/kestrel-runtime` tests the loader's search order, relative library paths, and replacing and restoring a file, a symbolic link and a missing file.
- `crates/kestrel-session-link` tests pairing through the link against a transport server and client, and the `stream` and `disconnect` messages.

## Not done

- The OpenVR runtime. WiVRn (`server/active_runtime.cpp`) rewrites `~/.config/openvr/openvrpaths.vrpath` while a headset is connected, with `runtime` set to an xrizer or OpenComposite directory from its settings or a build-time search path, and puts the old file back on disconnect. KestrelVR has no setting for where xrizer is installed yet, and a lasting switch like `MakeDefaultRuntime` would send OpenVR games to xrizer also when the user plays through SteamVR. The plan is an `xrizer` setting and the same record and restore as for OpenXR.
- A D-Bus activation file.
- Stopping an app from the headset or the dashboard. An app the daemon started keeps running when the headset disconnects.
- Games added to Steam by hand, and desktop entries that only the host's system Flatpaks export when KestrelVR runs as a Flatpak, are not found. Add them with `kestrel apps add`.
- A choice of interfaces for the mDNS advertisement. With `listen` on `0.0.0.0` it goes out on every IPv4 interface; `listen` on one address limits it to that interface.
- `kestrel doctor` checks no encode profile apart from H.265 Main 8-bit, so AV1 and H.265 Main 10 go unchecked. It does not check the NVIDIA driver version and power profile or the pressure-vessel variables of architecture.md section 13, and cannot read nftables, iptables or ufw rules without root.
- A restart for a setting or a new display waits for every app to quit. Nothing tells the user that one is pending.
