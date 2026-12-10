//! The server rewrite: the SolarXR messages a driver exchanges with it, from
//! SolarXR-Protocol `77cabf5`, the submodule commit of SlimeVR-Server
//! `server-rewrite` at `06a54e1`. Field ids are the field's position in its
//! table, counting a union as two fields, its type and then its value.
//!
//! The rewrite leaves out a scalar or enum field that holds its default, so a
//! missing field reads as 0 or false. `HandshakeResponse` arrives without a
//! status when the handshake is accepted.

use std::collections::BTreeSet;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crate::flatbuf::{DecodeError, Table, TableValue, Value};
use crate::frame::{FrameReader, RECEIVE_LIMIT, REWRITE_SEND_LIMIT, write_frame};
use crate::{BodyPart, FedDevice, Pose, Skeleton};

/// The driver name the client shakes hands with. The rewrite rejects a
/// handshake with a name another connection already uses, so it differs from
/// the `Monado` of Monado's driver (MR !2956), and the rewrite starts its
/// SteamVR bindings helper for a driver named `SteamVR`.
pub const DRIVER_NAME: &str = "KestrelVR";

/// `MessageBundle { data_feed_msgs, rpc_msgs, driver_msgs }`.
mod bundle {
    pub const RPC_MSGS: u16 = 1;
    pub const DRIVER_MSGS: u16 = 2;
}

/// `DriverMessageHeader` and `RpcMessageHeader`, which share their layout:
/// `{ tx_id, reply_to, message }`.
mod header {
    pub const TX_ID: u16 = 0;
    pub const REPLY_TO: u16 = 1;
    pub const MESSAGE: u16 = 2;
}

/// `DriverMessage` union members.
mod driver_message {
    pub const HANDSHAKE_AVAILABLE: u8 = 1;
    pub const HANDSHAKE_REQUEST: u8 = 2;
    pub const HANDSHAKE_RESPONSE: u8 = 3;
    pub const ADD_TRACKER_REQUEST: u8 = 4;
    pub const ADD_TRACKER_RESPONSE: u8 = 5;
    pub const UPDATE_TRACKER_STATUS: u8 = 6;
    pub const UPDATE_TRACKER_POSITION: u8 = 8;
    pub const SKELETON_UPDATE: u8 = 9;
}

/// `RpcMessage` union members.
mod rpc_message {
    pub const BONE_ROUTING_SETTINGS_REQUEST: u8 = 111;
    pub const BONE_ROUTING_SETTINGS_RESPONSE: u8 = 112;
    pub const DRIVER_SETTINGS_REQUEST: u8 = 114;
    pub const DRIVER_SETTINGS_RESPONSE: u8 = 115;
}

/// `HandshakeStatus`.
mod handshake_status {
    pub const ACCEPTED: u8 = 0;
    pub const REJECTED_UNNAMED: u8 = 1;
    pub const REJECTED_DUPLICATE: u8 = 2;
    pub const REJECTED_DISABLED: u8 = 3;
}

/// `AddTrackerStatus`. `CREATED` and `ALREADY_EXISTS` both carry the
/// tracker's id.
mod add_tracker_status {
    pub const ERROR: u8 = 2;
}

/// `BoneMask` fields, which follow `Bone`'s: `body_part`, `bone_length`,
/// `rotation`, `orientation`, `head_position`, `tail_position`,
/// `linear_velocity`, `angular_velocity`.
mod bone {
    pub const BODY_PART: u16 = 0;
    pub const ORIENTATION: u16 = 3;
    pub const TAIL_POSITION: u16 = 5;
}

/// `RoutingOutput.DRIVER`, "whatever is connected over the driver IPC:
/// SteamVR or Monado".
const ROUTING_OUTPUT_DRIVER: u8 = 0;

/// The rewrite's `BodyPart` for a fed device. It gives a `HEAD` tracker from
/// a driver the offset from the eyes to the head's centre, and the hands the
/// offsets of a Quest 3 controller (`solarxr/driver/incoming.kt`).
fn body_part(device: FedDevice) -> u8 {
    match device {
        FedDevice::Head => 1,
        FedDevice::LeftController => 18,
        FedDevice::RightController => 19,
    }
}

/// `TrackerStatus`, as far as the client sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerStatus {
    Disconnected = 1,
    Ok = 2,
}

fn message_header(tx_id: Option<u32>, kind: u8, message: TableValue) -> TableValue {
    let table = match tx_id {
        Some(tx_id) => TableValue::new().with(header::TX_ID, Value::U32(tx_id)),
        None => TableValue::new(),
    };
    table.with_union(header::MESSAGE, kind, message)
}

/// A bundle with one driver message. The rewrite skips the rest of a bundle
/// after a message it cannot decode, so each message goes on its own.
fn driver(tx_id: Option<u32>, kind: u8, message: TableValue) -> Vec<u8> {
    TableValue::new()
        .with(
            bundle::DRIVER_MSGS,
            Value::Tables(vec![message_header(tx_id, kind, message)]),
        )
        .finish()
}

fn rpc(tx_id: Option<u32>, kind: u8, message: TableValue) -> Vec<u8> {
    TableValue::new()
        .with(
            bundle::RPC_MSGS,
            Value::Tables(vec![message_header(tx_id, kind, message)]),
        )
        .finish()
}

/// `HandshakeRequest { driver_name, bone_mask }`, asking for each bone's body
/// part, orientation and tail, which leaves out the `Bone` fields the client
/// does not read.
#[must_use]
pub fn handshake_request(tx_id: u32) -> Vec<u8> {
    let mask = [bone::BODY_PART, bone::ORIENTATION, bone::TAIL_POSITION]
        .into_iter()
        .fold(TableValue::new(), |mask, field| {
            mask.with(field, Value::Bool(true))
        });
    driver(
        Some(tx_id),
        driver_message::HANDSHAKE_REQUEST,
        TableValue::new()
            .with(0, Value::String(DRIVER_NAME.into()))
            .with(1, Value::Table(mask)),
    )
}

