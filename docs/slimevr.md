# SlimeVR trackers

SlimeVR full-body trackers reach apps through the SlimeVR server on the PC. The server fuses the trackers' IMU data into a skeleton and serves it over SolarXR, a FlatBuffers protocol ([SlimeVR/SolarXR-Protocol](https://github.com/SlimeVR/SolarXR-Protocol)), on a WebSocket at port 21110 and, on Linux, on a Unix socket. KestrelVR's session connects to the Unix socket and gives apps the trackers as Monado devices next to the headset. It also sends the headset and controller poses back, which SlimeVR needs to place the skeleton.

The session runs the `kestrel-solarxr` client while the `slimevr` setting is on. It speaks to server 21 and to the rewrite ([Telling them apart](#telling-them-apart)).

Versions referred to below:

| Name | Version |
|---|---|
| Monado | `8b259763`, the commit `server/monado/monado-rev` pins |
| WiVRn | v26.9 (`2529e0bf`), built with `WIVRN_FEATURE_SOLARXR` |
| SlimeVR Server 21 | v21.1.0, the Kotlin server in nixpkgs |
| Rewrite | SlimeVR-Server branch `server-rewrite` at `06a54e1` (2026-11-27) |
| Schema 21 | SolarXR-Protocol `00c38a6`, the `solarxr-protocol` submodule commit at SlimeVR-Server tag v21.1.0 |
| Schema rewrite | SolarXR-Protocol `77cabf5`, the rewrite's submodule |

## Sockets

Both servers listen on a socket named `SlimeVRRpc` for SolarXR. Each frame is a little-endian u32 length, which counts its own 4 bytes, followed by one `MessageBundle`.

The servers choose the socket's directory in this order:

1. `$SLIMEVR_SOCKET_DIR`
2. Inside pressure-vessel only, when `PRESSURE_VESSEL_RUNTIME` is set: `$XDG_DATA_HOME/dev.slimevr.SlimeVR`, or `~/.local/share/dev.slimevr.SlimeVR`
3. `$XDG_RUNTIME_DIR`
4. `java.io.tmpdir`

For the rewrite this is `getSocketDirectory` in `server/desktop/src/main/java/dev/slimevr/platform.kt`. For server 21 it comes from disassembling `io.eiren.util.OperatingSystem` in the v21.1.0 jar.

Monado's driver tries `<runtime>/SlimeVRRpc`, where `<runtime>` is `$XDG_RUNTIME_DIR`, else `$XDG_CACHE_HOME`, else the literal `~/.cache` (`u_file_get_runtime_dir`). It then tries `<runtime>/.flatpak/dev.slimevr.SlimeVR/xdg-run/SlimeVRRpc` for the Flatpak, and then the data directory, also outside pressure-vessel (`solarxr_ipc_socket_find` in `drivers/solarxr/solarxr_ipc_socket.c`). It does not read `SLIMEVR_SOCKET_DIR` and never tries `java.io.tmpdir`. KestrelVR's client tries `$SLIMEVR_SOCKET_DIR`, `$XDG_RUNTIME_DIR`, the Flatpak directory and the data directory, in that order.

## The two servers

### Server 21

Server 21 serves three sockets: `SlimeVRDriver` for its SteamVR driver, `SlimeVRInput` and `SlimeVRRpc`. Its log names all three at startup. It resets a connection that sends a frame longer than 1024 bytes.

A client asks for a data feed with `StartDataFeed`, and gets `DataFeedUpdate` messages with the skeleton's bones, each device's trackers, and `synthetic_trackers`, the computed trackers SlimeVR derives from the skeleton: head, chest, waist, knees, feet, elbows and hands. `SettingsRequest` returns `SettingsResponse`, whose `steam_vr_trackers` holds the user's toggles for which SteamVR trackers to show. Poses go back to SlimeVR as protobuf on `SlimeVRInput`, the format the SteamVR driver uses. `SlimeVRInput` accepts one client at a time. The pose feed leaves out each tracker's name and body part unless the feed asks for them, so a client asks once in a while with `PollDataFeed`. Server 21 builds a broken bundle for a connection with more than one data feed (`DataFeedHandler.sendDataFeedUpdate`), so a client starts one.

`kestrel-solarxr` ran against server 21.1.0 with real trackers on 2026-11-28, with no VR session running. It showed:

- `synthetic_trackers` also holds the trackers fed on `SlimeVRInput`, each with a `device_id`. They were WiVRn's `Meta Quest 3` and the spike's two controllers, with the last poses fed. The client skips trackers with a `device_id`, as Monado's driver does.
- `Computed left knee` has body part `LEFT_UPPER_LEG`, `Computed chest` has `UPPER_CHEST`, and the elbows have `LEFT_UPPER_ARM` and `RIGHT_UPPER_ARM`.
- No synthetic tracker carried `raw_angular_velocity`.
- The input bridge keeps its trackers across connections by tracker id, and ignores a `TrackerAdded` for an id it already has (`ProtobufBridge.trackerAddedReceived`). A head pose fed for id 0 moved WiVRn's `Meta Quest 3` tracker, and the computed head followed it. After status `DISCONNECTED`, the skeleton went back to the origin and the fed tracker kept its last pose.
- Server 21 keeps a fed tracker's settings in `vrconfig.yml` under its serial (`SteamVRBridge.createNewTracker`). The client sends the serials Monado's driver sends for the session's devices, `KestrelVR HMD`, `KestrelVR Left Controller` and `KestrelVR Right Controller`.

### Rewrite

The rewrite's only Unix socket is `SlimeVRRpc` (`server/desktop/src/main/java/dev/slimevr/desktop/ipc/ipc.kt`). It drops a connection whose frame payload, the length minus 4, is over 256 KiB. Its schema is not compatible with schema 21:

- `MessageBundle` field 2 is `driver_msgs`. In schema 21 it is `pub_sub_msgs`.
- The `RpcMessage` union is renumbered, and `SettingsRequest` and `SettingsResponse` are gone.
- `RpcMessageHeader` has a `reply_to` field at id 1.
- `DataFeedConfig` and `DataFeedUpdate` fields have moved, and `synthetic_trackers` is gone.
- `BodyPart` is renumbered. It drops `CHEST`, `WAIST`, `LEFT_HIP` and `RIGHT_HIP`, and adds `LOWER_CHEST`, `UPPER_WAIST` and `LOWER_WAIST`.

A driver uses `driver_protocol` messages on the same socket instead of `SlimeVRInput` (`server/core/src/main/java/dev/slimevr/solarxr/driver/`). While the rewrite's driver setting is on, it sends `HandshakeAvailable` to each connection, and again to each connection when the setting is turned on. The driver answers with `HandshakeRequest { driver_name, bone_mask }`, and the server replies `ACCEPTED`, `REJECTED_UNNAMED`, `REJECTED_DUPLICATE` or `REJECTED_DISABLED`. `REJECTED_DUPLICATE` means another connection shook hands with the same name, and the server sends nothing more after it. When the user turns the driver setting off, the server marks the driver's trackers `DISCONNECTED` and sends `REJECTED_DISABLED` unasked. `DriverSettingsRequest` returns the setting in `DriverSettingsResponse`, without shaking hands.

The driver adds its own devices with `AddTrackerRequest`, and the server answers with `CREATED` or `ALREADY_EXISTS` and the tracker's id, or `ERROR`. Ids come from one counter per server run that starts at 1. `ALREADY_EXISTS` gives the same id for a hardware identifier the server already has a tracker for in this run, such as after the driver reconnects. `ERROR` comes while another driver holds that tracker, or before an accepted handshake. The server stores each tracker's settings under `driver:` and its hardware identifier. A new tracker starts `DISCONNECTED`, and a reconnect sets an existing one back to it. The driver then sends `UpdateTrackerPosition`, `UpdateTrackerStatus` and `UpdateTrackerBattery`. The server ignores `angular_velocity` in `UpdateTrackerPosition`, and turns `linear_velocity` into an acceleration with its x and z swapped (`solarxr/driver/incoming.kt`).

After an accepted handshake with a `bone_mask`, the server sends the skeleton as `SkeletonUpdate` and battery changes as `BoneBatteryUpdate`. `bone_mask` names the `Bone` fields to send. `SkeletonUpdate` carries velocities only while the driver setting `sendVelocity` is on, and it is off by default. It carries every bone of the skeleton, fingers and toes included, so a driver picks the bones it wants itself (`driver_protocol.fbs`). The rewrite also serves the data feed to a connection that has not shaken hands (`solarxr/datafeed/datafeed.kt`). KestrelVR does not use it, since `SkeletonUpdate` carries the skeleton.

The rewrite writes no field that holds its default, so an accepted handshake arrives as a `HandshakeResponse` without a status, and `ACCEPTED` and `CREATED` are both 0. A reply carries the request's `tx_id` as its `reply_to`. A message with `reply_to` set counts as a reply and the server does not act on it (`solarxr/module.kt`). A message whose type it cannot decode ends its handling of the rest of that bundle.

#### Bone routing

The rewrite has no SteamVR tracker toggles. Bone routing decides which bones go to which output: `DRIVER` for SteamVR or Monado, `VRC_OSC` and `VMC` (`rpc/bone_routing.fbs`, `server/core/src/main/java/dev/slimevr/routing/`). `BoneRoutingSettingsRequest` returns `BoneRoutingSettingsResponse`, and the server sends every connection a new one on each change. The driver output takes the upper chest, hip, upper legs, feet, shoulders, upper arms and hands. In automatic mode, the default, a bone with a physical tracker goes to the first active output of `DRIVER` and `VRC_OSC`, and the driver output is active while some connection has an accepted handshake. So while KestrelVR's driver is connected, automatic routing moves those bones from VRChat OSC to the driver. Automatic mode never routes the hands. The user routes them on the Bone Routing page, since a hand sent to the driver takes over the real controllers.

#### Live run

A probe connected to the rewrite at `06a54e1` on 2026-11-28, with six SlimeVR trackers, and shook hands as `KestrelVR-probe` with a mask of six `Bone` fields and no trackers of its own. It showed:

- On connect the server sent `ResetsSettingsResponse`, `HandshakeAvailable`, `TrackingChecklistResponse` and `UnknownDevicesResponse` within 3 ms. RPC messages the client did not ask for also arrive later, at any time.
- `DriverSettingsRequest` with `tx_id` 1 got `DriverSettingsResponse` with `reply_to` 1.
- `HandshakeResponse` came with `reply_to` set to the request's `tx_id` and no status.
- `BoneRoutingSettingsResponse` came as the reply to the request, then twice more as the driver output went active. In the last one, `DRIVER` was among the outputs of the upper chest, hip, upper legs and feet. The arms, shoulders and hands were not routed to it.
- `SkeletonUpdate` carried all 61 bones, about 434 times a second, 4496 bytes each. Positions are in meters with Y up. With no head pose fed, the head was at (0, 1.6, 0).
- `BoneBatteryUpdate` messages arrived as well.

### Telling them apart

A `SlimeVRInput` socket in the same directory as `SlimeVRRpc` that accepts a connection means server 21. Server 21 deletes its socket files only on a clean exit, so a file alone can be left over from a crash. Otherwise the client takes the server for the rewrite and reads frames for `HandshakeAvailable`, skipping the rest. If none comes within a second, it sends `DriverSettingsRequest`. An answer with the setting off means the rewrite with its driver setting off: the client stays connected and waits for `HandshakeAvailable`. An answer with the setting on gives the offer two more seconds. The rewrite answers from the setting's current value and sends the offer from a separate watcher of it, so the answer can come first when the user has just turned the setting on (`solarxr/driver/handshake.kt`, `solarxr/rpc/driver-settings.kt`). No answer within two seconds, or no offer after an answer with the setting on, means a server the client cannot read, and it drops the connection and tries again later.

## Monado's driver

Monado has a SolarXR driver, `drv_solarxr` (`src/xrt/drivers/solarxr/`, 2991 lines of C). WiVRn's Monado patches do not touch it. WiVRn uses it like this:

1. `XRT_BUILD_DRIVER_SOLARXR` follows `WIVRN_FEATURE_SOLARXR`, which is on by default, and `XRT_FEATURE_OPENXR_BODY_TRACKING_FB` is on (`server/CMakeLists.txt`). With the option on, `wivrn-server` links `drv_solarxr`.
2. When a headset connects, after its own devices, `wivrn_session` calls `solarxr_device_create_xdevs` with the HMD's tracking origin and the free device slots.
3. The first device returned becomes `static_roles.body`, and `solarxr_device_set_feeder_devices` gives it every earlier device to send to SlimeVR.
4. Its destructor calls `solarxr_device_clear_feeder_devices` before it destroys any device.

`solarxr_device_create_xdevs` connects to `SlimeVRRpc` and waits up to `SOLARXR_STARTUP_TIMEOUT_MS` (an environment variable, default 4000 ms) for the first frame. It returns no devices if the connection fails, if no frame comes, or if that frame is not a bundle with exactly one `DataFeedUpdate`. Otherwise it creates:

- One body device, `XRT_DEVICE_FB_BODY_TRACKING` of type `XRT_DEVICE_TYPE_BODY_TRACKER`, with the inputs `XRT_INPUT_FB_BODY_TRACKING` and `XRT_INPUT_META_FULL_BODY_TRACKING`.
- One `XRT_DEVICE_VIVE_TRACKER` of type `XRT_DEVICE_TYPE_GENERIC_TRACKER` per synthetic tracker without a `device_id`, with one `XRT_INPUT_GENERIC_TRACKER_POSE` input, up to 32 or the free slots minus one, whichever is fewer. With `SOLARXR_RAW_TRACKERS` set it creates them from the physical trackers instead.

A tracker gives poses only after a `SettingsResponse` has arrived, and only while its body part is on in the `steam_vr_trackers` toggles. `NECK` is always on and `HEAD` always off. A tracker without a body part never gives poses.

The driver works only with server 21. It hard-codes schema 21's field ids and union numbers, builds its requests as fixed byte layouts, and sends poses on `SlimeVRInput`. It has these faults at this commit:

- It reads only the first data feed message of each bundle (`data_feed_msgs.data[0]`).
- It stores the trackers' linear acceleration as their linear velocity.
- Its thread exits on a `recv()` error, spins when SlimeVR closes the socket cleanly, and never reconnects. SlimeVR has to be running before the session starts, and a SlimeVR restart loses the trackers until the next session.
- It counts trackers once, at startup.

A feeder reports every device with orientation tracking over `SlimeVRInput`. It maps HMDs to SlimeVR's `HMD` role, left and right controllers to `LEFT_CONTROLLER` and `RIGHT_CONTROLLER`, any-hand controllers to `GENERIC_CONTROLLER`, and everything else to `NONE`. It sends a pose whenever the orientation is valid, once per data feed bundle from SlimeVR, with status `OK` while the orientation is tracked and `DISCONNECTED` otherwise. KestrelVR's HMD keeps its last pose valid but untracked while no headset is connected (`server/monado/hmd.cpp`), so SlimeVR would get a frozen head marked `DISCONNECTED`. Whether SlimeVR uses that pose is unverified.

[Monado MR !2956](https://gitlab.freedesktop.org/monado/monado/-/merge_requests/2956) ports the driver to the rewrite's schema and `driver_protocol`. Its state and the Monado commit it targets are unverified.

## Design

### Client crate

A new crate, `kestrel-solarxr`, holds the SolarXR client. It has no native dependencies, so its tests run with plain `cargo test`. It contains:

- The socket search and the framing, with each server's frame limit.
- A FlatBuffers reader and writer for the tables the client uses, without `unsafe`. `flatc`'s Rust output for all of schema 21 is about 32,000 lines, with `unsafe` in every accessor. Fixtures that `flatc` builds from JSON against each schema check the field ids (`crates/kestrel-solarxr/fixtures`).
- A server detector, as in [Telling them apart](#telling-them-apart).
- For server 21: `StartDataFeed`, `SettingsRequest` and the protobuf feeder on `SlimeVRInput`.
- For the rewrite: the handshake as `KestrelVR`, bone routing, `SkeletonUpdate` and `driver_protocol` feeding ([The rewrite's driver](#the-rewrites-driver)).
- A table from each schema's `BodyPart` to one body part type, leaving out the finger and toe bones.
- Reconnecting while the session runs.

The client runs on its own thread in `kestrel-session` and keeps the latest pose of each tracker and bone. The session feeds it the head pose and each controller's grip pose as the headset reports them. A pose goes to SlimeVR while it is valid and its orientation tracked, as Monado's feeder does. Otherwise SlimeVR hears that the device is not tracked. It also hears that for a device the headset has not reported for 250 ms, which happens when a controller turns off, and for all three while the link is lost or no headset is connected (`crates/kestrel-session/src/slimevr.rs`).

Monado's driver stays off. The decision rests on three things:

- It cannot read the rewrite's schema.
- The parsing has to be tested. architecture.md section 11 asks for unit tests per crate, and `server/monado` has no C++ test setup.
- Its blocking start, missing reconnect and fixed tracker count would each need patches to Monado.

### The rewrite's driver

On `HandshakeAvailable` the client sends `HandshakeRequest` with the driver name `KestrelVR` and a `bone_mask` of `body_part`, `orientation` and `tail_position`, which keeps each `SkeletonUpdate` small, and a `BoneRoutingSettingsRequest`, since the server sends the routing unasked only when it changes. A driver named `SteamVR` would make the rewrite start its SteamVR bindings helper, and Monado's driver in MR !2956 is named `Monado`. After `REJECTED_DUPLICATE` the client sends the handshake again every two seconds, since the server says nothing more. After `REJECTED_DISABLED` it forgets its trackers and the skeleton and waits for the next `HandshakeAvailable`.

Once the handshake is accepted, the client adds the head and both controllers with `AddTrackerRequest`, each with its own `tx_id`. Their hardware identifier and display name are the serials sent to server 21, the manufacturer is `KestrelVR`, and the body parts are `HEAD`, `LEFT_HAND` and `RIGHT_HAND`, for which the server picks its HMD and controller offsets. A tracker gets nothing until its id is known. Then it gets its current status, and from there each new pose as `UpdateTrackerPosition` with status `OK`, or `DISCONNECTED` once while the device is not tracked. It sends no velocities. Each message goes in a bundle of its own.

A role's pose comes from its bone in the latest `SkeletonUpdate` while the latest `BoneRoutingSettingsResponse` routes that bone to `DRIVER`. The bones are the body parts of server 21's computed trackers: the hip for the waist, the upper chest for the chest, the upper legs for the knees, the feet, the upper arms for the elbows and the hands. The pose is the bone's `orientation` at its `tail_position`. Server 21 puts a computed tracker at the tail of a tracker bone of zero length on the body bone, rotated by the body bone's global rotation with its rest offset (`HumanSkeleton.updateComputedTracker` at v21.1.0). The rewrite's `orientation` is the bone's rotation times the same rest offset (`skeleton/module.kt`). MR !2956 uses the same fields.

### Devices

With `slimevr` on, `create_system` adds ten generic tracker devices after the controllers, one per SteamVR tracker toggle of server 21: the waist, the chest, and the left and right knee, foot, elbow and hand (`TrackerRole` in `kestrel-solarxr`, `server/monado/tracker.cpp`). Monado's device list cannot change after `create_system` (`oxr_xdev.c`). Each role has its device from the start, so a tracker SlimeVR adds later already has one. A device gives a pose while SlimeVR sends its role to SteamVR: from server 21, the computed tracker with its role while the user has the role's toggle on, and from the rewrite, the role's bone while bone routing sends that bone to the driver ([The rewrite's driver](#the-rewrites-driver)). Otherwise it has no valid pose. Server 21's body part table follows Monado's driver. The hip and the waist count as the waist, the chest and the upper chest as the chest, the upper leg as the knee, and the upper arm and the shoulder as the elbow.

Each device's name and serial is `KestrelVR Tracker` and its role, such as `KestrelVR Tracker Left Knee`. xrizer makes an OpenVR generic tracker only of a device whose name contains `tracker` (`create_monado_generic_trackers`, `src/input/devices.rs` at xrizer `a6c27cc`). It gives the tracker no role and fills its other properties from the Vive Tracker profile, so OpenVR apps tell trackers apart only by serial. A device without a pose still counts as a connected tracker in OpenVR, with `bPoseIsValid` false in each frame's pose.

A device's pose is SlimeVR's latest, in the session's stage space, without prediction or velocities. Monado's driver also passes the poses through untransformed, and SlimeVR's skeleton follows the head pose fed to it ([Server 21](#server-21)).

There is no body device yet. xrizer does not read `XR_FB_body_tracking`, so it would serve only OpenXR apps. `XRT_FEATURE_OPENXR_BODY_TRACKING_FB` turns on `XR_FB_body_tracking`. `XRT_FEATURE_OPENXR_BODY_TRACKING_FULL_BODY_META`, which depends on it and is on by default, turns on `XR_META_body_tracking_full_body`. Monado has `XR_HTCX_vive_tracker_interaction` always off, so OpenXR apps reach single trackers only through `XR_MNDX_xdev_space`. It has no body part field, only each device's name and serial.

### Setting

A `slimevr` setting, off by default, turns the client on. `kestrel config set slimevr on` and the SlimeVR Trackers switch on the dashboard's settings page change it. The session's device list is fixed when it starts, so changing `slimevr` restarts the session once no app runs, as `name` does. Until then the running session keeps its client.

The session reports the client's state in a `slimevr` message on the link ([server.md](server.md#link)), with the number of trackers apps get a pose for. It sends one at start, then one on each change, checked at most every 500 ms. The daemon shows it as the `SlimeVR` property, and `kestrel status` and the dashboard show it. The states are:

| State | Meaning |
|---|---|
| `off` | The client does not run. |
| `no-server` | No `SlimeVRRpc` accepts a connection. |
| `unsupported-server` | A server answers on `SlimeVRRpc` alone, but sends nothing the client can read as the rewrite. The client reads the rewrite at `06a54e1`, so a later build that changed its schema shows as this. |
| `driver-off` | The rewrite answers with its driver setting off, which is Enable under Settings, SteamVR / Monado in its GUI. |
| `driver-taken` | The rewrite answers, but another driver named `KestrelVR` is connected to it, such as a second session's client. |
| `connected` | Connected to server 21, or to the rewrite with an accepted handshake. |

`kestrel doctor` connects to `SlimeVRRpc`, and tells server 21 from the rewrite by whether the `SlimeVRInput` next to it accepts a connection, which it closes at once. Server 21 queues a second `SlimeVRInput` client behind the session's (`UnixSocketBridge.run` accepts the next client only after the current one has gone), so the connection succeeds from the listen backlog, and server 21 drops it when it gets to it. Server 21 checks for a socket in use the same way at startup (`SocketUtils.isSocketInUse`). A file left over from a crash refuses the connection. The doctor sends server 21 nothing. From the rewrite it reads frames for up to a second for `HandshakeAvailable`, and without one sends `DriverSettingsRequest` and waits up to a second for the answer, and after an answer with the setting on, up to a second more for the offer. It never shakes hands, which would take the name `KestrelVR` from a running session and move bones in the rewrite's routing. A connection that does not shake hands costs the rewrite two log lines and stores nothing. The check passes for the rewrite with its driver setting on. It warns when the server says nothing it can read. While the `slimevr` setting is on, or the daemon cannot be reached, it warns when the rewrite's driver setting is off, naming the setting to turn on. While the `slimevr` setting is off, it warns when server 21 or the rewrite with its driver setting on answers.

## Spike

Branch `spike/solarxr-driver`, which is not for merging, turns on `drv_solarxr` and `XRT_FEATURE_OPENXR_BODY_TRACKING_FB` and wires the driver into `create_system` as WiVRn does. It wraps the system devices' destroy function so the feeder lets go of the head and controllers before Monado frees them. Runs on 2026-11-28, with server 21 on the same PC. The first three had no trackers or headset connected:

- Without a SlimeVR server, the driver logged the three paths it tried and created no devices, and the session ran and exited with status 0.
- With server 21, the driver enumerated 11 synthetic trackers and registered the HMD and both controllers with the feeder on `SlimeVRInput`. The first bundle held one `DataFeedUpdate`, and `SettingsResponse` came in a later one, which set the bone mask to `0x4`, `NECK` alone, since every SteamVR tracker toggle was off. With `automaticSharedTrackersToggling` on, SlimeVR turns a toggle on when a tracker is assigned to its body part. The feeder let go of all three devices before they were freed, and the session exited with status 0.
- `monado-ctl` listed 15 devices over IPC: the HMD, both controllers, `SolarXR IPC Connection` (the body device) and `SolarXR Tracker "Computed right hand"` through `"Computed head"`, for both hands, elbows, feet and knees, the hip, the chest and the head.
- VRChat through Proton and xrizer, started from Steam with `kestrel-server` running the spike's session, used the SlimeVR trackers for full-body tracking. SlimeVR had turned on the SteamVR toggles for the waist, chest, knees and feet.

## Tests

- `kestrel-solarxr` unit tests: framing (a length under 4, over the limit, split across reads and timeouts), the socket search order, the server detector, decoding bundles that `flatc` built from each schema (`crates/kestrel-solarxr/fixtures`), the field ids of the rewrite requests the client writes, and the feeder's protobuf messages. No SlimeVR server is needed.
- A fake server 21 in the crate's tests serves `SlimeVRRpc` and `SlimeVRInput` from a temporary directory, for reconnecting, late trackers and the poses each role gives while its toggle is on.
- A fake rewrite serves `SlimeVRRpc` alone. It sends an RPC message before `HandshakeAvailable`, checks the handshake's name and mask, answers the trackers as `CREATED` and `ALREADY_EXISTS`, and sends routing and skeletons. The tests cover poses only for routed bones, a routing change taking a pose away, fed poses reaching the right tracker ids with `DISCONNECTED` sent once, tracker ids answered out of order and one tracker refused, the driver setting turned off and on, the setting off at connect, an answer that the setting is on arriving before the offer, a server it cannot read, `REJECTED_DUPLICATE` and a handshake sent again, and reconnecting.
- `kestrel-session` unit tests: the tracker names, the state report, and a device the headset stops reporting counting as not tracked.
- `crates/kestrel-server/tests/dbus.rs` checks the `slimevr` setting, that changing it restarts the session with `KESTREL_SLIMEVR`, and that a fake session's `slimevr` message shows in the `SlimeVR` property. `kestrel-doctor` tests its SlimeVR check against listeners in temporary directories, including a rewrite that offers a handshake, one that answers its driver setting is off, and a left-over `SlimeVRInput` file next to the rewrite, with bundles from the `flatc` fixtures.
- VRChat through Proton and xrizer, with SlimeVR Server v21.1.0 and the `slimevr` setting on, used the session's tracker devices for full-body tracking. After SlimeVR was restarted during the session, the client reconnected and the trackers came back.
- The client ran against the rewrite at `06a54e1` on 2026-11-28, with six SlimeVR trackers and no headset, feeding a head pose at 1.7 m. The server accepted the handshake and the three trackers. The waist, chest, knees and feet gave poses, the routes automatic routing gives those six trackers. While the fed head swayed 20 cm along x, every one of the six moved with it along x by the same amount.
- Not yet run: a session with a headset against the rewrite, VRChat against the rewrite, and either server with an OpenXR app that lists `XR_MNDX_xdev_space` devices and reads `XR_FB_body_tracking`. Which app to use is open: `hello_xr` does neither.

## Order of work

Steps 1 to 4 are done.

1. A spike on a branch that is not merged: Monado's driver in the session as WiVRn wires it, against server 21, to see what apps and xrizer get ([Spike](#spike)).
2. `kestrel-solarxr` with schema 21, its tests and the fake server.
3. The session's devices, the `slimevr` setting and the status.
4. The rewrite's schema and `driver_protocol`.

## Open questions

- SolarXR's coordinate frame, and how it lines up with the session's stage origin once SlimeVR has the head pose.
- xrizer creates OpenVR generic trackers from `XR_MNDX_xdev_space` devices (`create_monado_generic_trackers`, filtered by `XRIZER_TRACKER_SERIALS`). VRChat tracks the body with them ([Spike](#spike)). Whether xrizer gives them roles, and whether it reads `XR_FB_body_tracking` at all, is open. OpenVR apps that need roles may need a mapping in KestrelVR.
- Whether the rewrite's schema is final for its first release.
- How to handle the rewrite taking the HMD's body part away. When a tracker becomes present while another present tracker has its body part, the rewrite sets the new one's body part to none and stores that (`tracker/behaviours/assignment-conflict.kt`). So if another `HEAD` tracker, such as the official SteamVR driver's HMD, is present when KestrelVR's HMD goes `OK`, the HMD loses its body part across restarts and no longer drives the skeleton's head. The client cannot undo it over the driver protocol. The user assigns the HMD to the head again in SlimeVR.
