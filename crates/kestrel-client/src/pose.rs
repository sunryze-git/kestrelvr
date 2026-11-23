use kestrel_proto::input::InputRecord;

/// Where head and controller tracking comes from: OpenXR space locations
/// on a headset, a script or the mouse on the desktop.
pub trait PoseSource {
    /// Appends the head pose, and controller poses and inputs where the
    /// source has them, located at `time` (`XrTime`). The client sends them
    /// to the server in one datagram.
    fn sample(&mut self, time: i64, records: &mut Vec<InputRecord>);
}