/// Asks which bones go to which output. The rewrite answers this request and
/// then sends each change to every connection.
#[must_use]
pub fn bone_routing_settings_request(tx_id: u32) -> Vec<u8> {
    rpc(
        Some(tx_id),
        rpc_message::BONE_ROUTING_SETTINGS_REQUEST,
        TableValue::new(),
    )
}

#[must_use]
pub fn driver_settings_request(tx_id: u32) -> Vec<u8> {
    rpc(
        Some(tx_id),
        rpc_message::DRIVER_SETTINGS_REQUEST,
        TableValue::new(),
    )
}

/// `AddTrackerRequest { hardware_identifier, display_name, manufacturer,
/// body_part }`. The rewrite keeps the tracker's settings under its hardware
/// identifier.
#[must_use]
pub fn add_tracker_request(tx_id: u32, device: FedDevice) -> Vec<u8> {
    driver(
        Some(tx_id),
        driver_message::ADD_TRACKER_REQUEST,
        TableValue::new()
            .with(0, Value::String(device.serial().into()))
            .with(1, Value::String(device.serial().into()))
            .with(2, Value::String("KestrelVR".into()))
            .with(3, Value::U8(body_part(device))),
    )
}

/// Fixed wire length of an `UpdateTrackerPosition` bundle.
pub const UPDATE_TRACKER_POSITION_LEN: usize = 104;

/// Fixed wire length of an `UpdateTrackerStatus` bundle.
pub const UPDATE_TRACKER_STATUS_LEN: usize = 72;

/// Pre-encoded FlatBuffers layout for `MessageBundle { driver_msgs: [DriverMessageHeader {
/// message: UpdateTrackerPosition { tracker_id, rotation, position } }] }`.
/// Dynamic fields sit at bytes 72..74 (`tracker_id`), 76..92 (`rotation`) and 92..104 (`position`).
const UPDATE_TRACKER_POSITION_TEMPLATE: [u8; UPDATE_TRACKER_POSITION_LEN] = [
    // Root table offset (16).
    16,
    0,
    0,
    0,
    // MessageBundle vtable: len=10, size=8, fields=[0, 0, 4], 2 bytes pad.
    10,
    0,
    8,
    0,
    0,
    0,
    0,
    0,
    4,
    0,
    0,
    0,
    // MessageBundle table at 16: soffset=12, driver_msgs uoffset=4 -> 24.
    12,
    0,
    0,
    0,
    4,
    0,
    0,
    0,
    // driver_msgs vector at 24: len=1, elem[0] uoffset=16 -> 44.
    1,
    0,
    0,
    0,
    16,
    0,
    0,
    0,
    // DriverMessageHeader vtable at 32: len=12, size=12, fields=[0, 0, 4, 8].
    12,
    0,
    12,
    0,
    0,
    0,
    0,
    0,
    4,
    0,
    8,
    0,
    // DriverMessageHeader table at 44: soffset=12, type=UPDATE_TRACKER_POSITION(8), pad, uoffset=16 -> 68.
    12,
    0,
    0,
    0,
    driver_message::UPDATE_TRACKER_POSITION,
    0,
    0,
    0,
    16,
    0,
    0,
    0,
    // UpdateTrackerPosition vtable at 56: len=10, size=36, fields=[4, 8, 24], 2 bytes pad.
    10,
    0,
    36,
    0,
    4,
    0,
    8,
    0,
    24,
    0,
    0,
    0,
    // UpdateTrackerPosition table at 68: soffset=12, tracker_id (72..74), pad, quat (76..92), vec3 (92..104).
    12,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
];

/// Pre-encoded FlatBuffers layout for `MessageBundle { driver_msgs: [DriverMessageHeader {
/// message: UpdateTrackerStatus { tracker_id, status } }] }`.
/// Dynamic fields sit at bytes 68..70 (`tracker_id`) and byte 70 (`status`).
const UPDATE_TRACKER_STATUS_TEMPLATE: [u8; UPDATE_TRACKER_STATUS_LEN] = [
    // Root table offset (16).
    16,
    0,
    0,
    0,
    // MessageBundle vtable: len=10, size=8, fields=[0, 0, 4], 2 bytes pad.
    10,
    0,
    8,
    0,
    0,
    0,
    0,
    0,
    4,
    0,
    0,
    0,
    // MessageBundle table at 16: soffset=12, driver_msgs uoffset=4 -> 24.
    12,
    0,
    0,
    0,
    4,
    0,
    0,
    0,
    // driver_msgs vector at 24: len=1, elem[0] uoffset=16 -> 44.
    1,
    0,
    0,
    0,
    16,
    0,
    0,
    0,
    // DriverMessageHeader vtable at 32: len=12, size=12, fields=[0, 0, 4, 8].
    12,
    0,
    12,
    0,
    0,
    0,
    0,
    0,
    4,
    0,
    8,
    0,
    // DriverMessageHeader table at 44: soffset=12, type=UPDATE_TRACKER_STATUS(6), pad, uoffset=12 -> 64.
    12,
    0,
    0,
    0,
    driver_message::UPDATE_TRACKER_STATUS,
    0,
    0,
    0,
    12,
    0,
    0,
    0,
    // UpdateTrackerStatus vtable at 56: len=8, size=8, fields=[4, 6].
    8,
    0,
    8,
    0,
    4,
    0,
    6,
    0,
    // UpdateTrackerStatus table at 64: soffset=8, tracker_id (68..70), status (70), pad.
    8,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
];

