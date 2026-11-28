//! A SolarXR client for SlimeVR full-body trackers
//! ([docs/slimevr.md](../../../docs/slimevr.md)).
//!
//! [`Client`] runs on its own thread. It finds the SlimeVR server's socket,
//! starts a feed of the trackers SlimeVR computes from its skeleton and the
//! skeleton's bones, sends SlimeVR the headset and controller poses given to
//! [`Client::feed`], and reconnects whenever the server goes away.
//! [`Client::snapshot`] returns the latest state.
//!
//! It speaks to SlimeVR-Server v21 ("server 21"). The rewrite's schema is not
//! supported yet, and a rewrite server shows as [`Status::UnsupportedServer`].

mod client;
mod feeder;
mod flatbuf;
pub mod frame;
pub mod socket;
mod v21;

pub use client::{Client, Config, Snapshot, Status};
pub use flatbuf::DecodeError;

/// A rotation as a unit quaternion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quat {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub w: f32,
}

/// A position in meters, or an angular velocity in radians per second.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub orientation: Quat,
    pub position: Vec3,
}

/// A body part a tracker or bone belongs to. Finger bones are left out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BodyPart {
    Head,
    Neck,
    UpperChest,
    Chest,
    Waist,
    Hip,
    LeftHip,
    RightHip,
    LeftUpperLeg,
    RightUpperLeg,
    LeftLowerLeg,
    RightLowerLeg,
    LeftFoot,
    RightFoot,
    LeftShoulder,
    RightShoulder,
    LeftUpperArm,
    RightUpperArm,
    LeftLowerArm,
    RightLowerArm,
    LeftHand,
    RightHand,
}

impl BodyPart {
    /// From schema 21's `BodyPart` (`datatypes/datatypes.fbs`).
    #[must_use]
    pub fn from_v21(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Head,
            2 => Self::Neck,
            3 => Self::Chest,
            4 => Self::Waist,
            5 => Self::Hip,
            6 => Self::LeftUpperLeg,
            7 => Self::RightUpperLeg,
            8 => Self::LeftLowerLeg,
            9 => Self::RightLowerLeg,
            10 => Self::LeftFoot,
            11 => Self::RightFoot,
            14 => Self::LeftLowerArm,
            15 => Self::RightLowerArm,
            16 => Self::LeftUpperArm,
            17 => Self::RightUpperArm,
            18 => Self::LeftHand,
            19 => Self::RightHand,
            20 => Self::LeftShoulder,
            21 => Self::RightShoulder,
            22 => Self::UpperChest,
            23 => Self::LeftHip,
            24 => Self::RightHip,
            _ => return None,
        })
    }
}

/// A tracker SlimeVR computes from its skeleton, such as "Computed left knee".
#[derive(Debug, Clone, PartialEq)]
pub struct Tracker {
    /// The tracker's number in the server's data feed.
    pub id: u8,
    /// `None` until the server has named the tracker, or when its body part is
    /// one this crate does not know.
    pub body_part: Option<BodyPart>,
    pub name: String,
    pub orientation: Option<Quat>,
    pub position: Option<Vec3>,
    pub angular_velocity: Option<Vec3>,
}

/// A bone of SlimeVR's skeleton, in the server's global frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bone {
    pub body_part: BodyPart,
    pub rotation: Quat,
    /// Meters from the head of the bone to its tail.
    pub length: f32,
    pub head_position: Vec3,
}

/// The SteamVR tracker toggles in SlimeVR's settings, which say which computed
/// trackers the user wants apps to see.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SteamVrTrackers {
    pub waist: bool,
    pub chest: bool,
    pub left_foot: bool,
    pub right_foot: bool,
    pub left_knee: bool,
    pub right_knee: bool,
    pub left_elbow: bool,
    pub right_elbow: bool,
    pub left_hand: bool,
    pub right_hand: bool,
}

/// A tracker apps can get, one per SteamVR tracker toggle in SlimeVR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TrackerRole {
    Waist,
    Chest,
    LeftKnee,
    RightKnee,
    LeftFoot,
    RightFoot,
    LeftElbow,
    RightElbow,
    LeftHand,
    RightHand,
}

impl TrackerRole {
    pub const ALL: [Self; 10] = [
        Self::Waist,
        Self::Chest,
        Self::LeftKnee,
        Self::RightKnee,
        Self::LeftFoot,
        Self::RightFoot,
        Self::LeftElbow,
        Self::RightElbow,
        Self::LeftHand,
        Self::RightHand,
    ];

