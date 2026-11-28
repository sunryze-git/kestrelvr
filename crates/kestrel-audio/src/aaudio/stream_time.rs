//! Device delays and sample layout of the AAudio streams, apart from AAudio
//! itself so that they are tested on the host.

use crate::{CHANNELS, SAMPLE_RATE};

/// A frame of a stream and when it passed the device, on `CLOCK_MONOTONIC`
/// in nanoseconds: what `AAudioStream_getTimestamp` reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameTime {
    pub frame: i64,
    pub time_ns: i64,
}

impl FrameTime {
    /// When `frame` passes the device, at the stream's 48 kHz.
    pub fn time_of(self, frame: i64) -> i64 {
        self.time_ns + frames_to_ns(frame - self.frame)
    }
}

/// Signed duration of `frames` at 48 kHz in nanoseconds.
fn frames_to_ns(frames: i64) -> i64 {
    let ns = i128::from(frames) * 1_000_000_000 / i128::from(SAMPLE_RATE);
    i64::try_from(ns).unwrap_or(if ns < 0 { i64::MIN } else { i64::MAX })
}

/// How long the first frame of an output callback's buffer takes to play,
/// from `now_ns`. `written` is the stream's frame count before the buffer,
/// which is the buffer's first frame. Without a timestamp, which AAudio
/// gives only some time after the stream starts, the frames the stream
/// buffers stand in for the delay.
pub(crate) fn output_delay_ns(
    timestamp: Option<FrameTime>,
    written: i64,
    buffered_frames: i64,
    now_ns: i64,
) -> i64 {
    timestamp.map_or_else(
        || frames_to_ns(buffered_frames),
        |timestamp| timestamp.time_of(written) - now_ns,
    )
}

/// Finds the first frame of an input callback's buffer from the stream's
/// frames read inside the callback. AAudio may count the buffer as read
/// before the callback runs: its MMAP path is expected to read the buffer
/// first (`AudioStreamInternalCapture::callbackLoop` in AOSP), and neither
/// order is verified on the Quest. A stream's first callback tells the two
/// apart, since the count there is either 0 or the buffer's length.
#[derive(Debug, Default)]
pub(crate) struct FirstReadFrame {
    counts_buffer: Option<bool>,
}

impl FirstReadFrame {
    /// The first frame of a buffer of `frames` frames, given the stream's
    /// frames `read` inside its callback.
    pub fn of(&mut self, read: i64, frames: i64) -> i64 {
        let counts_buffer = *self
            .counts_buffer
            .get_or_insert(frames > 0 && read >= frames);
        if counts_buffer { read - frames } else { read }
    }
}

/// How long ago the first frame of an input callback's buffer was
/// captured, from `now_ns`. `read` is that frame, from [`FirstReadFrame`].
/// Without a timestamp, the buffer's frames are taken as captured just
/// before the callback.
pub(crate) fn input_delay_ns(
    timestamp: Option<FrameTime>,
    read: i64,
    callback_frames: i64,
    now_ns: i64,
) -> i64 {
    timestamp.map_or_else(
        || frames_to_ns(callback_frames),
        |timestamp| now_ns - timestamp.time_of(read),
    )
}

/// Writes `input`, interleaved samples of `channels` channels, into
/// `output` as interleaved stereo: a mono input fills both channels, and of
/// more than two channels the first two are kept. Converts as many frames
/// as both hold and returns that count.
pub(crate) fn to_stereo(input: &[f32], channels: usize, output: &mut [f32]) -> usize {
    if channels == 0 {
        return 0;
    }
    let mut frames = 0;
    for (out, frame) in output
        .as_chunks_mut::<CHANNELS>()
        .0
        .iter_mut()
        .zip(input.chunks_exact(channels))
    {
        out[0] = frame[0];
        out[1] = frame.get(1).copied().unwrap_or(frame[0]);
        frames += 1;
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANCHOR: FrameTime = FrameTime {
        frame: 48_000,
        time_ns: 5_000_000_000,
    };

    #[test]
    fn a_frame_time_counts_from_the_timestamp_at_48_khz() {
        assert_eq!(ANCHOR.time_of(48_000), 5_000_000_000);
        assert_eq!(ANCHOR.time_of(48_480), 5_010_000_000);
        assert_eq!(ANCHOR.time_of(47_520), 4_990_000_000);
    }

    #[test]
    fn output_delay_is_the_time_until_the_written_frame_plays() {
        // 960 frames written beyond the frame the device plays at 5 s.
        assert_eq!(
            output_delay_ns(Some(ANCHOR), 48_960, 0, 5_005_000_000),
            15_000_000
        );
    }

    #[test]
    fn output_delay_without_a_timestamp_is_the_buffered_frames() {
        assert_eq!(output_delay_ns(None, 0, 192, 1), 4_000_000);
    }

    #[test]
    fn input_delay_is_the_time_since_the_read_frame_was_captured() {
        // The device captured frame 48 480 at 5.01 s; the callback runs 4 ms later.
        assert_eq!(
            input_delay_ns(Some(ANCHOR), 48_480, 0, 5_014_000_000),
            4_000_000
        );
    }

    #[test]
    fn a_count_taken_before_the_buffer_is_its_first_frame() {
        let mut first = FirstReadFrame::default();
        assert_eq!(first.of(0, 240), 0);
        assert_eq!(first.of(240, 240), 240);
        assert_eq!(first.of(480, 240), 480);
    }

    #[test]
    fn a_count_that_includes_the_buffer_is_moved_back_by_its_length() {
        let mut first = FirstReadFrame::default();
        assert_eq!(first.of(240, 240), 0);
        assert_eq!(first.of(480, 240), 240);
        assert_eq!(first.of(720, 240), 480);
    }

    #[test]
    fn input_delay_without_a_timestamp_is_the_callback_buffer() {
        assert_eq!(input_delay_ns(None, 0, 240, 1), 5_000_000);
    }

    #[test]
    fn mono_fills_both_channels() {
        let mut output = [0.0; 6];
        assert_eq!(to_stereo(&[0.1, 0.2, 0.3], 1, &mut output), 3);
        assert_eq!(output, [0.1, 0.1, 0.2, 0.2, 0.3, 0.3]);
    }

    #[test]
    fn stereo_is_copied() {
        let mut output = [0.0; 4];
        assert_eq!(to_stereo(&[0.1, 0.2, 0.3, 0.4], 2, &mut output), 2);
        assert_eq!(output, [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn extra_channels_are_dropped() {
        let mut output = [0.0; 4];
        assert_eq!(
            to_stereo(&[0.1, 0.2, 0.9, 0.3, 0.4, 0.9], 3, &mut output),
            2
        );
        assert_eq!(output, [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn conversion_stops_at_the_shorter_buffer() {
        let mut output = [0.0; 4];
        assert_eq!(to_stereo(&[0.1, 0.2, 0.3], 1, &mut output), 2);
        assert_eq!(output, [0.1, 0.1, 0.2, 0.2]);
        assert_eq!(to_stereo(&[0.5], 1, &mut output), 1);
        assert_eq!(to_stereo(&[0.5], 0, &mut output), 0);
    }
}
