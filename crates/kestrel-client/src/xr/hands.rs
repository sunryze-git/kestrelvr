//! Controller hand tracking through `XR_EXT_hand_tracking` and
//! `XR_EXT_hand_tracking_data_source`.

use std::ptr;

use kestrel_proto::input::{HAND_JOINT_COUNT, HandJoint, HandJointFlags, HandJoints};
use kestrel_proto::{Hand, Pose};
use openxr as xr;
use xr::sys::Handle as _;

/// `XR_HAND_JOINT_COUNT_EXT`.
const JOINT_COUNT: u32 = 26;

/// A hand tracker for each hand that takes its joints from the controller
/// the hand holds.
pub(super) struct HandTrackers {
    trackers: [xr::HandTracker; 2],
    /// Whether the last record of each hand, left first, was active.
    sent_active: [bool; 2],
}

impl HandTrackers {
    /// Creates a tracker per hand that asks only for
    /// `XR_HAND_TRACKING_DATA_SOURCE_CONTROLLER_EXT`. The instance must
    /// have both extensions enabled.
    pub(super) fn new(session: &xr::Session<xr::Vulkan>) -> Result<Self, xr::sys::Result> {
        let create = |hand: xr::sys::HandEXT| -> Result<xr::HandTracker, xr::sys::Result> {
            let fp = session
                .instance()
                .exts()
                .ext_hand_tracking
                .as_ref()
                .ok_or(xr::sys::Result::ERROR_EXTENSION_NOT_PRESENT)?;
            let mut sources = [xr::sys::HandTrackingDataSourceEXT::CONTROLLER];
            let source_info = xr::sys::HandTrackingDataSourceInfoEXT {
                ty: xr::sys::HandTrackingDataSourceInfoEXT::TYPE,
                next: ptr::null(),
                requested_data_source_count: 1,
                requested_data_sources: sources.as_mut_ptr(),
            };
            let info = xr::sys::HandTrackerCreateInfoEXT {
                ty: xr::sys::HandTrackerCreateInfoEXT::TYPE,
                next: (&raw const source_info).cast(),
                hand,
                hand_joint_set: xr::sys::HandJointSetEXT::DEFAULT,
            };
            let mut handle = xr::sys::HandTrackerEXT::NULL;
            // SAFETY: `info`, `source_info` and `sources` outlive the call, and the instance
            // that owns `session` has XR_EXT_hand_tracking and
            // XR_EXT_hand_tracking_data_source enabled.
            let result = unsafe {
                (fp.create_hand_tracker)(session.as_raw(), &raw const info, &raw mut handle)
            };
            if result.into_raw() < 0 {
                return Err(result);
            }
            // SAFETY: `handle` was just created on `session`, and the tracker takes it over.
            Ok(unsafe { xr::HandTracker::from_raw(session, handle) })
        };
        Ok(Self {
            trackers: [
                create(xr::sys::HandEXT::LEFT)?,
                create(xr::sys::HandEXT::RIGHT)?,
            ],
            sent_active: [false; 2],
        })
    }

    /// The hand joints record of `hand` at `time`, if it has one: active
    /// while `trackable` holds and the runtime tracks the hand from its
    /// controller, and once more with ACTIVE clear after that ends.
    /// `trackable` holds while the session is focused and the controller's
    /// grip action is active.
    pub(super) fn record(
        &mut self,
        instance: &xr::Instance,
        hand: Hand,
        grip: &xr::Space,
        time: i64,
        trackable: bool,
    ) -> Option<HandJoints> {
        let joints = if trackable {
            self.joints(instance, hand, grip, xr::Time::from_nanos(time))
        } else {
            None
        };
        let sent_active = &mut self.sent_active[hand as usize];
        if joints.is_none() && !*sent_active {
            return None;
        }
        *sent_active = joints.is_some();
        Some(HandJoints {
            time,
            hand,
            flags: if joints.is_some() {
                HandJointFlags::ACTIVE
            } else {
                HandJointFlags::empty()
            },
            joints: joints.unwrap_or_default(),
        })
    }