/// Encodes `UpdateTrackerPosition { tracker_id, rotation, position, .. }` into
/// a fixed stack buffer without heap allocation. Bit-exact with the
/// [`TableValue`] builder.
#[must_use]
pub fn encode_update_tracker_position(
    tracker_id: u16,
    pose: Pose,
) -> [u8; UPDATE_TRACKER_POSITION_LEN] {
    let mut buf = UPDATE_TRACKER_POSITION_TEMPLATE;
    buf[72..74].copy_from_slice(&tracker_id.to_le_bytes());
    let q = pose.orientation;
    buf[76..80].copy_from_slice(&q.x.to_le_bytes());
    buf[80..84].copy_from_slice(&q.y.to_le_bytes());
    buf[84..88].copy_from_slice(&q.z.to_le_bytes());
    buf[88..92].copy_from_slice(&q.w.to_le_bytes());
    let p = pose.position;
    buf[92..96].copy_from_slice(&p.x.to_le_bytes());
    buf[96..100].copy_from_slice(&p.y.to_le_bytes());
    buf[100..104].copy_from_slice(&p.z.to_le_bytes());
    buf
}

/// Encodes `UpdateTrackerStatus { tracker_id, status }` into a fixed stack
/// buffer without heap allocation. Bit-exact with the [`TableValue`] builder.
#[must_use]
pub fn encode_update_tracker_status(
    tracker_id: u16,
    status: TrackerStatus,
) -> [u8; UPDATE_TRACKER_STATUS_LEN] {
    let mut buf = UPDATE_TRACKER_STATUS_TEMPLATE;
    buf[68..70].copy_from_slice(&tracker_id.to_le_bytes());
    buf[70] = status as u8;
    buf
}

/// `UpdateTrackerPosition { tracker_id, rotation, position, .. }`. The
/// velocities are left out: the rewrite ignores the angular velocity and
/// turns the linear velocity into an acceleration with its axes swapped
/// (`solarxr/driver/incoming.kt`).
#[must_use]
pub fn update_tracker_position(tracker_id: u16, pose: Pose) -> Vec<u8> {
    encode_update_tracker_position(tracker_id, pose).to_vec()
}

/// `UpdateTrackerStatus { tracker_id, status }`.
#[must_use]
pub fn update_tracker_status(tracker_id: u16, status: TrackerStatus) -> Vec<u8> {
    encode_update_tracker_status(tracker_id, status).to_vec()
}

/// How the rewrite answered a handshake. It also sends `Disabled` unasked
/// when the user turns its driver setting off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handshake {
    Accepted,
    /// The driver name is empty.
    Unnamed,
    /// Another connection shook hands with the same driver name.
    Duplicate,
    /// The driver setting is off.
    Disabled,
}

/// A message from the rewrite the client acts on.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    HandshakeAvailable,
    HandshakeResponse(Handshake),
    /// The tracker id of the request with `tx_id` `reply_to`, `None` if the
    /// rewrite refused to add it.
    AddTrackerResponse {
        reply_to: Option<u32>,
        tracker_id: Option<u16>,
    },
    SkeletonUpdate(Box<Skeleton>),
    DriverSettingsResponse {
        reply_to: Option<u32>,
        enabled: bool,
    },
    /// The bones routed to the driver output.
    BoneRoutingSettingsResponse(BTreeSet<BodyPart>),
}

/// Decodes a bundle from the rewrite, skipping the messages the client does
/// not act on.
///
/// # Errors
///
/// Fails if the bundle does not follow the FlatBuffers format.
pub fn decode(buf: &[u8]) -> Result<Vec<Message>, DecodeError> {
    let root = Table::root(buf)?;
    let mut messages = Vec::new();
    for header in root.tables(bundle::RPC_MSGS)? {
        let header = header?;
        let reply_to = header.u32(header::REPLY_TO)?;
        match header.union(header::MESSAGE)? {
            Some((rpc_message::DRIVER_SETTINGS_RESPONSE, response)) => {
                // DriverSettingsResponse { enabled, send_velocity }
                messages.push(Message::DriverSettingsResponse {
                    reply_to,
                    enabled: response.bool(0)?,
                });
            }
            Some((rpc_message::BONE_ROUTING_SETTINGS_RESPONSE, response)) => {
                messages.push(Message::BoneRoutingSettingsResponse(routed_to_driver(
                    response,
                )?));
            }
            _ => {}
        }
    }
    for header in root.tables(bundle::DRIVER_MSGS)? {
        let header = header?;
        let reply_to = header.u32(header::REPLY_TO)?;
        let message = match header.union(header::MESSAGE)? {
            Some((driver_message::HANDSHAKE_AVAILABLE, _)) => Message::HandshakeAvailable,
            Some((driver_message::HANDSHAKE_RESPONSE, response)) => {
                // HandshakeResponse { status }
                let status = match response.u8(0)?.unwrap_or(handshake_status::ACCEPTED) {
                    handshake_status::ACCEPTED => Handshake::Accepted,
                    handshake_status::REJECTED_UNNAMED => Handshake::Unnamed,
                    handshake_status::REJECTED_DUPLICATE => Handshake::Duplicate,
                    handshake_status::REJECTED_DISABLED => Handshake::Disabled,
                    _ => continue,
                };
                Message::HandshakeResponse(status)
            }
            Some((driver_message::ADD_TRACKER_RESPONSE, response)) => {
                // AddTrackerResponse { status, tracker_id }. The rewrite's ids
                // start at 1, so 0 is no id.
                let tracker_id = (response.u8(0)?.unwrap_or(0) != add_tracker_status::ERROR)
                    .then(|| response.u16(1))
                    .transpose()?
                    .flatten()
                    .filter(|&id| id != 0);
                Message::AddTrackerResponse {
                    reply_to,
                    tracker_id,
                }
            }
            Some((driver_message::SKELETON_UPDATE, update)) => {
                Message::SkeletonUpdate(Box::new(skeleton(update)?))
            }
            _ => continue,
        };
        messages.push(message);
    }
    Ok(messages)
}

