//! Schema 21: the SolarXR messages server 21 speaks, from SolarXR-Protocol
//! `00c38a6`, the submodule commit SlimeVR-Server v21.1.0 builds with. Field
//! ids are the field's position in its table, counting a union as two
//! fields, its type and then its value.

use crate::flatbuf::{DecodeError, Table, TableValue, Value};
use crate::{BodyPart, Bone, Quat, SteamVrTrackers, TrackerId, Vec3};

/// `DataFeedMessage` union members.
mod data_feed_message {
    pub const POLL_DATA_FEED: u8 = 1;
    pub const START_DATA_FEED: u8 = 2;
    pub const DATA_FEED_UPDATE: u8 = 3;
}

/// `RpcMessage` union members.
mod rpc_message {
    pub const SETTINGS_REQUEST: u8 = 6;
    pub const SETTINGS_RESPONSE: u8 = 7;
}

/// `TrackerDataMask` fields.
mod tracker_data_mask {
    pub const INFO: u16 = 0;
    pub const ROTATION: u16 = 2;
    pub const POSITION: u16 = 3;
    pub const RAW_ANGULAR_VELOCITY: u16 = 4;
}

/// `MessageBundle { data_feed_msgs, rpc_msgs, pub_sub_msgs }`.
fn bundle(data_feed: Vec<TableValue>, rpc: Vec<TableValue>) -> Vec<u8> {
    let mut bundle = TableValue::new();
    if !data_feed.is_empty() {
        bundle = bundle.with(0, Value::Tables(data_feed));
    }
    if !rpc.is_empty() {
        bundle = bundle.with(1, Value::Tables(rpc));
    }
    bundle.finish()
}

/// `DataFeedMessageHeader { message: DataFeedMessage }`.
fn data_feed_header(kind: u8, message: TableValue) -> TableValue {
    TableValue::new().with_union(0, kind, message)
}

/// `RpcMessageHeader { tx_id, message: RpcMessage }`.
fn rpc_header(kind: u8, message: TableValue) -> TableValue {
    TableValue::new().with_union(1, kind, message)
}

/// `DataFeedConfig { minimum_time_since_last, data_mask,
/// synthetic_trackers_mask, bone_mask, .. }`, for synthetic trackers only.
fn data_feed_config(
    minimum_time_since_last_ms: u16,
    tracker_fields: &[u16],
    bones: bool,
) -> TableValue {
    let mask = tracker_fields
        .iter()
        .fold(TableValue::new(), |mask, &field| {
            mask.with(field, Value::Bool(true))
        });
    TableValue::new()
        .with(0, Value::U16(minimum_time_since_last_ms))
        .with(2, Value::Table(mask))
        .with(3, Value::Bool(bones))
}

/// Starts a feed of the synthetic trackers' poses and the skeleton's bones,
/// at most one update per `minimum_time_since_last_ms`. Server 21 builds a
/// broken bundle for a connection with more than one feed
/// (`DataFeedHandler.sendDataFeedUpdate`), so a client starts exactly one.
pub fn start_data_feed(minimum_time_since_last_ms: u16) -> Vec<u8> {
    let config = data_feed_config(
        minimum_time_since_last_ms,
        &[
            tracker_data_mask::ROTATION,
            tracker_data_mask::POSITION,
            tracker_data_mask::RAW_ANGULAR_VELOCITY,
        ],
        true,
    );
    let start = TableValue::new().with(0, Value::Tables(vec![config]));
    bundle(
        vec![data_feed_header(data_feed_message::START_DATA_FEED, start)],
        Vec::new(),
    )
}

/// Asks once for the synthetic trackers' names and body parts, which the
/// pose feed leaves out, and for the SteamVR tracker toggles.
pub fn poll_info_and_settings() -> Vec<u8> {
    let poll = TableValue::new().with(
        0,
        Value::Table(data_feed_config(0, &[tracker_data_mask::INFO], false)),
    );
    bundle(
        vec![data_feed_header(data_feed_message::POLL_DATA_FEED, poll)],
        vec![rpc_header(rpc_message::SETTINGS_REQUEST, TableValue::new())],
    )
}

