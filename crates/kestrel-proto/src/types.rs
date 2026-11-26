//! Spatial types shared by input records and frame metadata. Layouts follow
//! the OpenXR structs they carry.

use bitflags::bitflags;

use crate::codec::{FieldValue, Put, Reader, exact};
use crate::error::DecodeError;

/// `XrPosef`: orientation quaternion `x, y, z, w`, then position in meters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Pose {
    pub orientation: [f32; 4],
    pub position: [f32; 3],
}

impl Pose {
    pub(crate) const LEN: usize = 28;

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            orientation: reader.f32s()?,
            position: reader.f32s()?,
        })
    }

    pub(crate) fn write(&self, out: &mut Vec<u8>) {
        out.put_f32s(&self.orientation);
        out.put_f32s(&self.position);
    }
}

impl FieldValue for Pose {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        Self::read(&mut Reader::new(&exact::<{ Self::LEN }>(value)?))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        self.write(out);
    }
}

/// `XrSpaceVelocity` values: linear in m/s, angular in rad/s.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Velocity {
    pub linear: [f32; 3],
    pub angular: [f32; 3],
}

impl Velocity {
    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            linear: reader.f32s()?,
            angular: reader.f32s()?,
        })
    }

    pub(crate) fn write(&self, out: &mut Vec<u8>) {
        out.put_f32s(&self.linear);
        out.put_f32s(&self.angular);
    }
}

/// `XrFovf`: half-angles in radians, left and down usually negative.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Fov {
    pub angle_left: f32,
    pub angle_right: f32,
    pub angle_up: f32,
    pub angle_down: f32,
}

impl Fov {
    fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        let [angle_left, angle_right, angle_up, angle_down] = reader.f32s()?;
        Ok(Self {
            angle_left,
            angle_right,
            angle_up,
            angle_down,
        })
    }

    fn write(&self, out: &mut Vec<u8>) {
        out.put_f32s(&[
            self.angle_left,
            self.angle_right,
            self.angle_up,
            self.angle_down,
        ]);
    }
}

impl FieldValue for Fov {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        Self::read(&mut Reader::new(&exact::<16>(value)?))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        self.write(out);
    }
}

/// The left eye's field of view, then the right eye's.
impl FieldValue for [Fov; 2] {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let bytes = exact::<32>(value)?;
        let mut reader = Reader::new(&bytes);
        Ok([Fov::read(&mut reader)?, Fov::read(&mut reader)?])
    }

    fn encode(&self, out: &mut Vec<u8>) {
        for fov in self {
            fov.write(out);
        }
    }
}

bitflags! {
    /// Which parts of a pose and velocity are valid, after
    /// `XrSpaceLocationFlags` and `XrSpaceVelocityFlags`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct PoseFlags: u8 {
        const ORIENTATION_VALID = 1 << 0;
        const POSITION_VALID = 1 << 1;
        const ORIENTATION_TRACKED = 1 << 2;
        const POSITION_TRACKED = 1 << 3;
        const LINEAR_VELOCITY_VALID = 1 << 4;
        const ANGULAR_VELOCITY_VALID = 1 << 5;
    }
}

/// Which controller a record refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Hand {
    Left = 0,
    Right = 1,
}

impl Hand {
    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, DecodeError> {
        match reader.u8()? {
            0 => Ok(Self::Left),
            1 => Ok(Self::Right),
            other => Err(DecodeError::InvalidValue {
                what: "hand",
                value: other.into(),
            }),
        }
    }
}

/// Per-eye image size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewSize {
    pub width: u16,
    pub height: u16,
}

impl FieldValue for ViewSize {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let bytes = exact::<4>(value)?;
        let mut reader = Reader::new(&bytes);
        Ok(Self {
            width: reader.u16()?,
            height: reader.u16()?,
        })
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.put_u16(self.width);
        out.put_u16(self.height);
    }
}

#[cfg(test)]
pub(crate) mod strategy {
    use proptest::prelude::*;

    use super::*;

    pub(crate) fn finite() -> impl Strategy<Value = f32> {
        -1.0e6f32..1.0e6
    }

    pub(crate) fn pose() -> impl Strategy<Value = Pose> {
        (
            proptest::array::uniform4(finite()),
            proptest::array::uniform3(finite()),
        )
            .prop_map(|(orientation, position)| Pose {
                orientation,
                position,
            })
    }

    pub(crate) fn velocity() -> impl Strategy<Value = Velocity> {
        (
            proptest::array::uniform3(finite()),
            proptest::array::uniform3(finite()),
        )
            .prop_map(|(linear, angular)| Velocity { linear, angular })
    }

    pub(crate) fn fov() -> impl Strategy<Value = Fov> {
        proptest::array::uniform4(finite()).prop_map(|[l, r, u, d]| Fov {
            angle_left: l,
            angle_right: r,
            angle_up: u,
            angle_down: d,
        })
    }

    pub(crate) fn pose_flags() -> impl Strategy<Value = PoseFlags> {
        any::<u8>().prop_map(PoseFlags::from_bits_retain)
    }

    pub(crate) fn hand() -> impl Strategy<Value = Hand> {
        prop_oneof![Just(Hand::Left), Just(Hand::Right)]
    }

    pub(crate) fn view_size() -> impl Strategy<Value = ViewSize> {
        (any::<u16>(), any::<u16>()).prop_map(|(width, height)| ViewSize { width, height })
    }
}
