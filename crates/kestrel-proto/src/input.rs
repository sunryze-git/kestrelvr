//! Tracking and controller input, and the haptics back-channel, on
//! [`StreamId::INPUT`](crate::datagram::StreamId::INPUT).
//!
//! A datagram body is a sequence of records. Records with unknown tags are
//! skipped, and bytes past the known layout of a record are ignored, so a
//! minor version can add record types or append fields.

use bitflags::bitflags;

use crate::codec::{Put, Reader, decode_known, put_record};
use crate::error::{DecodeError, EncodeError};
use crate::types::{Hand, Pose, PoseFlags, Velocity};

/// Head pose sampled on the headset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeadPose {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    pub flags: PoseFlags,
    pub pose: Pose,
    pub velocity: Velocity,
}

/// Controller poses sampled together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerPose {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    pub hand: Hand,
    pub flags: PoseFlags,
    pub grip: Pose,
    pub aim: Pose,
    /// Velocity of the grip pose.
    pub velocity: Velocity,
}

bitflags! {
    /// Digital controller state, named after the Oculus Touch profile.
    /// Primary is A or X, secondary is B or Y.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct Buttons: u32 {
        const PRIMARY_CLICK = 1 << 0;
        const PRIMARY_TOUCH = 1 << 1;
        const SECONDARY_CLICK = 1 << 2;
        const SECONDARY_TOUCH = 1 << 3;
        const MENU_CLICK = 1 << 4;
        const THUMBSTICK_CLICK = 1 << 5;
        const THUMBSTICK_TOUCH = 1 << 6;
        const TRIGGER_TOUCH = 1 << 7;
        const THUMBREST_TOUCH = 1 << 8;
    }
}

/// Buttons and axes of one controller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ControllerInput {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    pub hand: Hand,
    pub buttons: Buttons,
    /// 0.0 to 1.0.
    pub trigger: f32,
    /// 0.0 to 1.0.
    pub squeeze: f32,
    /// x and y, each -1.0 to 1.0.
    pub thumbstick: [f32; 2],
}

/// Where the eyes look, sampled on the headset: one gaze direction for both
/// eyes, in the view space of the head, from protocol minor version 7.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EyeGaze {
    /// Sample time as headset `XrTime`.
    pub time: i64,
    /// The orientation bits tell whether the direction holds a tracked
    /// gaze.
    pub flags: PoseFlags,
    /// A unit vector, -Z straight ahead, +X right and +Y up.
    pub direction: [f32; 3],
}

impl EyeGaze {
    /// Whether the direction is a tracked gaze that is finite and not zero.
    #[must_use]
    pub fn is_tracked(&self) -> bool {
        self.flags
            .contains(PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED)
            && self.direction.iter().all(|value| value.is_finite())
            && self.direction.iter().any(|value| *value != 0.0)
    }
}

bitflags! {
    /// State of a [`FingerCurls`] record.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct FingerCurlFlags: u8 {
        /// The curls hold the hand's current fingers.
        const ACTIVE = 1 << 0;
    }
}

/// How far each finger of one hand is curled, sampled on the headset, from
/// protocol minor version 10.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FingerCurls {
    /// Sample time as headset `XrTime`, the time of the controller pose
    /// sampled with it.
    pub time: i64,
    pub hand: Hand,
    pub flags: FingerCurlFlags,
    /// Thumb, index, middle, ring and little finger, each in thousandths
    /// from 0, straight, to 1000, fully curled.
    pub curls: [u16; 5],
}

/// Server to client: start a vibration, after `XrHapticVibration`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Haptics {
    pub hand: Hand,
    /// Nanoseconds. 0 stops any running vibration on this hand.
    pub duration_ns: i64,
    /// Hz. 0.0 lets the headset runtime choose.
    pub frequency_hz: f32,
    /// 0.0 to 1.0.
    pub amplitude: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputRecord {
    HeadPose(HeadPose),
    ControllerPose(ControllerPose),
    ControllerInput(ControllerInput),
    Haptics(Haptics),
    EyeGaze(EyeGaze),
    FingerCurls(FingerCurls),
}

