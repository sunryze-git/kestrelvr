//! Controller hand tracking through `XR_EXT_hand_tracking` and
//! `XR_EXT_hand_tracking_data_source`.

use std::ptr;

use kestrel_proto::Hand;
use kestrel_proto::input::{FingerCurlFlags, FingerCurls};
use openxr as xr;
use xr::sys::Handle as _;

use super::fingers;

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

    /// The finger curls record of `hand` at `time`, if it has one: active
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
    ) -> Option<FingerCurls> {
        let curls = if trackable {
            self.curls(instance, hand, grip, xr::Time::from_nanos(time))
        } else {
            None
        };
        let sent_active = &mut self.sent_active[hand as usize];
        if curls.is_none() && !*sent_active {
            return None;
        }
        *sent_active = curls.is_some();
        Some(FingerCurls {
            time,
            hand,
            flags: if curls.is_some() {
                FingerCurlFlags::ACTIVE
            } else {
                FingerCurlFlags::empty()
            },
            curls: curls.unwrap_or_default(),
        })
    }

    /// The finger curls of `hand` at `at`, from its joints located in its
    /// controller's `grip` space, or `None` unless the runtime tracks the
    /// hand from the controller.
    fn curls(
        &self,
        instance: &xr::Instance,
        hand: Hand,
        grip: &xr::Space,
        at: xr::Time,
    ) -> Option<[u16; 5]> {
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
            && joints.iter().all(|joint| {
                joint
                    .location_flags
                    .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
            });
        from_controller.then(|| fingers::curls(&joints))
    }
}