    /// The role of a computed tracker with `body_part`. Server 21 gives a
    /// computed knee the upper leg's body part and an elbow the upper arm's.
    /// The table follows Monado's SolarXR driver (`solarxr_device.c`), which
    /// also counts the hips and shoulders, and leaves out the lower legs and
    /// lower arms, which no toggle covers alone.
    #[must_use]
    pub fn of(body_part: BodyPart) -> Option<Self> {
        Some(match body_part {
            BodyPart::Waist | BodyPart::Hip | BodyPart::LeftHip | BodyPart::RightHip => Self::Waist,
            BodyPart::Chest | BodyPart::UpperChest => Self::Chest,
            BodyPart::LeftUpperLeg => Self::LeftKnee,
            BodyPart::RightUpperLeg => Self::RightKnee,
            BodyPart::LeftFoot => Self::LeftFoot,
            BodyPart::RightFoot => Self::RightFoot,
            BodyPart::LeftUpperArm | BodyPart::LeftShoulder => Self::LeftElbow,
            BodyPart::RightUpperArm | BodyPart::RightShoulder => Self::RightElbow,
            BodyPart::LeftHand => Self::LeftHand,
            BodyPart::RightHand => Self::RightHand,
            BodyPart::Head
            | BodyPart::Neck
            | BodyPart::LeftLowerLeg
            | BodyPart::RightLowerLeg
            | BodyPart::LeftLowerArm
            | BodyPart::RightLowerArm => return None,
        })
    }
}

impl SteamVrTrackers {
    /// Whether the user turned on the toggle for `role`.
    #[must_use]
    pub fn enabled(&self, role: TrackerRole) -> bool {
        match role {
            TrackerRole::Waist => self.waist,
            TrackerRole::Chest => self.chest,
            TrackerRole::LeftKnee => self.left_knee,
            TrackerRole::RightKnee => self.right_knee,
            TrackerRole::LeftFoot => self.left_foot,
            TrackerRole::RightFoot => self.right_foot,
            TrackerRole::LeftElbow => self.left_elbow,
            TrackerRole::RightElbow => self.right_elbow,
            TrackerRole::LeftHand => self.left_hand,
            TrackerRole::RightHand => self.right_hand,
        }
    }
}

/// A device whose pose the client sends to SlimeVR, which places the skeleton
/// from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FedDevice {
    Head = 0,
    LeftController = 1,
    RightController = 2,
}

impl FedDevice {
    pub const ALL: [Self; 3] = [Self::Head, Self::LeftController, Self::RightController];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_role_has_a_body_part_and_a_toggle() {
        for role in TrackerRole::ALL {
            let parts: Vec<_> = (0..=u8::MAX)
                .filter_map(BodyPart::from_v21)
                .filter(|&part| TrackerRole::of(part) == Some(role))
                .collect();
            assert!(!parts.is_empty(), "{role:?} has no body part");
            let mut toggles = SteamVrTrackers::default();
            assert!(!toggles.enabled(role));
            match role {
                TrackerRole::Waist => toggles.waist = true,
                TrackerRole::Chest => toggles.chest = true,
                TrackerRole::LeftKnee => toggles.left_knee = true,
                TrackerRole::RightKnee => toggles.right_knee = true,
                TrackerRole::LeftFoot => toggles.left_foot = true,
                TrackerRole::RightFoot => toggles.right_foot = true,
                TrackerRole::LeftElbow => toggles.left_elbow = true,
                TrackerRole::RightElbow => toggles.right_elbow = true,
                TrackerRole::LeftHand => toggles.left_hand = true,
                TrackerRole::RightHand => toggles.right_hand = true,
            }
            let on: Vec<_> = TrackerRole::ALL
                .into_iter()
                .filter(|&other| toggles.enabled(other))
                .collect();
            assert_eq!(on, [role]);
        }
    }

    #[test]
    fn server21_computed_trackers_have_roles() {
        // Body parts seen from server 21.1.0 (docs/slimevr.md, "Server 21").
        assert_eq!(TrackerRole::of(BodyPart::Hip), Some(TrackerRole::Waist));
        assert_eq!(
            TrackerRole::of(BodyPart::UpperChest),
            Some(TrackerRole::Chest)
        );
        assert_eq!(
            TrackerRole::of(BodyPart::LeftUpperLeg),
            Some(TrackerRole::LeftKnee)
        );
        assert_eq!(
            TrackerRole::of(BodyPart::RightUpperArm),
            Some(TrackerRole::RightElbow)
        );
        assert_eq!(TrackerRole::of(BodyPart::Head), None);
    }
}
