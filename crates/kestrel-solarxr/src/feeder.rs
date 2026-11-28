//! Poses fed to server 21 on `SlimeVRInput`, as the protobuf
//! `messages.ProtobufMessage` that SlimeVR's SteamVR driver sends
//! (`ProtobufMessages.proto` in SlimeVR-OpenVR-Driver, and
//! `ProtobufMessages.java` in SlimeVR-Server v21.1.0).

use crate::{FedDevice, Pose};

/// `ProtobufMessage` oneof fields.
mod message {
    pub const POSITION: u32 = 1;
    pub const TRACKER_ADDED: u32 = 3;
    pub const TRACKER_STATUS: u32 = 4;
}

const VARINT: u32 = 0;
const LEN: u32 = 2;
const FIXED32: u32 = 5;

/// `Position.DataSource.FULL`: orientation and position from a tracking
/// system.
const DATA_SOURCE_FULL: u32 = 3;

/// `TrackerStatus.Status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Disconnected = 0,
    Ok = 1,
}

#[derive(Default)]
struct Message(Vec<u8>);

impl Message {
    fn varint(&mut self, mut value: u32) {
        while value >= 0x80 {
            self.0.push(value.to_le_bytes()[0] | 0x80);
            value >>= 7;
        }
        self.0.push(value.to_le_bytes()[0]);
    }

    fn key(&mut self, field: u32, wire_type: u32) {
        self.varint(field << 3 | wire_type);
    }

    fn uint(&mut self, field: u32, value: u32) {
        self.key(field, VARINT);
        self.varint(value);
    }

    fn float(&mut self, field: u32, value: f32) {
        self.key(field, FIXED32);
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn bytes(&mut self, field: u32, value: &[u8]) {
        self.key(field, LEN);
        self.varint(u32::try_from(value.len()).expect("fields stay under 4 GiB"));
        self.0.extend_from_slice(value);
    }

    /// Wraps the message as field `field` of a `ProtobufMessage`.
    fn wrap(self, field: u32) -> Vec<u8> {
        let mut outer = Self::default();
        outer.bytes(field, &self.0);
        outer.0
    }
}

/// The id the feeder gives `device` in its messages.
pub fn tracker_id(device: FedDevice) -> u32 {
    device as u32
}

/// `TrackerRole` from SolarXR's `datatypes.fbs`, which `TrackerAdded` uses.
fn role(device: FedDevice) -> u32 {
    match device {
        FedDevice::Head => 19,
        FedDevice::LeftController => 13,
        FedDevice::RightController => 14,
    }
}

/// Server 21 keeps a fed tracker's settings in `vrconfig.yml` under its serial.
/// These are the serials Monado's SolarXR driver sends for the session's
/// devices (`server/monado/hmd.cpp` and `controller.cpp`), so both keep the
/// same entries.
fn serial(device: FedDevice) -> &'static str {
    match device {
        FedDevice::Head => "KestrelVR HMD",
        FedDevice::LeftController => "KestrelVR Left Controller",
        FedDevice::RightController => "KestrelVR Right Controller",
    }
}

/// `TrackerAdded { tracker_id, tracker_serial, tracker_name, tracker_role,
/// manufacturer }`.
pub fn tracker_added(device: FedDevice) -> Vec<u8> {
    let mut added = Message::default();
    added.uint(1, tracker_id(device));
    added.bytes(2, serial(device).as_bytes());
    added.bytes(3, serial(device).as_bytes());
    added.uint(4, role(device));
    added.bytes(5, b"KestrelVR");
    added.wrap(message::TRACKER_ADDED)
}

/// `Position { tracker_id, x, y, z, qx, qy, qz, qw, data_source }`.
pub fn position(device: FedDevice, pose: Pose) -> Vec<u8> {
    let mut position = Message::default();
    position.uint(1, tracker_id(device));
    let p = pose.position;
    for (field, value) in [(2, p.x), (3, p.y), (4, p.z)] {
        position.float(field, value);
    }
    let q = pose.orientation;
    for (field, value) in [(5, q.x), (6, q.y), (7, q.z), (8, q.w)] {
        position.float(field, value);
    }
    position.uint(9, DATA_SOURCE_FULL);
    position.wrap(message::POSITION)
}

/// `TrackerStatus { tracker_id, status }`.
pub fn tracker_status(device: FedDevice, status: Status) -> Vec<u8> {
    let mut message = Message::default();
    message.uint(1, tracker_id(device));
    message.uint(2, status as u32);
    message.wrap(message::TRACKER_STATUS)
}

/// The server side of the feeder protocol, for the fake server in the tests.
#[cfg(test)]
pub mod server {
    use crate::{Quat, Vec3};