/// A synthetic tracker in a `DataFeedUpdate`, with the fields it carried.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackerUpdate {
    pub id: TrackerId,
    pub info: Option<TrackerInfo>,
    pub rotation: Option<Quat>,
    pub position: Option<Vec3>,
    pub angular_velocity: Option<Vec3>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerInfo {
    pub body_part: Option<BodyPart>,
    pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DataFeedUpdate {
    pub trackers: Vec<TrackerUpdate>,
    pub bones: Vec<Bone>,
}

/// What a server 21 bundle carried that the client uses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Bundle {
    pub updates: Vec<DataFeedUpdate>,
    pub settings: Option<SteamVrTrackers>,
}

/// Decodes a bundle from server 21.
///
/// # Errors
///
/// Fails if the bundle does not follow the FlatBuffers format.
pub fn decode(buf: &[u8]) -> Result<Bundle, DecodeError> {
    let root = Table::root(buf)?;
    let mut bundle = Bundle::default();
    for header in root.tables(0)? {
        if let Some((data_feed_message::DATA_FEED_UPDATE, update)) = header?.union(0)? {
            bundle.updates.push(data_feed_update(update)?);
        }
    }
    for header in root.tables(1)? {
        if let Some((rpc_message::SETTINGS_RESPONSE, response)) = header?.union(1)?
            && let Some(toggles) = response.table(0)?
        {
            bundle.settings = Some(steam_vr_trackers(toggles)?);
        }
    }
    Ok(bundle)
}

/// `DataFeedUpdate { devices, synthetic_trackers, bones, .. }`.
fn data_feed_update(update: Table<'_>) -> Result<DataFeedUpdate, DecodeError> {
    Ok(DataFeedUpdate {
        trackers: update
            .tables(1)?
            .map(|tracker| tracker.and_then(tracker_update))
            .collect::<Result<_, _>>()?,
        bones: update
            .tables(2)?
            .filter_map(|bone| bone.and_then(self::bone).transpose())
            .collect::<Result<_, _>>()?,
    })
}

fn quat(table: Table<'_>, id: u16) -> Result<Option<Quat>, DecodeError> {
    Ok(table
        .f32_struct(id)?
        .map(|[x, y, z, w]| Quat { x, y, z, w }))
}

fn vec3(table: Table<'_>, id: u16) -> Result<Option<Vec3>, DecodeError> {
    Ok(table.f32_struct(id)?.map(|[x, y, z]| Vec3 { x, y, z }))
}

/// `TrackerData { tracker_id, info, status, rotation, position,
/// raw_angular_velocity, .. }`.
fn tracker_update(tracker: Table<'_>) -> Result<TrackerUpdate, DecodeError> {
    // TrackerId { device_id: DeviceId, tracker_num }. Synthetic trackers have
    // no device.
    let id = tracker.table(0)?;
    let id = TrackerId {
        device: id.map(|id| id.u8(0)).transpose()?.flatten(),
        tracker: id.map(|id| id.u8(1)).transpose()?.flatten().unwrap_or(0),
    };
    // TrackerInfo { imu_type, body_part, .., display_name (7), .. }
    let info = tracker
        .table(1)?
        .map(|info| -> Result<_, DecodeError> {
            Ok(TrackerInfo {
                body_part: info.u8(1)?.and_then(BodyPart::from_v21),
                name: info.string(7)?.unwrap_or_default().to_owned(),
            })
        })
        .transpose()?;
    Ok(TrackerUpdate {
        id,
        info,
        rotation: quat(tracker, 3)?,
        position: vec3(tracker, 4)?,
        angular_velocity: vec3(tracker, 5)?,
    })
}

/// `Bone { body_part, rotation_g, bone_length, head_position_g }`. A bone
/// without a known body part or a pose is skipped.
fn bone(bone: Table<'_>) -> Result<Option<Bone>, DecodeError> {
    let Some(body_part) = bone.u8(0)?.and_then(BodyPart::from_v21) else {
        return Ok(None);
    };
    let (Some(rotation), Some(head_position)) = (quat(bone, 1)?, vec3(bone, 3)?) else {
        return Ok(None);
    };
    Ok(Some(Bone {
        body_part,
        rotation,
        length: bone.f32(2)?.unwrap_or(0.0),
        head_position,
    }))
}

/// `SteamVRTrackersSetting`. Fields 2 to 5 are the deprecated paired toggles
/// and 6 is `automaticTrackerToggle`.
fn steam_vr_trackers(toggles: Table<'_>) -> Result<SteamVrTrackers, DecodeError> {
    Ok(SteamVrTrackers {
        waist: toggles.bool(0)?,
        chest: toggles.bool(1)?,
        left_foot: toggles.bool(7)?,
        right_foot: toggles.bool(8)?,
        left_knee: toggles.bool(9)?,
        right_knee: toggles.bool(10)?,
        left_elbow: toggles.bool(11)?,
        right_elbow: toggles.bool(12)?,
        left_hand: toggles.bool(13)?,
        right_hand: toggles.bool(14)?,
    })
}