/// `SkeletonUpdate { bones }`, each `Bone { body_part, bone_length,
/// rotation, orientation, head_position, tail_position, .. }`. It carries
/// every bone of the skeleton, fingers and toes included, so the bones
/// without a body part in this crate are skipped before their poses are
/// read.
fn skeleton(update: Table<'_>) -> Result<Skeleton, DecodeError> {
    let mut skeleton = Skeleton::default();
    for bone in update.tables(0)? {
        let bone = bone?;
        let Some(body_part) = BodyPart::from_rewrite(bone.u8(bone::BODY_PART)?.unwrap_or(0)) else {
            continue;
        };
        if let (Some(orientation), Some(position)) = (
            bone.quat(bone::ORIENTATION)?,
            bone.vec3(bone::TAIL_POSITION)?,
        ) {
            skeleton.set(
                body_part,
                Pose {
                    orientation,
                    position,
                },
            );
        }
    }
    Ok(skeleton)
}

/// `BoneRoutingSettingsResponse { automatic, routes, outputs }`, each
/// `BoneRoute { bone, outputs }`.
fn routed_to_driver(response: Table<'_>) -> Result<BTreeSet<BodyPart>, DecodeError> {
    let mut routed = BTreeSet::new();
    for route in response.tables(1)? {
        let route = route?;
        if route.u8s(1)?.contains(&ROUTING_OUTPUT_DRIVER)
            && let Some(body_part) = BodyPart::from_rewrite(route.u8(0)?.unwrap_or(0))
        {
            routed.insert(body_part);
        }
    }
    Ok(routed)
}

/// What a rewrite server says about its driver setting on a new connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverSetting {
    /// It offered a handshake.
    On,
    /// It answered that the setting is off.
    Off,
    /// It neither offered a handshake nor answered that the setting is off,
    /// so it does not speak the rewrite's schema as the client knows it.
    Unknown,
}

/// Reads frames on a new connection until the server offers a handshake.
/// After `handshake_wait` without one it sends a `DriverSettingsRequest` with
/// `tx_id`, and gives up `reply_wait` later. An answer that the setting is on
/// gives the offer another `reply_wait`. The rewrite answers the request from
/// the setting's current value and sends the offer from a separate watcher of
/// the setting, so the answer can come first when the user has just turned it
/// on (`solarxr/driver/handshake.kt`, `solarxr/rpc/driver-settings.kt`).
/// Frames it reads are dropped. Returns `None` once `stopped` is true.
pub(crate) fn await_driver_setting<R: Read>(
    frames: &mut FrameReader<R>,
    mut send: impl FnMut(&[u8]) -> io::Result<()>,
    tx_id: u32,
    (handshake_wait, reply_wait): (Duration, Duration),
    stopped: impl Fn() -> bool,
) -> io::Result<Option<DriverSetting>> {
    let mut deadline = Instant::now() + handshake_wait;
    let mut asked = false;
    loop {
        if stopped() {
            return Ok(None);
        }
        match frames.read_frame() {
            Ok(Some(frame)) => {
                for message in decode(frame).unwrap_or_default() {
                    match message {
                        Message::HandshakeAvailable => return Ok(Some(DriverSetting::On)),
                        Message::DriverSettingsResponse {
                            reply_to: Some(reply_to),
                            enabled,
                        } if reply_to == tx_id => {
                            if !enabled {
                                return Ok(Some(DriverSetting::Off));
                            }
                            deadline = Instant::now() + reply_wait;
                        }
                        _ => {}
                    }
                }
            }
            Ok(None) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "SlimeVR closed the connection",
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            if asked {
                return Ok(Some(DriverSetting::Unknown));
            }
            send(&driver_settings_request(tx_id))?;
            asked = true;
            deadline = Instant::now() + reply_wait;
        }
    }
}

/// Asks the server on `rpc`, a new connection to `SlimeVRRpc`, for its driver
/// setting. It waits up to `handshake_wait` for a handshake offer, then up to
/// `reply_wait` for the answer to a `DriverSettingsRequest`. It never shakes
/// hands, so the server does not take it for a driver.
///
/// # Errors
///
/// Fails if the server closes the connection, or if reading or writing
/// fails.
pub fn driver_setting(
    rpc: &UnixStream,
    handshake_wait: Duration,
    reply_wait: Duration,
) -> io::Result<DriverSetting> {
    rpc.set_read_timeout(Some(Duration::from_millis(20)))?;
    rpc.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut frames = FrameReader::new(rpc, RECEIVE_LIMIT);
    let mut writer = rpc;
    let setting = await_driver_setting(
        &mut frames,
        |message| write_frame(&mut writer, message, REWRITE_SEND_LIMIT),
        1,
        (handshake_wait, reply_wait),
        || false,
    )?;
    Ok(setting.unwrap_or(DriverSetting::Unknown))
}

/// The server side of the rewrite's driver protocol, for the fake server in
/// the tests. Like the rewrite, it leaves out fields that hold their default.
#[cfg(test)]
pub(crate) mod server {
    use super::{bundle, driver_message, header, rpc_message};
    use crate::flatbuf::{DecodeError, Table, TableValue, Value};
    use crate::{Pose, Quat, Vec3};