impl InputRecord {
    const HEAD_POSE: u16 = 1;
    const CONTROLLER_POSE: u16 = 2;
    const CONTROLLER_INPUT: u16 = 3;
    const HAPTICS: u16 = 4;
    const EYE_GAZE: u16 = 5;
    const FINGER_CURLS: u16 = 6;

    /// Appends the record.
    ///
    /// # Errors
    ///
    /// Fails if the record value exceeds 65 535 bytes.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        match self {
            Self::HeadPose(head) => put_record(out, Self::HEAD_POSE, |out| {
                out.put_i64(head.time);
                out.put_u8(head.flags.bits());
                head.pose.write(out);
                head.velocity.write(out);
            }),
            Self::ControllerPose(controller) => put_record(out, Self::CONTROLLER_POSE, |out| {
                out.put_i64(controller.time);
                out.put_u8(controller.hand as u8);
                out.put_u8(controller.flags.bits());
                controller.grip.write(out);
                controller.aim.write(out);
                controller.velocity.write(out);
            }),
            Self::ControllerInput(input) => put_record(out, Self::CONTROLLER_INPUT, |out| {
                out.put_i64(input.time);
                out.put_u8(input.hand as u8);
                out.put_u32(input.buttons.bits());
                out.put_f32s(&[input.trigger, input.squeeze]);
                out.put_f32s(&input.thumbstick);
            }),
            Self::Haptics(haptics) => put_record(out, Self::HAPTICS, |out| {
                out.put_u8(haptics.hand as u8);
                out.put_i64(haptics.duration_ns);
                out.put_f32s(&[haptics.frequency_hz, haptics.amplitude]);
            }),
            Self::EyeGaze(gaze) => put_record(out, Self::EYE_GAZE, |out| {
                out.put_i64(gaze.time);
                out.put_u8(gaze.flags.bits());
                out.put_f32s(&gaze.direction);
            }),
            Self::FingerCurls(fingers) => put_record(out, Self::FINGER_CURLS, |out| {
                out.put_i64(fingers.time);
                out.put_u8(fingers.hand as u8);
                out.put_u8(fingers.flags.bits());
                for curl in fingers.curls {
                    out.put_u16(curl);
                }
            }),
        }
    }

    fn decode(tag: u16, value: &[u8]) -> Option<Result<Self, DecodeError>> {
        Self::read(tag, &mut Reader::new(value)).transpose()
    }

    fn read(tag: u16, reader: &mut Reader<'_>) -> Result<Option<Self>, DecodeError> {
        Ok(Some(match tag {
            Self::HEAD_POSE => Self::HeadPose(HeadPose {
                time: reader.i64()?,
                flags: PoseFlags::from_bits_retain(reader.u8()?),
                pose: Pose::read(reader)?,
                velocity: Velocity::read(reader)?,
            }),
            Self::CONTROLLER_POSE => Self::ControllerPose(ControllerPose {
                time: reader.i64()?,
                hand: Hand::read(reader)?,
                flags: PoseFlags::from_bits_retain(reader.u8()?),
                grip: Pose::read(reader)?,
                aim: Pose::read(reader)?,
                velocity: Velocity::read(reader)?,
            }),
            Self::CONTROLLER_INPUT => Self::ControllerInput(ControllerInput {
                time: reader.i64()?,
                hand: Hand::read(reader)?,
                buttons: Buttons::from_bits_retain(reader.u32()?),
                trigger: reader.f32()?,
                squeeze: reader.f32()?,
                thumbstick: reader.f32s()?,
            }),
            Self::HAPTICS => Self::Haptics(Haptics {
                hand: Hand::read(reader)?,
                duration_ns: reader.i64()?,
                frequency_hz: reader.f32()?,
                amplitude: reader.f32()?,
            }),
            Self::EYE_GAZE => Self::EyeGaze(EyeGaze {
                time: reader.i64()?,
                flags: PoseFlags::from_bits_retain(reader.u8()?),
                direction: reader.f32s()?,
            }),
            Self::FINGER_CURLS => Self::FingerCurls(FingerCurls {
                time: reader.i64()?,
                hand: Hand::read(reader)?,
                flags: FingerCurlFlags::from_bits_retain(reader.u8()?),
                curls: [
                    reader.u16()?,
                    reader.u16()?,
                    reader.u16()?,
                    reader.u16()?,
                    reader.u16()?,
                ],
            }),
            _ => return Ok(None),
        }))
    }
}