/// The server side of schema 21, for the fake server in the tests.
#[cfg(test)]
pub mod server {
    use super::{
        TrackerUpdate, bundle, data_feed_header, data_feed_message, rpc_header, rpc_message,
    };
    use crate::flatbuf::{DecodeError, Table, TableValue, Value};
    use crate::{BodyPart, Bone, SteamVrTrackers};

    /// What a client asked for in a bundle.
    #[derive(Debug, Default, PartialEq, Eq)]
    pub struct Requests {
        /// Each `StartDataFeed` config's `minimum_time_since_last` and
        /// `bone_mask`.
        pub started: Vec<(u16, bool)>,
        pub polled_info: bool,
        pub settings: bool,
    }

    pub fn decode_requests(buf: &[u8]) -> Result<Requests, DecodeError> {
        let root = Table::root(buf)?;
        let mut requests = Requests::default();
        for header in root.tables(0)? {
            match header?.union(0)? {
                Some((data_feed_message::START_DATA_FEED, start)) => {
                    for config in start.tables(0)? {
                        let config = config?;
                        requests
                            .started
                            .push((config.u16(0)?.unwrap_or(0), config.bool(3)?));
                    }
                }
                Some((data_feed_message::POLL_DATA_FEED, poll)) => {
                    requests.polled_info = poll
                        .table(0)?
                        .and_then(|config| config.table(2).transpose())
                        .transpose()?
                        .map(|mask| mask.bool(0))
                        .transpose()?
                        .unwrap_or(false);
                }
                _ => {}
            }
        }
        for header in root.tables(1)? {
            if let Some((rpc_message::SETTINGS_REQUEST, _)) = header?.union(1)? {
                requests.settings = true;
            }
        }
        Ok(requests)
    }

    fn body_part_v21(part: BodyPart) -> u8 {
        (0..=u8::MAX)
            .find(|&value| BodyPart::from_v21(value) == Some(part))
            .expect("every body part has a schema 21 value")
    }

    fn f32s(values: &[f32]) -> Value {
        Value::F32Struct(values.to_vec())
    }

    pub fn data_feed_update(trackers: &[TrackerUpdate], bones: &[Bone]) -> Vec<u8> {
        let trackers = trackers
            .iter()
            .map(|tracker| {
                let mut id = TableValue::new().with(1, Value::U8(tracker.id.tracker));
                if let Some(device) = tracker.id.device {
                    id = id.with(0, Value::U8(device));
                }
                let mut table = TableValue::new().with(0, Value::Table(id));
                if let Some(info) = &tracker.info {
                    let mut info_table =
                        TableValue::new().with(7, Value::String(info.name.clone()));
                    if let Some(part) = info.body_part {
                        info_table = info_table.with(1, Value::U8(body_part_v21(part)));
                    }
                    table = table.with(1, Value::Table(info_table));
                }
                if let Some(q) = tracker.rotation {
                    table = table.with(3, f32s(&[q.x, q.y, q.z, q.w]));
                }
                if let Some(p) = tracker.position {
                    table = table.with(4, f32s(&[p.x, p.y, p.z]));
                }
                if let Some(v) = tracker.angular_velocity {
                    table = table.with(5, f32s(&[v.x, v.y, v.z]));
                }
                table
            })
            .collect();
        let bones = bones
            .iter()
            .map(|bone| {
                let (q, p) = (bone.rotation, bone.head_position);
                TableValue::new()
                    .with(0, Value::U8(body_part_v21(bone.body_part)))
                    .with(1, f32s(&[q.x, q.y, q.z, q.w]))
                    .with(2, Value::F32(bone.length))
                    .with(3, f32s(&[p.x, p.y, p.z]))
            })
            .collect();
        let update = TableValue::new()
            .with(1, Value::Tables(trackers))
            .with(2, Value::Tables(bones));
        bundle(
            vec![data_feed_header(
                data_feed_message::DATA_FEED_UPDATE,
                update,
            )],
            Vec::new(),
        )
    }