    pub use super::handshake_status::{ACCEPTED, REJECTED_DISABLED, REJECTED_DUPLICATE};

    pub const ADD_TRACKER_CREATED: u8 = 0;
    pub const ADD_TRACKER_ALREADY_EXISTS: u8 = 1;
    pub const ADD_TRACKER_ERROR: u8 = super::add_tracker_status::ERROR;
    /// `RoutingOutput`.
    pub const DRIVER: u8 = 0;
    pub const VRC_OSC: u8 = 1;
    /// `RpcMessage.ResetsSettingsResponse`, which the rewrite sends to every
    /// new connection.
    pub const RESETS_SETTINGS_RESPONSE: u8 = 24;

    /// A message a client sent.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Request {
        Handshake {
            tx_id: Option<u32>,
            driver_name: String,
            /// The `BoneMask` fields set.
            bone_mask: Vec<u16>,
        },
        BoneRoutingSettings {
            tx_id: Option<u32>,
        },
        DriverSettings {
            tx_id: Option<u32>,
        },
        AddTracker {
            tx_id: Option<u32>,
            hardware_identifier: String,
            display_name: Option<String>,
            manufacturer: Option<String>,
            body_part: u8,
        },
        TrackerPosition {
            tracker_id: u16,
            rotation: Option<Quat>,
            position: Option<Vec3>,
            /// Whether either velocity was sent.
            velocities: bool,
        },
        TrackerStatus {
            tracker_id: u16,
            status: u8,
        },
    }

    /// The requests in a bundle. A request with `reply_to` set is an error,
    /// since the rewrite takes it for a reply and drops it.
    pub fn decode_requests(buf: &[u8]) -> Result<Vec<Request>, DecodeError> {
        let root = Table::root(buf)?;
        let mut requests = Vec::new();
        for (section, header) in root
            .tables(bundle::RPC_MSGS)?
            .map(|header| (bundle::RPC_MSGS, header))
            .chain(
                root.tables(bundle::DRIVER_MSGS)?
                    .map(|header| (bundle::DRIVER_MSGS, header)),
            )
        {
            let header = header?;
            assert_eq!(
                header.u32(header::REPLY_TO)?,
                None,
                "a request with reply_to"
            );
            let tx_id = header.u32(header::TX_ID)?;
            let Some((kind, message)) = header.union(header::MESSAGE)? else {
                continue;
            };
            let string = |id| -> Result<Option<String>, DecodeError> {
                Ok(message.string(id)?.map(str::to_owned))
            };
            requests.push(match (section, kind) {
                (bundle::RPC_MSGS, rpc_message::BONE_ROUTING_SETTINGS_REQUEST) => {
                    Request::BoneRoutingSettings { tx_id }
                }
                (bundle::RPC_MSGS, rpc_message::DRIVER_SETTINGS_REQUEST) => {
                    Request::DriverSettings { tx_id }
                }
                (bundle::DRIVER_MSGS, driver_message::HANDSHAKE_REQUEST) => {
                    let mask = message.table(1)?;
                    let bone_mask = (0..8)
                        .filter(|&field| mask.is_some_and(|mask| mask.bool(field).unwrap_or(false)))
                        .collect();
                    Request::Handshake {
                        tx_id,
                        driver_name: string(0)?.unwrap_or_default(),
                        bone_mask,
                    }
                }
                (bundle::DRIVER_MSGS, driver_message::ADD_TRACKER_REQUEST) => Request::AddTracker {
                    tx_id,
                    hardware_identifier: string(0)?.unwrap_or_default(),
                    display_name: string(1)?,
                    manufacturer: string(2)?,
                    body_part: message.u8(3)?.unwrap_or(0),
                },
                (bundle::DRIVER_MSGS, driver_message::UPDATE_TRACKER_POSITION) => {
                    Request::TrackerPosition {
                        tracker_id: message.u16(0)?.unwrap_or(0),
                        rotation: message.quat(1)?,
                        position: message.vec3(2)?,
                        velocities: message.vec3(3)?.is_some() || message.vec3(4)?.is_some(),
                    }
                }
                (bundle::DRIVER_MSGS, driver_message::UPDATE_TRACKER_STATUS) => {
                    Request::TrackerStatus {
                        tracker_id: message.u16(0)?.unwrap_or(0),
                        status: message.u8(1)?.unwrap_or(0),
                    }
                }
                _ => panic!("unexpected message {kind} in section {section}"),
            });
        }
        Ok(requests)
    }

    fn reply_header(reply_to: Option<u32>, kind: u8, message: TableValue) -> TableValue {
        let table = match reply_to {
            Some(reply_to) => TableValue::new().with(header::REPLY_TO, Value::U32(reply_to)),
            None => TableValue::new(),
        };
        table.with_union(header::MESSAGE, kind, message)
    }

    fn driver(reply_to: Option<u32>, kind: u8, message: TableValue) -> Vec<u8> {
        TableValue::new()
            .with(
                bundle::DRIVER_MSGS,
                Value::Tables(vec![reply_header(reply_to, kind, message)]),
            )
            .finish()
    }

    pub fn rpc(reply_to: Option<u32>, kind: u8, message: TableValue) -> Vec<u8> {
        TableValue::new()
            .with(
                bundle::RPC_MSGS,
                Value::Tables(vec![reply_header(reply_to, kind, message)]),
            )
            .finish()
    }

    /// A table with `value` at `id`, left out when it is 0.
    fn nonzero(table: TableValue, id: u16, value: u8) -> TableValue {
        if value == 0 {
            table
        } else {
            table.with(id, Value::U8(value))
        }
    }

    pub fn handshake_available() -> Vec<u8> {
        driver(None, driver_message::HANDSHAKE_AVAILABLE, TableValue::new())
    }

    pub fn handshake_response(reply_to: Option<u32>, status: u8) -> Vec<u8> {
        driver(
            reply_to,
            driver_message::HANDSHAKE_RESPONSE,
            nonzero(TableValue::new(), 0, status),
        )
    }

    pub fn add_tracker_response(reply_to: Option<u32>, status: u8, tracker_id: u16) -> Vec<u8> {
        driver(
            reply_to,
            driver_message::ADD_TRACKER_RESPONSE,
            nonzero(TableValue::new(), 0, status).with(1, Value::U16(tracker_id)),
        )
    }

    pub fn driver_settings_response(reply_to: Option<u32>, enabled: bool) -> Vec<u8> {
        rpc(
            reply_to,
            rpc_message::DRIVER_SETTINGS_RESPONSE,
            nonzero(TableValue::new(), 0, u8::from(enabled)),
        )
    }

    /// Routes as each bone's `BodyPart` value and its `RoutingOutput`s.
    pub fn bone_routing_settings_response(
        reply_to: Option<u32>,
        routes: &[(u8, &[u8])],
    ) -> Vec<u8> {
        let routes = routes
            .iter()
            .map(|&(bone, outputs)| {
                nonzero(TableValue::new(), 0, bone).with(1, Value::U8s(outputs.to_vec()))
            })
            .collect();
        rpc(
            reply_to,
            rpc_message::BONE_ROUTING_SETTINGS_RESPONSE,
            TableValue::new()
                .with(0, Value::Bool(true))
                .with(1, Value::Tables(routes)),
        )
    }

    /// Bones as their `BodyPart` value and pose, each pose as the bone's
    /// orientation at its tail. Its rotation and head get other values, so a
    /// client that reads the wrong fields gets the wrong pose.
    pub fn skeleton_update(bones: &[(u8, Pose)]) -> Vec<u8> {
        let identity = Quat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        };
        let origin = Vec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        };
        let bones = bones
            .iter()
            .map(|&(body_part, pose)| {
                nonzero(TableValue::new(), 0, body_part)
                    .with(2, Value::quat(identity))
                    .with(3, Value::quat(pose.orientation))
                    .with(4, Value::vec3(origin))
                    .with(5, Value::vec3(pose.position))
            })
            .collect();
        driver(
            None,
            driver_message::SKELETON_UPDATE,
            TableValue::new().with(0, Value::Tables(bones)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Quat, Vec3};

    /// Made with `flatc -b` from the JSON next to each, against
    /// SolarXR-Protocol `77cabf5` (`fixtures/README.md`).
    const HANDSHAKE_AVAILABLE: &[u8] =
        include_bytes!("../fixtures/rewrite/handshake_available.bin");
    const HANDSHAKE_ACCEPTED: &[u8] = include_bytes!("../fixtures/rewrite/handshake_accepted.bin");
    const HANDSHAKE_DISABLED: &[u8] = include_bytes!("../fixtures/rewrite/handshake_disabled.bin");
    const ADD_TRACKER_EXISTS: &[u8] =
        include_bytes!("../fixtures/rewrite/add_tracker_already_exists.bin");
    const ADD_TRACKER_ERROR: &[u8] = include_bytes!("../fixtures/rewrite/add_tracker_error.bin");
    const BONE_ROUTING: &[u8] = include_bytes!("../fixtures/rewrite/bone_routing.bin");
    const SKELETON_UPDATE: &[u8] = include_bytes!("../fixtures/rewrite/skeleton_update.bin");
    const DRIVER_SETTINGS_OFF: &[u8] =
        include_bytes!("../fixtures/rewrite/driver_settings_off.bin");
    const DRIVER_SETTINGS_ON: &[u8] = include_bytes!("../fixtures/rewrite/driver_settings_on.bin");

    fn quat(x: f32, y: f32, z: f32, w: f32) -> Quat {
        Quat { x, y, z, w }
    }

    fn vec3(x: f32, y: f32, z: f32) -> Vec3 {
        Vec3 { x, y, z }
    }

    fn fixture_skeleton() -> Skeleton {
        let mut skeleton = Skeleton::default();
        skeleton.set(
            BodyPart::Hip,
            Pose {
                orientation: quat(0.0, 0.5, 0.0, 0.75),
                position: vec3(0.0, 0.875, 0.125),
            },
        );
        skeleton.set(
            BodyPart::LeftFoot,
            Pose {
                orientation: quat(0.5, 0.0, 0.0, 0.75),
                position: vec3(0.125, 0.0625, 0.25),
            },
        );
        skeleton
    }

    #[test]
    fn decodes_flatc_handshake_messages() -> Result<(), DecodeError> {
        assert_eq!(decode(HANDSHAKE_AVAILABLE)?, [Message::HandshakeAvailable]);
        assert_eq!(
            decode(HANDSHAKE_ACCEPTED)?,
            [Message::HandshakeResponse(Handshake::Accepted)],
            "an accepted handshake has no status"
        );
        assert_eq!(
            decode(HANDSHAKE_DISABLED)?,
            [Message::HandshakeResponse(Handshake::Disabled)]
        );
        Ok(())
    }

    #[test]
    fn decodes_flatc_add_tracker_responses() -> Result<(), DecodeError> {
        assert_eq!(
            decode(ADD_TRACKER_EXISTS)?,
            [Message::AddTrackerResponse {
                reply_to: Some(3),
                tracker_id: Some(7),
            }]
        );
        assert_eq!(
            decode(ADD_TRACKER_ERROR)?,
            [Message::AddTrackerResponse {
                reply_to: Some(4),
                tracker_id: None,
            }]
        );
        Ok(())
    }

    #[test]
    fn decodes_flatc_bone_routing() -> Result<(), DecodeError> {
        assert_eq!(
            decode(BONE_ROUTING)?,
            [Message::BoneRoutingSettingsResponse(BTreeSet::from([
                BodyPart::UpperChest,
                BodyPart::Hip,
                BodyPart::RightFoot,
                BodyPart::RightUpperArm,
            ]))]
        );
        Ok(())
    }

    #[test]
    fn decodes_flatc_skeleton_update_without_fingers_and_toes() -> Result<(), DecodeError> {
        let messages = decode(SKELETON_UPDATE)?;
        assert_eq!(
            messages,
            [Message::SkeletonUpdate(Box::new(fixture_skeleton()))]
        );
        Ok(())
    }

    #[test]
    fn decodes_flatc_driver_settings() -> Result<(), DecodeError> {
        assert_eq!(
            decode(DRIVER_SETTINGS_OFF)?,
            [Message::DriverSettingsResponse {
                reply_to: Some(1),
                enabled: false,
            }]
        );
        assert_eq!(
            decode(DRIVER_SETTINGS_ON)?,
            [Message::DriverSettingsResponse {
                reply_to: Some(1),
                enabled: true,
            }]
        );
        Ok(())
    }

    #[test]
    fn fake_server_messages_decode_as_flatc_ones() -> Result<(), DecodeError> {
        let pairs: [(Vec<u8>, &[u8]); 8] = [
            (server::handshake_available(), HANDSHAKE_AVAILABLE),
            (
                server::handshake_response(Some(1), server::ACCEPTED),
                HANDSHAKE_ACCEPTED,
            ),
            (
                server::handshake_response(None, server::REJECTED_DISABLED),
                HANDSHAKE_DISABLED,
            ),
            (
                server::add_tracker_response(Some(3), server::ADD_TRACKER_ALREADY_EXISTS, 7),
                ADD_TRACKER_EXISTS,
            ),
            (
                server::bone_routing_settings_response(
                    Some(2),
                    &[
                        (3, &[server::DRIVER, 2]),
                        (14, &[2]),
                        (15, &[server::DRIVER]),
                        (16, &[2]),
                        (7, &[server::DRIVER]),
                        (18, &[]),
                        (52, &[server::DRIVER, server::VRC_OSC]),
                        (13, &[server::VRC_OSC, server::DRIVER]),
                    ],
                ),
                BONE_ROUTING,
            ),
            (
                server::skeleton_update(&[
                    (7, fixture_skeleton().get(BodyPart::Hip).expect("hip")),
                    (
                        12,
                        fixture_skeleton().get(BodyPart::LeftFoot).expect("foot"),
                    ),
                ]),
                SKELETON_UPDATE,
            ),
            (
                server::driver_settings_response(Some(1), false),
                DRIVER_SETTINGS_OFF,
            ),
            (
                server::driver_settings_response(Some(1), true),
                DRIVER_SETTINGS_ON,
            ),
        ];
        for (fake, flatc) in pairs {
            assert_eq!(decode(&fake)?, decode(flatc)?);
        }
        Ok(())
    }

    /// The field ids each request is written with, from the schema.
    #[test]
    fn requests_use_the_schemas_field_ids() -> Result<(), DecodeError> {
        let buf = handshake_request(5);
        let root = Table::root(&buf)?;
        assert_eq!(root.tables(0)?.count(), 0, "no data feed messages");
        assert_eq!(root.tables(1)?.count(), 0, "no RPC messages");
        let header = root.tables(2)?.next().expect("a driver message")?;
        assert_eq!(header.u32(0)?, Some(5), "tx_id");
        assert_eq!(header.u32(1)?, None, "reply_to");
        let (kind, request) = header.union(2)?.expect("a message");
        assert_eq!(kind, 2, "HandshakeRequest");
        assert_eq!(request.string(0)?, Some("KestrelVR"), "driver_name");
        let mask = request.table(1)?.expect("bone_mask");
        let set: Vec<u16> = (0..8)
            .filter(|&id| mask.bool(id).unwrap_or(false))
            .collect();
        assert_eq!(set, [0, 3, 5], "body_part, orientation, tail_position");

        let buf = add_tracker_request(6, FedDevice::LeftController);
        let header = Table::root(&buf)?.tables(2)?.next().expect("a message")?;
        let (kind, request) = header.union(2)?.expect("a message");
        assert_eq!(kind, 4, "AddTrackerRequest");
        assert_eq!(request.string(0)?, Some("KestrelVR Left Controller"));
        assert_eq!(request.string(1)?, Some("KestrelVR Left Controller"));
        assert_eq!(request.string(2)?, Some("KestrelVR"));
        assert_eq!(request.u8(3)?, Some(18), "LEFT_HAND");

        let pose = Pose {
            orientation: quat(0.0, 0.0, 0.5, 0.75),
            position: vec3(0.25, 1.5, -0.5),
        };
        let buf = update_tracker_position(9, pose);
        let header = Table::root(&buf)?.tables(2)?.next().expect("a message")?;
        assert_eq!(header.u32(0)?, None, "a notification has no tx_id");
        let (kind, update) = header.union(2)?.expect("a message");
        assert_eq!(kind, 8, "UpdateTrackerPosition");
        assert_eq!(update.u16(0)?, Some(9));
        assert_eq!(update.quat(1)?, Some(pose.orientation));
        assert_eq!(update.vec3(2)?, Some(pose.position));
        assert_eq!((update.vec3(3)?, update.vec3(4)?), (None, None));

        let buf = update_tracker_status(9, TrackerStatus::Ok);
        let header = Table::root(&buf)?.tables(2)?.next().expect("a message")?;
        let (kind, update) = header.union(2)?.expect("a message");
        assert_eq!(kind, 6, "UpdateTrackerStatus");
        assert_eq!((update.u16(0)?, update.u8(1)?), (Some(9), Some(2)));

        for (buf, tx_id, kind) in [
            (bone_routing_settings_request(7), 7, 111),
            (driver_settings_request(8), 8, 114),
        ] {
            let header = Table::root(&buf)?
                .tables(1)?
                .next()
                .expect("an RPC message")?;
            assert_eq!(header.u32(0)?, Some(tx_id), "tx_id");
            assert_eq!(header.union(2)?.map(|(kind, _)| kind), Some(kind));
        }
        Ok(())
    }

    #[test]
    fn requests_decode_as_sent() -> Result<(), DecodeError> {
        use server::Request;
        assert_eq!(
            server::decode_requests(&handshake_request(1))?,
            [Request::Handshake {
                tx_id: Some(1),
                driver_name: DRIVER_NAME.into(),
                bone_mask: vec![0, 3, 5],
            }]
        );
        assert_eq!(
            server::decode_requests(&add_tracker_request(2, FedDevice::Head))?,
            [Request::AddTracker {
                tx_id: Some(2),
                hardware_identifier: "KestrelVR HMD".into(),
                display_name: Some("KestrelVR HMD".into()),
                manufacturer: Some("KestrelVR".into()),
                body_part: 1,
            }]
        );
        assert_eq!(
            server::decode_requests(&update_tracker_status(3, TrackerStatus::Disconnected))?,
            [Request::TrackerStatus {
                tracker_id: 3,
                status: 1,
            }]
        );
        Ok(())
    }

    #[test]
    fn fast_tracker_encoders_are_bit_exact_with_table_builder() {
        for (id, pose) in [
            (
                0u16,
                Pose {
                    orientation: quat(0.0, 0.0, 0.0, 1.0),
                    position: vec3(0.0, 0.0, 0.0),
                },
            ),
            (
                7,
                Pose {
                    orientation: quat(0.1, -0.2, 0.3, 0.927_361_85),
                    position: vec3(-1.25, 1.75, 0.5),
                },
            ),
            (
                u16::MAX,
                Pose {
                    orientation: quat(-0.5, 0.5, -0.5, 0.5),
                    position: vec3(12.345, -6.789, 0.125),
                },
            ),
        ] {
            let expected_pos = driver(
                None,
                driver_message::UPDATE_TRACKER_POSITION,
                TableValue::new()
                    .with(0, Value::U16(id))
                    .with(1, Value::quat(pose.orientation))
                    .with(2, Value::vec3(pose.position)),
            );
            assert_eq!(
                encode_update_tracker_position(id, pose).as_slice(),
                expected_pos
            );
            assert_eq!(update_tracker_position(id, pose), expected_pos);

            for status in [TrackerStatus::Disconnected, TrackerStatus::Ok] {
                let expected_status = driver(
                    None,
                    driver_message::UPDATE_TRACKER_STATUS,
                    TableValue::new()
                        .with(0, Value::U16(id))
                        .with(1, Value::U8(status as u8)),
                );
                assert_eq!(
                    encode_update_tracker_status(id, status).as_slice(),
                    expected_status
                );
                assert_eq!(update_tracker_status(id, status), expected_status);
            }
        }
    }

    #[test]
    fn requests_fit_rewrite_frames() {
        let pose = Pose {
            orientation: quat(0.0, 0.0, 0.0, 1.0),
            position: vec3(0.0, 1.7, 0.0),
        };
        for request in [
            handshake_request(u32::MAX),
            add_tracker_request(u32::MAX, FedDevice::RightController),
            update_tracker_position(u16::MAX, pose),
        ] {
            assert!(request.len() + 4 <= REWRITE_SEND_LIMIT);
        }
    }

    #[test]
    fn a_handshake_offer_means_the_driver_setting_is_on() -> io::Result<()> {
        let data = framed(&[HANDSHAKE_AVAILABLE]);
        let mut frames = FrameReader::new(&data[..], RECEIVE_LIMIT);
        let setting = await_driver_setting(
            &mut frames,
            |_| panic!("asked although offered a handshake"),
            1,
            (Duration::ZERO, Duration::ZERO),
            || false,
        )?;
        assert_eq!(setting, Some(DriverSetting::On));
        Ok(())
    }

    #[test]
    fn an_answer_that_the_setting_is_on_waits_for_the_offer() -> io::Result<()> {
        let unasked = server::rpc(None, server::RESETS_SETTINGS_RESPONSE, TableValue::new());
        let data = framed(&[&unasked, DRIVER_SETTINGS_ON, HANDSHAKE_AVAILABLE]);
        let mut frames = FrameReader::new(&data[..], RECEIVE_LIMIT);
        let mut asked = 0;
        let setting = await_driver_setting(
            &mut frames,
            |request| {
                assert_eq!(request, driver_settings_request(1));
                asked += 1;
                Ok(())
            },
            1,
            (Duration::ZERO, Duration::from_secs(60)),
            || false,
        )?;
        assert_eq!(setting, Some(DriverSetting::On));
        assert_eq!(asked, 1);
        Ok(())
    }

    fn framed(frames: &[&[u8]]) -> Vec<u8> {
        let mut data = Vec::new();
        for frame in frames {
            write_frame(&mut data, frame, RECEIVE_LIMIT).expect("under the limit");
        }
        data
    }
}
