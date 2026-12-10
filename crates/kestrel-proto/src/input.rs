//! Tracking and controller input, and the haptics back-channel, on
//! [`StreamId::INPUT`](crate::datagram::StreamId::INPUT).
//!
//! A datagram body is a sequence of records. Records with unknown tags are
//! skipped, and bytes past the known layout of a record are ignored, so a
//! minor version can add record types or append fields.

use bitflags::bitflags;

use crate::codec::{decode_known, f32s_le, put_record_header, write_f32s};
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
}

impl InputRecord {
    const HEAD_POSE: u16 = 1;
    const CONTROLLER_POSE: u16 = 2;
    const CONTROLLER_INPUT: u16 = 3;
    const HAPTICS: u16 = 4;
    const EYE_GAZE: u16 = 5;

    /// Appends the record.
    ///
    /// # Errors
    ///
    /// Fails if the record value exceeds 65 535 bytes.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        match self {
            Self::HeadPose(head) => {
                let mut buf = [0u8; 4 + 61];
                put_record_header(&mut buf, 0, Self::HEAD_POSE, 61);
                buf[4..12].copy_from_slice(&head.time.to_le_bytes());
                buf[12] = head.flags.bits();
                head.pose.write_bytes(&mut buf[13..41]);
                head.velocity.write_bytes(&mut buf[41..65]);
                out.extend_from_slice(&buf);
            }
            Self::ControllerPose(controller) => {
                let mut buf = [0u8; 4 + 90];
                put_record_header(&mut buf, 0, Self::CONTROLLER_POSE, 90);
                buf[4..12].copy_from_slice(&controller.time.to_le_bytes());
                buf[12] = controller.hand as u8;
                buf[13] = controller.flags.bits();
                controller.grip.write_bytes(&mut buf[14..42]);
                controller.aim.write_bytes(&mut buf[42..70]);
                controller.velocity.write_bytes(&mut buf[70..94]);
                out.extend_from_slice(&buf);
            }
            Self::ControllerInput(input) => {
                let mut buf = [0u8; 4 + 29];
                put_record_header(&mut buf, 0, Self::CONTROLLER_INPUT, 29);
                buf[4..12].copy_from_slice(&input.time.to_le_bytes());
                buf[12] = input.hand as u8;
                buf[13..17].copy_from_slice(&input.buttons.bits().to_le_bytes());
                write_f32s(
                    &mut buf[17..33],
                    [
                        input.trigger,
                        input.squeeze,
                        input.thumbstick[0],
                        input.thumbstick[1],
                    ],
                );
                out.extend_from_slice(&buf);
            }
            Self::Haptics(haptics) => {
                let mut buf = [0u8; 4 + 17];
                put_record_header(&mut buf, 0, Self::HAPTICS, 17);
                buf[4] = haptics.hand as u8;
                buf[5..13].copy_from_slice(&haptics.duration_ns.to_le_bytes());
                write_f32s(&mut buf[13..21], [haptics.frequency_hz, haptics.amplitude]);
                out.extend_from_slice(&buf);
            }
            Self::EyeGaze(gaze) => {
                let mut buf = [0u8; 4 + 21];
                put_record_header(&mut buf, 0, Self::EYE_GAZE, 21);
                buf[4..12].copy_from_slice(&gaze.time.to_le_bytes());
                buf[12] = gaze.flags.bits();
                write_f32s(&mut buf[13..25], gaze.direction);
                out.extend_from_slice(&buf);
            }
        }
        Ok(())
    }

    fn decode(tag: u16, value: &[u8]) -> Option<Result<Self, DecodeError>> {
        Self::read(tag, value).transpose()
    }

    fn read(tag: u16, value: &[u8]) -> Result<Option<Self>, DecodeError> {
        Ok(Some(match tag {
            Self::HEAD_POSE => {
                let b = value.first_chunk::<61>().ok_or(DecodeError::Truncated)?;
                Self::HeadPose(HeadPose {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    flags: PoseFlags::from_bits_retain(b[8]),
                    pose: Pose::from_slice(&b[9..37]),
                    velocity: Velocity::from_slice(&b[37..61]),
                })
            }
            Self::CONTROLLER_POSE => {
                let b = value.first_chunk::<90>().ok_or(DecodeError::Truncated)?;
                Self::ControllerPose(ControllerPose {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    hand: Hand::from_byte(b[8])?,
                    flags: PoseFlags::from_bits_retain(b[9]),
                    grip: Pose::from_slice(&b[10..38]),
                    aim: Pose::from_slice(&b[38..66]),
                    velocity: Velocity::from_slice(&b[66..90]),
                })
            }
            Self::CONTROLLER_INPUT => {
                let b = value.first_chunk::<29>().ok_or(DecodeError::Truncated)?;
                let [trigger, squeeze, stick_x, stick_y] = f32s_le(&b[13..29]);
                Self::ControllerInput(ControllerInput {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    hand: Hand::from_byte(b[8])?,
                    buttons: Buttons::from_bits_retain(u32::from_le_bytes([
                        b[9], b[10], b[11], b[12],
                    ])),
                    trigger,
                    squeeze,
                    thumbstick: [stick_x, stick_y],
                })
            }
            Self::HAPTICS => {
                let b = value.first_chunk::<17>().ok_or(DecodeError::Truncated)?;
                let [frequency_hz, amplitude] = f32s_le(&b[9..17]);
                Self::Haptics(Haptics {
                    hand: Hand::from_byte(b[0])?,
                    duration_ns: i64::from_le_bytes([
                        b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8],
                    ]),
                    frequency_hz,
                    amplitude,
                })
            }
            Self::EYE_GAZE => {
                let b = value.first_chunk::<21>().ok_or(DecodeError::Truncated)?;
                Self::EyeGaze(EyeGaze {
                    time: i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                    flags: PoseFlags::from_bits_retain(b[8]),
                    direction: f32s_le(&b[9..21]),
                })
            }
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
    use crate::codec::put_record;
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
        ]
        .iter()
        .map(|record| encode_all(&[*record]).len() - 4)
        .collect();
        assert_eq!(lengths, [61, 90, 29, 17, 21]);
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
            tag in 6u16..,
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
