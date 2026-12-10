//! A SolarXR client for SlimeVR full-body trackers
//! ([docs/slimevr.md](../../../docs/slimevr.md)).
//!
//! [`Client`] runs on its own thread. It finds the SlimeVR server's socket,
//! reads the poses SlimeVR computes from its skeleton, sends SlimeVR the
//! headset and controller poses given to [`Client::feed`], and reconnects
//! whenever the server goes away. [`Client::snapshot`] returns the latest
//! state.
//!
//! It speaks to SlimeVR-Server v21 ("server 21"), whose computed trackers it
//! reads from a data feed, and to the server rewrite as a driver, which gets
//! the skeleton's bones.

mod client;
mod feeder;
mod flatbuf;
pub mod frame;
pub mod rewrite;
pub mod socket;
mod v21;

pub use client::{Client, Config, Server, Snapshot, Status, Tracking};
pub use flatbuf::DecodeError;
pub use rewrite::{DriverSetting, driver_setting};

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

/// A body part a tracker or bone belongs to. Finger and toe bones are left
/// out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BodyPart {
    Head,
    Neck,
    UpperChest,
    Chest,
    LowerChest,
    UpperWaist,
    Waist,
    LowerWaist,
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
    pub const ALL: [Self; 25] = [
        Self::Head,
        Self::Neck,
        Self::UpperChest,
        Self::Chest,
        Self::LowerChest,
        Self::UpperWaist,
        Self::Waist,
        Self::LowerWaist,
        Self::Hip,
        Self::LeftHip,
        Self::RightHip,
        Self::LeftUpperLeg,
        Self::RightUpperLeg,
        Self::LeftLowerLeg,
        Self::RightLowerLeg,
        Self::LeftFoot,
        Self::RightFoot,
        Self::LeftShoulder,
        Self::RightShoulder,
        Self::LeftUpperArm,
        Self::RightUpperArm,
        Self::LeftLowerArm,
        Self::RightLowerArm,
        Self::LeftHand,
        Self::RightHand,
    ];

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

    /// From the rewrite schema's `BodyPart` (`datatypes/datatypes.fbs`). It
    /// renumbers schema 21's and gives 14 to 17 to the arms the other way
    /// round, so a value read with the wrong table gives the wrong arm.
    #[must_use]
    pub fn from_rewrite(value: u8) -> Option<Self> {
        Some(match value {
            1 => Self::Head,
            2 => Self::Neck,
            3 => Self::UpperChest,
            4 => Self::LowerChest,
            5 => Self::UpperWaist,
            6 => Self::LowerWaist,
            7 => Self::Hip,
            8 => Self::LeftUpperLeg,
            9 => Self::RightUpperLeg,
            10 => Self::LeftLowerLeg,
            11 => Self::RightLowerLeg,
            12 => Self::LeftFoot,
            13 => Self::RightFoot,
            14 => Self::LeftUpperArm,
            15 => Self::RightUpperArm,
            16 => Self::LeftLowerArm,
            17 => Self::RightLowerArm,
            18 => Self::LeftHand,
            19 => Self::RightHand,
            20 => Self::LeftShoulder,
            21 => Self::RightShoulder,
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

/// The rewrite's skeleton: the pose of each bone this crate has a body part
/// for, in the server's global frame. A pose is the bone's orientation at its
/// tail.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Skeleton([Option<Pose>; BodyPart::ALL.len()]);

impl Skeleton {
    #[must_use]
    pub fn get(&self, body_part: BodyPart) -> Option<Pose> {
        self.0[body_part as usize]
    }

    pub(crate) fn set(&mut self, body_part: BodyPart, pose: Pose) {
        self.0[body_part as usize] = Some(pose);
    }

    /// The bones that have a pose, in [`BodyPart::ALL`]'s order.
    pub fn iter(&self) -> impl Iterator<Item = (BodyPart, Pose)> + '_ {
        BodyPart::ALL
            .into_iter()
            .zip(self.0)
            .filter_map(|(body_part, pose)| Some((body_part, pose?)))
    }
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

/// A tracker apps can get, one per SteamVR tracker toggle in server 21.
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
            | BodyPart::LowerChest
            | BodyPart::UpperWaist
            | BodyPart::LowerWaist
            | BodyPart::LeftLowerLeg
            | BodyPart::RightLowerLeg
            | BodyPart::LeftLowerArm
            | BodyPart::RightLowerArm => return None,
        })
    }

    /// The bone of the rewrite's skeleton the role's pose comes from: the
    /// body part of server 21's computed tracker for the role.
    #[must_use]
    pub fn bone(self) -> BodyPart {
        match self {
            Self::Waist => BodyPart::Hip,
            Self::Chest => BodyPart::UpperChest,
            Self::LeftKnee => BodyPart::LeftUpperLeg,
            Self::RightKnee => BodyPart::RightUpperLeg,
            Self::LeftFoot => BodyPart::LeftFoot,
            Self::RightFoot => BodyPart::RightFoot,
            Self::LeftElbow => BodyPart::LeftUpperArm,
            Self::RightElbow => BodyPart::RightUpperArm,
            Self::LeftHand => BodyPart::LeftHand,
            Self::RightHand => BodyPart::RightHand,
        }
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

    /// The serial SlimeVR keeps the device's settings under: server 21 in
    /// `vrconfig.yml`, the rewrite in its devices config as the hardware
    /// identifier. These are the serials Monado's SolarXR driver sends for
    /// the session's devices (`server/monado/hmd.cpp` and `controller.cpp`),
    /// so both keep the same entries.
    pub(crate) fn serial(self) -> &'static str {
        match self {
            Self::Head => "KestrelVR HMD",
            Self::LeftController => "KestrelVR Left Controller",
            Self::RightController => "KestrelVR Right Controller",
        }
    }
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

    #[test]
    fn body_parts_are_listed_in_order() {
        for (i, part) in BodyPart::ALL.into_iter().enumerate() {
            assert_eq!(part as usize, i);
        }
    }

    #[test]
    fn rewrite_body_parts_follow_its_schema() {
        // `BodyPart` in `datatypes/datatypes.fbs` at SolarXR-Protocol
        // `77cabf5`. 22 to 61 are the finger and toe bones.
        let schema = [
            (1, BodyPart::Head),
            (2, BodyPart::Neck),
            (3, BodyPart::UpperChest),
            (4, BodyPart::LowerChest),
            (5, BodyPart::UpperWaist),
            (6, BodyPart::LowerWaist),
            (7, BodyPart::Hip),
            (8, BodyPart::LeftUpperLeg),
            (9, BodyPart::RightUpperLeg),
            (10, BodyPart::LeftLowerLeg),
            (11, BodyPart::RightLowerLeg),
            (12, BodyPart::LeftFoot),
            (13, BodyPart::RightFoot),
            (14, BodyPart::LeftUpperArm),
            (15, BodyPart::RightUpperArm),
            (16, BodyPart::LeftLowerArm),
            (17, BodyPart::RightLowerArm),
            (18, BodyPart::LeftHand),
            (19, BodyPart::RightHand),
            (20, BodyPart::LeftShoulder),
            (21, BodyPart::RightShoulder),
        ];
        for value in 0..=u8::MAX {
            let expected = schema
                .iter()
                .find(|&&(number, _)| number == value)
                .map(|&(_, part)| part);
            assert_eq!(BodyPart::from_rewrite(value), expected, "{value}");
        }
    }

    #[test]
    fn each_role_gets_the_bone_of_its_computed_tracker() {
        for role in TrackerRole::ALL {
            assert_eq!(TrackerRole::of(role.bone()), Some(role));
        }
    }
}