    /// The joints of `hand` at `at`, located in its controller's `grip`
    /// space, or `None` unless the runtime tracks the hand from the
    /// controller and knows every joint's position and orientation.
    fn joints(
        &self,
        instance: &xr::Instance,
        hand: Hand,
        grip: &xr::Space,
        at: xr::Time,
    ) -> Option<[HandJoint; HAND_JOINT_COUNT]> {
        let fp = instance.exts().ext_hand_tracking.as_ref()?;
        let locate_info = xr::sys::HandJointsLocateInfoEXT {
            ty: xr::sys::HandJointsLocateInfoEXT::TYPE,
            next: ptr::null(),
            base_space: grip.as_raw(),
            time: at,
        };
        let mut source = xr::sys::HandTrackingDataSourceStateEXT {
            ty: xr::sys::HandTrackingDataSourceStateEXT::TYPE,
            next: ptr::null_mut(),
            is_active: false.into(),
            data_source: xr::sys::HandTrackingDataSourceEXT::UNOBSTRUCTED,
        };
        let mut joints = [xr::sys::HandJointLocationEXT {
            location_flags: xr::SpaceLocationFlags::EMPTY,
            pose: xr::Posef::IDENTITY,
            radius: 0.0,
        }; xr::HAND_JOINT_COUNT];
        let mut locations = xr::sys::HandJointLocationsEXT {
            ty: xr::sys::HandJointLocationsEXT::TYPE,
            next: (&raw mut source).cast(),
            is_active: false.into(),
            joint_count: JOINT_COUNT,
            joint_locations: joints.as_mut_ptr(),
        };
        let tracker = &self.trackers[hand as usize];
        // SAFETY: every pointer in `locate_info` and `locations` points to a local that
        // outlives the call, `joints` holds `joint_count` joints, and the tracker and `grip`
        // belong to the same session, whose instance has both extensions enabled.
        let result = unsafe {
            (fp.locate_hand_joints)(tracker.as_raw(), &raw const locate_info, &raw mut locations)
        };
        if result.into_raw() < 0 {
            tracing::debug!("xrLocateHandJointsEXT {hand:?} failed: {result:?}");
            return None;
        }
        let from_controller = bool::from(locations.is_active)
            && bool::from(source.is_active)
            && source.data_source == xr::sys::HandTrackingDataSourceEXT::CONTROLLER
            && joints.iter().all(is_placed);
        from_controller.then(|| joints.map(quantize))
    }
}

/// Whether the runtime knows the joint's position and orientation.
fn is_placed(joint: &xr::sys::HandJointLocationEXT) -> bool {
    joint.location_flags.contains(
        xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID,
    )
}

fn quantize(joint: xr::sys::HandJointLocationEXT) -> HandJoint {
    let xr::Posef {
        orientation: q,
        position: p,
    } = joint.pose;
    let pose = Pose {
        orientation: [q.x, q.y, q.z, q.w],
        position: [p.x, p.y, p.z],
    };
    HandJoint::new(&pose, joint.radius)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joint(location_flags: xr::SpaceLocationFlags) -> xr::sys::HandJointLocationEXT {
        xr::sys::HandJointLocationEXT {
            location_flags,
            pose: xr::Posef {
                orientation: xr::Quaternionf {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    w: 1.0,
                },
                position: xr::Vector3f {
                    x: 0.0123,
                    y: -0.05,
                    z: 0.1,
                },
            },
            radius: 0.008,
        }
    }

    #[test]
    fn a_joint_needs_position_and_orientation() {
        let valid =
            xr::SpaceLocationFlags::ORIENTATION_VALID | xr::SpaceLocationFlags::POSITION_VALID;
        assert!(is_placed(&joint(valid)));
        assert!(!is_placed(&joint(
            xr::SpaceLocationFlags::ORIENTATION_VALID
        )));
        assert!(!is_placed(&joint(xr::SpaceLocationFlags::POSITION_VALID)));
    }

    #[test]
    fn joints_are_sent_in_tenths_of_a_millimeter() {
        assert_eq!(
            quantize(joint(xr::SpaceLocationFlags::EMPTY)),
            HandJoint {
                position: [123, -500, 1000],
                orientation: [0, 0, 0, 32_767],
                radius: 80,
            }
        );
    }
}