    pub fn settings_response(toggles: SteamVrTrackers) -> Vec<u8> {
        let fields = [
            (0, toggles.waist),
            (1, toggles.chest),
            (7, toggles.left_foot),
            (8, toggles.right_foot),
            (9, toggles.left_knee),
            (10, toggles.right_knee),
            (11, toggles.left_elbow),
            (12, toggles.right_elbow),
            (13, toggles.left_hand),
            (14, toggles.right_hand),
        ];
        let toggles = fields
            .into_iter()
            .fold(TableValue::new(), |table, (id, on)| {
                table.with(id, Value::Bool(on))
            });
        let response = TableValue::new().with(0, Value::Table(toggles));
        bundle(
            Vec::new(),
            vec![rpc_header(rpc_message::SETTINGS_RESPONSE, response)],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made with `flatc -b` from the JSON next to it, against SolarXR-Protocol
    /// `00c38a6`, so they check the field ids against the real schema
    /// (`fixtures/README.md`).
    const DATA_FEED_UPDATE: &[u8] = include_bytes!("../fixtures/v21/data_feed_update.bin");
    const SETTINGS_RESPONSE: &[u8] = include_bytes!("../fixtures/v21/settings_response.bin");

    #[test]
    fn decodes_flatc_data_feed_update() -> Result<(), DecodeError> {
        let bundle = decode(DATA_FEED_UPDATE)?;
        assert_eq!(bundle.settings, None);
        let [update] = &bundle.updates[..] else {
            panic!("one update, got {}", bundle.updates.len());
        };
        assert_eq!(
            update.trackers,
            [
                TrackerUpdate {
                    id: TrackerId {
                        device: None,
                        tracker: 3,
                    },
                    info: Some(TrackerInfo {
                        body_part: Some(BodyPart::LeftUpperLeg),
                        name: "Computed left knee".into(),
                    }),
                    rotation: Some(Quat {
                        x: 0.0,
                        y: 0.5,
                        z: 0.0,
                        w: 0.75,
                    }),
                    position: Some(Vec3 {
                        x: 0.25,
                        y: 0.5,
                        z: -0.125,
                    }),
                    angular_velocity: None,
                },
                TrackerUpdate {
                    id: TrackerId {
                        device: Some(2),
                        tracker: 0,
                    },
                    info: None,
                    rotation: Some(Quat {
                        x: 0.0,
                        y: 0.0,
                        z: 0.0,
                        w: 1.0,
                    }),
                    position: None,
                    angular_velocity: Some(Vec3 {
                        x: 1.0,
                        y: 2.0,
                        z: 3.0,
                    }),
                },
            ]
        );
        assert_eq!(
            update.bones,
            [Bone {
                body_part: BodyPart::Hip,
                rotation: Quat {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                length: 0.25,
                head_position: Vec3 {
                    x: 0.0,
                    y: 1.0,
                    z: 0.0,
                },
            }]
        );
        Ok(())
    }

    #[test]
    fn decodes_flatc_settings_response() -> Result<(), DecodeError> {
        let bundle = decode(SETTINGS_RESPONSE)?;
        assert_eq!(bundle.updates, []);
        assert_eq!(
            bundle.settings,
            Some(SteamVrTrackers {
                waist: true,
                chest: true,
                left_knee: true,
                right_foot: true,
                right_hand: true,
                ..SteamVrTrackers::default()
            })
        );
        Ok(())
    }

    #[test]
    fn requests_fit_server21_frames() {
        for request in [start_data_feed(1), poll_info_and_settings()] {
            assert!(request.len() + 4 <= crate::frame::SERVER21_SEND_LIMIT);
        }
    }

    #[test]
    fn requests_decode_as_sent() -> Result<(), DecodeError> {
        assert_eq!(
            server::decode_requests(&start_data_feed(5))?,
            server::Requests {
                started: vec![(5, true)],
                ..server::Requests::default()
            }
        );
        assert_eq!(
            server::decode_requests(&poll_info_and_settings())?,
            server::Requests {
                polled_info: true,
                settings: true,
                ..server::Requests::default()
            }
        );
        Ok(())
    }

    #[test]
    fn fake_server_messages_decode() -> Result<(), DecodeError> {
        let update = decode(DATA_FEED_UPDATE)?.updates.remove(0);
        let encoded = server::data_feed_update(&update.trackers, &update.bones);
        assert_eq!(decode(&encoded)?.updates, [update]);
        let toggles = decode(SETTINGS_RESPONSE)?.settings;
        let encoded = server::settings_response(toggles.unwrap_or_default());
        assert_eq!(decode(&encoded)?.settings, toggles);
        Ok(())
    }
}