/// Decodes the records of an input datagram body, skipping unknown tags.
/// Iteration stops after the first error.
pub fn decode(body: &[u8]) -> impl Iterator<Item = Result<InputRecord, DecodeError>> + '_ {
    decode_known(body, InputRecord::decode)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::types::strategy;

    fn record() -> impl Strategy<Value = InputRecord> {
        let time = any::<i64>;
        prop_oneof![
            (
                time(),
                strategy::pose_flags(),
                strategy::pose(),
                strategy::velocity()
            )
                .prop_map(|(time, flags, pose, velocity)| {
                    InputRecord::HeadPose(HeadPose {
                        time,
                        flags,
                        pose,
                        velocity,
                    })
                }),
            (
                time(),
                strategy::hand(),
                strategy::pose_flags(),
                strategy::pose(),
                strategy::pose(),
                strategy::velocity(),
            )
                .prop_map(|(time, hand, flags, grip, aim, velocity)| {
                    InputRecord::ControllerPose(ControllerPose {
                        time,
                        hand,
                        flags,
                        grip,
                        aim,
                        velocity,
                    })
                }),
            (
                time(),
                strategy::hand(),
                any::<u32>(),
                strategy::finite(),
                strategy::finite(),
                proptest::array::uniform2(strategy::finite()),
            )
                .prop_map(|(time, hand, buttons, trigger, squeeze, thumbstick)| {
                    InputRecord::ControllerInput(ControllerInput {
                        time,
                        hand,
                        buttons: Buttons::from_bits_retain(buttons),
                        trigger,
                        squeeze,
                        thumbstick,
                    })
                }),
            (
                strategy::hand(),
                any::<i64>(),
                strategy::finite(),
                strategy::finite()
            )
                .prop_map(|(hand, duration_ns, frequency_hz, amplitude)| {
                    InputRecord::Haptics(Haptics {
                        hand,
                        duration_ns,
                        frequency_hz,
                        amplitude,
                    })
                }),
            (
                time(),
                strategy::pose_flags(),
                proptest::array::uniform3(strategy::finite()),
            )
                .prop_map(|(time, flags, direction)| {
                    InputRecord::EyeGaze(EyeGaze {
                        time,
                        flags,
                        direction,
                    })
                }),
            (
                time(),
                strategy::hand(),
                any::<u8>(),
                proptest::array::uniform5(any::<u16>()),
            )
                .prop_map(|(time, hand, flags, curls)| {
                    InputRecord::FingerCurls(FingerCurls {
                        time,
                        hand,
                        flags: FingerCurlFlags::from_bits_retain(flags),
                        curls,
                    })
                }),
        ]
    }

    fn encode_all(records: &[InputRecord]) -> Vec<u8> {
        let mut out = Vec::new();
        for record in records {
            record.encode(&mut out).unwrap();
        }
        out
    }

    #[test]
    fn record_lengths() {
        let lengths: Vec<_> = [
            InputRecord::HeadPose(HeadPose {
                time: 0,
                flags: PoseFlags::empty(),
                pose: Pose::default(),
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerPose(ControllerPose {
                time: 0,
                hand: Hand::Left,
                flags: PoseFlags::empty(),
                grip: Pose::default(),
                aim: Pose::default(),
                velocity: Velocity::default(),
            }),
            InputRecord::ControllerInput(ControllerInput {
                time: 0,
                hand: Hand::Right,
                buttons: Buttons::empty(),
                trigger: 0.0,
                squeeze: 0.0,
                thumbstick: [0.0; 2],
            }),
            InputRecord::Haptics(Haptics {
                hand: Hand::Left,
                duration_ns: 0,
                frequency_hz: 0.0,
                amplitude: 0.0,
            }),
            InputRecord::EyeGaze(EyeGaze {
                time: 0,
                flags: PoseFlags::empty(),
                direction: [0.0, 0.0, -1.0],
            }),
            InputRecord::FingerCurls(FingerCurls {
                time: 0,
                hand: Hand::Left,
                flags: FingerCurlFlags::empty(),
                curls: [0; 5],
            }),
        ]
        .iter()
        .map(|record| encode_all(&[*record]).len() - 4)
        .collect();
        assert_eq!(lengths, [61, 90, 29, 17, 21, 20]);
    }

    #[test]
    fn only_a_tracked_finite_gaze_counts() {
        let tracked = PoseFlags::ORIENTATION_VALID | PoseFlags::ORIENTATION_TRACKED;
        let gaze = |flags, direction| EyeGaze {
            time: 0,
            flags,
            direction,
        };
        assert!(gaze(tracked, [0.0, 0.0, -1.0]).is_tracked());
        assert!(!gaze(PoseFlags::ORIENTATION_VALID, [0.0, 0.0, -1.0]).is_tracked());
        assert!(!gaze(tracked, [0.0, f32::NAN, -1.0]).is_tracked());
        assert!(!gaze(tracked, [0.0; 3]).is_tracked());
    }

    #[test]
    fn finger_curls_are_little_endian_from_thumb_to_little() {
        let out = encode_all(&[InputRecord::FingerCurls(FingerCurls {
            time: 1,
            hand: Hand::Right,
            flags: FingerCurlFlags::ACTIVE,
            curls: [0, 250, 500, 750, 1000],
        })]);
        #[rustfmt::skip]
        let expected = [
            6, 0, 20, 0,
            1, 0, 0, 0, 0, 0, 0, 0,
            1,
            1,
            0x00, 0x00, 0xfa, 0x00, 0xf4, 0x01, 0xee, 0x02, 0xe8, 0x03,
        ];
        assert_eq!(out, expected);
    }

    #[test]
    fn invalid_hand_is_rejected() {
        let mut out = encode_all(&[InputRecord::Haptics(Haptics {
            hand: Hand::Left,
            duration_ns: 0,
            frequency_hz: 0.0,
            amplitude: 0.0,
        })]);
        out[4] = 2;
        assert_eq!(
            decode(&out).collect::<Vec<_>>(),
            [Err(DecodeError::InvalidValue {
                what: "hand",
                value: 2
            })]
        );
    }

    proptest! {
        #[test]
        fn round_trip(records in proptest::collection::vec(record(), 0..6)) {
            let out = encode_all(&records);
            prop_assert_eq!(decode(&out).collect::<Result<Vec<_>, _>>(), Ok(records));
        }

        #[test]
        fn unknown_tags_are_skipped(
            records in proptest::collection::vec(record(), 1..4),
            tag in 7u16..,
            value in proptest::collection::vec(any::<u8>(), 0..32),
        ) {
            let mut out = Vec::new();
            for record in &records {
                put_record(&mut out, tag, |out| out.extend_from_slice(&value)).unwrap();
                record.encode(&mut out).unwrap();
            }
            prop_assert_eq!(decode(&out).collect::<Result<Vec<_>, _>>(), Ok(records));
        }

        #[test]
        fn appended_fields_are_ignored(record in record(), extra in proptest::collection::vec(any::<u8>(), 1..16)) {
            let mut out = encode_all(&[record]);
            let len = u16::from_le_bytes([out[2], out[3]]) + u16::try_from(extra.len()).unwrap();
            out[2..4].copy_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&extra);
            prop_assert_eq!(decode(&out).collect::<Vec<_>>(), vec![Ok(record)]);
        }

        #[test]
        fn truncated_record_ends_in_error(record in record(), cut in 1usize..94) {
            let out = encode_all(&[record]);
            let results: Vec<_> = decode(&out[..cut.min(out.len() - 1)]).collect();
            prop_assert_eq!(results.len(), 1);
            prop_assert!(results[0].is_err());
        }

        #[test]
        fn garbage_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..128)) {
            for result in decode(&bytes) {
                let _ = result;
            }
        }
    }
}
