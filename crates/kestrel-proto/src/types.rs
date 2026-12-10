//! Spatial types shared by input records and frame metadata. Layouts follow
//! the OpenXR structs they carry.

use bitflags::bitflags;

use crate::codec::{FieldValue, Put, exact_ref, f32s_le, write_f32s};
use crate::error::DecodeError;

/// `XrPosef`: orientation quaternion `x, y, z, w`, then position in meters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Pose {
    pub orientation: [f32; 4],
    pub position: [f32; 3],
}

impl Pose {
    pub(crate) const LEN: usize = 28;

    #[inline]
    pub(crate) fn from_slice(bytes: &[u8]) -> Self {
        Self {
            orientation: f32s_le(&bytes[0..16]),
            position: f32s_le(&bytes[16..28]),
        }
    }

    #[inline]
    pub(crate) fn write_bytes(&self, out: &mut [u8]) {
        write_f32s(&mut out[0..16], self.orientation);
        write_f32s(&mut out[16..28], self.position);
    }
}

impl FieldValue for Pose {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        Ok(Self::from_slice(exact_ref::<{ Self::LEN }>(value)?))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let mut buf = [0u8; Self::LEN];
        self.write_bytes(&mut buf);
        out.extend_from_slice(&buf);
    }
}

/// `XrSpaceVelocity` values: linear in m/s, angular in rad/s.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Velocity {
    pub linear: [f32; 3],
    pub angular: [f32; 3],
}

impl Velocity {
    #[inline]
    pub(crate) fn from_slice(bytes: &[u8]) -> Self {
        Self {
            linear: f32s_le(&bytes[0..12]),
            angular: f32s_le(&bytes[12..24]),
        }
    }

    #[inline]
    pub(crate) fn write_bytes(&self, out: &mut [u8]) {
        write_f32s(&mut out[0..12], self.linear);
        write_f32s(&mut out[12..24], self.angular);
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
    pub(crate) const LEN: usize = 16;

    #[inline]
    pub(crate) fn from_slice(bytes: &[u8]) -> Self {
        let [angle_left, angle_right, angle_up, angle_down] = f32s_le(bytes);
        Self {
            angle_left,
            angle_right,
            angle_up,
            angle_down,
        }
    }

    #[inline]
    pub(crate) fn write_bytes(&self, out: &mut [u8]) {
        write_f32s(
            out,
            [
                self.angle_left,
                self.angle_right,
                self.angle_up,
                self.angle_down,
            ],
        );
    }
}

impl FieldValue for Fov {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        Ok(Self::from_slice(exact_ref::<{ Self::LEN }>(value)?))
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let mut buf = [0u8; Self::LEN];
        self.write_bytes(&mut buf);
        out.extend_from_slice(&buf);
    }
}

/// The left eye's field of view, then the right eye's.
impl FieldValue for [Fov; 2] {
    fn decode(value: &[u8]) -> Result<Self, DecodeError> {
        let bytes = exact_ref::<32>(value)?;
        Ok([
            Fov::from_slice(&bytes[0..Fov::LEN]),
            Fov::from_slice(&bytes[Fov::LEN..32]),
        ])
    }

    fn encode(&self, out: &mut Vec<u8>) {
        let mut buf = [0u8; 32];
        self[0].write_bytes(&mut buf[0..Fov::LEN]);
        self[1].write_bytes(&mut buf[Fov::LEN..32]);
        out.extend_from_slice(&buf);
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
    #[inline]
    pub(crate) fn from_byte(byte: u8) -> Result<Self, DecodeError> {
        match byte {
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
        let bytes = exact_ref::<4>(value)?;
        Ok(Self {
            width: u16::from_le_bytes([bytes[0], bytes[1]]),
            height: u16::from_le_bytes([bytes[2], bytes[3]]),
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
