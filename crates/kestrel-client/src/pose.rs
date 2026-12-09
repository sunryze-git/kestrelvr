use kestrel_proto::control::TrackingSet;
use kestrel_proto::input::{Haptics, InputRecord};

/// Where head and controller tracking comes from, and where controller
/// haptics go: OpenXR space locations and actions on a headset, a script,
/// the mouse or the keyboard on the desktop.
pub trait PoseSource {
    /// Appends the head pose, and controller poses and inputs where the
    /// source has them, located at `time` (`XrTime`). The client sends them
    /// to the server in one datagram, leaving out controller records the
    /// session did not agree to.
    fn sample(&mut self, time: i64, records: &mut Vec<InputRecord>);

    /// Starts or stops a vibration the server asked for. The default
    /// ignores it, for sources without controllers.
    fn haptics(&mut self, haptics: &Haptics) {
        let _ = haptics;
    }
}

/// Whether the session's tracking set lets the client send `record`
/// (protocol.md section 4.5).
pub(crate) fn is_agreed(record: &InputRecord, tracking: TrackingSet) -> bool {
    match record {
        InputRecord::HeadPose(_) => true,
        InputRecord::ControllerPose(_) => tracking.contains(TrackingSet::CONTROLLER_POSE),
        InputRecord::ControllerInput(_) => tracking.contains(TrackingSet::CONTROLLER_INPUT),
        InputRecord::EyeGaze(_) => tracking.contains(TrackingSet::EYE_GAZE),
        InputRecord::FingerCurls(_) => tracking.contains(TrackingSet::FINGER_CURLS),
        InputRecord::Haptics(_) => false,
    }
}