    /// A message the fake server received on `SlimeVRInput`.
    #[derive(Debug, Clone, PartialEq)]
    pub enum Received {
        TrackerAdded {
            id: u32,
            serial: String,
            role: u32,
        },
        Position {
            id: u32,
            position: Vec3,
            orientation: Quat,
        },
        Status {
            id: u32,
            status: u32,
        },
    }

    struct Fields<'a>(&'a [u8]);

    enum Field<'a> {
        Varint(u32),
        Fixed32(f32),
        Bytes(&'a [u8]),
    }

    impl Fields<'_> {
        fn varint(&mut self) -> u32 {
            let mut value = 0;
            for shift in (0..35).step_by(7) {
                let (&byte, rest) = self.0.split_first().expect("varint in bounds");
                self.0 = rest;
                value |= u32::from(byte & 0x7f) << shift;
                if byte < 0x80 {
                    break;
                }
            }
            value
        }
    }

    impl<'a> Iterator for Fields<'a> {
        type Item = (u32, Field<'a>);

        fn next(&mut self) -> Option<Self::Item> {
            if self.0.is_empty() {
                return None;
            }
            let key = self.varint();
            let field = match key & 7 {
                super::VARINT => Field::Varint(self.varint()),
                super::FIXED32 => {
                    let (value, rest) = self.0.split_first_chunk::<4>().expect("fixed32 in bounds");
                    self.0 = rest;
                    Field::Fixed32(f32::from_le_bytes(*value))
                }
                super::LEN => {
                    let len = self.varint() as usize;
                    let (value, rest) = self.0.split_at(len);
                    self.0 = rest;
                    Field::Bytes(value)
                }
                wire_type => panic!("unexpected wire type {wire_type}"),
            };
            Some((key >> 3, field))
        }
    }

    pub fn decode(buf: &[u8]) -> Received {
        let Some((kind, Field::Bytes(body))) = Fields(buf).next() else {
            panic!("a ProtobufMessage holds one message");
        };
        let (mut id, mut serial, mut role, mut status) = (0, String::new(), 0, 0);
        let (mut p, mut q) = ([0.0; 3], [0.0; 4]);
        for (field, value) in Fields(body) {
            match (kind, field, value) {
                (_, 1, Field::Varint(v)) => id = v,
                (super::message::TRACKER_ADDED, 2, Field::Bytes(v)) => {
                    serial = String::from_utf8(v.to_vec()).expect("UTF-8 serial");
                }
                (super::message::TRACKER_ADDED, 4, Field::Varint(v)) => role = v,
                (super::message::TRACKER_STATUS, 2, Field::Varint(v)) => status = v,
                (super::message::POSITION, field @ 2..=4, Field::Fixed32(v)) => {
                    p[field as usize - 2] = v;
                }
                (super::message::POSITION, field @ 5..=8, Field::Fixed32(v)) => {
                    q[field as usize - 5] = v;
                }
                _ => {}
            }
        }
        match kind {
            super::message::TRACKER_ADDED => Received::TrackerAdded { id, serial, role },
            super::message::POSITION => Received::Position {
                id,
                position: Vec3 {
                    x: p[0],
                    y: p[1],
                    z: p[2],
                },
                orientation: Quat {
                    x: q[0],
                    y: q[1],
                    z: q[2],
                    w: q[3],
                },
            },
            super::message::TRACKER_STATUS => Received::Status { id, status },
            other => panic!("unexpected ProtobufMessage field {other}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::server::{Received, decode};
    use super::*;
    use crate::{Quat, Vec3};

    #[test]
    fn varints_use_seven_bits_per_byte() {
        let mut message = Message::default();
        message.varint(300);
        assert_eq!(message.0, [0xac, 0x02]);
    }

    #[test]
    fn tracker_added_matches_monado_layout() {
        // ProtobufMessage { tracker_added (3): TrackerAdded { tracker_id (1): 0,
        // tracker_serial (2), .. } }
        let bytes = tracker_added(FedDevice::Head);
        assert_eq!(bytes[0], 3 << 3 | 2);
        assert_eq!(&bytes[2..4], [1 << 3, 0]);
        assert_eq!(
            decode(&bytes),
            Received::TrackerAdded {
                id: 0,
                serial: "KestrelVR HMD".into(),
                role: 19,
            }
        );
    }

    #[test]
    fn position_carries_pose() {
        let pose = Pose {
            orientation: Quat {
                x: 0.0,
                y: 0.5,
                z: 0.0,
                w: 0.75,
            },
            position: Vec3 {
                x: 0.25,
                y: 1.5,
                z: -1.0,
            },
        };
        assert_eq!(
            decode(&position(FedDevice::RightController, pose)),
            Received::Position {
                id: 2,
                position: pose.position,
                orientation: pose.orientation,
            }
        );
    }

    #[test]
    fn status_carries_value() {
        assert_eq!(
            decode(&tracker_status(FedDevice::LeftController, Status::Ok)),
            Received::Status { id: 1, status: 1 }
        );
    }
}
