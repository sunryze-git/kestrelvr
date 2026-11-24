//! Per-frame stage timestamps and a periodic latency summary in the log.

use std::fmt;
use std::time::Duration;

use kestrel_transport::{Eye, ServerSession};
use tracing::info;

use crate::microphone;
use crate::pacing::SentFrame;

/// How often the summary is logged.
const REPORT_INTERVAL_NS: u64 = 5_000_000_000;

/// Sent frames remembered per eye, to match client feedback by frame index.
/// Feedback arrives within a few frames, so this covers well over a second.
const SENT_FRAMES: usize = 256;

/// Samples per series that fit a window without growing: both eyes at 120 Hz.
const WINDOW_SAMPLES: usize = 2 * 120 * 5;

/// When one eye of one frame passed each server stage, on the monotonic
/// clock in nanoseconds.
#[derive(Debug, Clone, Copy)]
pub struct EyeFrame {
    pub eye: Eye,
    pub frame_index: u32,
    /// Monado handed the frame to the session.
    pub commit_ns: u64,
    /// The display time the app rendered the frame for.
    pub display_ns: u64,
    pub keyframe: bool,
    pub encode_start_ns: u64,
    pub encode_end_ns: u64,
    /// The last datagram of the frame was sent.
    pub send_done_ns: u64,
    /// GPU time of the encode, if the queue has timestamps.
    pub gpu_encode: Option<Duration>,
    pub bytes: usize,
    /// The encoder's bitrate for the frame.
    pub bitrate_bps: u64,
}

/// When the client passed its stages for one frame, converted to the
/// server's monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClientTimes {
    /// Every shard needed was received and the frame reassembled.
    pub received_ns: Option<u64>,
    pub decode_start_ns: Option<u64>,
    pub decode_end_ns: Option<u64>,
    /// Rendered into the headset's swapchain image.
    pub composited_ns: Option<u64>,
}

/// Collects stage times and logs their percentiles every five seconds.
#[derive(Debug)]
pub struct Telemetry {
    window_start_ns: u64,
    frames: u32,
    bytes: u64,
    /// Sum of the encoder bitrate of every eye frame in the window.
    bitrate_sum: u64,
    eye_frames: u32,
    commit_to_encode: Vec<u64>,
    encode: [Vec<u64>; 2],
    gpu_encode: Vec<u64>,
    send: Vec<u64>,
    commit_to_sent: Vec<u64>,
    commit_to_received: Vec<u64>,
    decode: Vec<u64>,
    commit_to_decoded: Vec<u64>,
    commit_to_presented: Vec<u64>,
    audio_packets: u32,
    /// From the sink receiving a sample to the headset playing it.
    audio_latency: Vec<u64>,
    microphone_packets: u32,
    /// From the headset capturing a sample to the microphone source
    /// playing it.
    microphone_latency: Vec<u64>,
    /// Recently sent frames by frame index, a ring per eye.
    sent: [[Option<(u32, SentFrame)>; SENT_FRAMES]; 2],
}

impl Telemetry {
    #[must_use]
    pub fn new(now_ns: u64) -> Self {
        let samples = || Vec::with_capacity(WINDOW_SAMPLES);
        Self {
            window_start_ns: now_ns,
            frames: 0,
            bytes: 0,
            bitrate_sum: 0,
            eye_frames: 0,
            commit_to_encode: samples(),
            encode: [samples(), samples()],
            gpu_encode: samples(),
            send: samples(),
            commit_to_sent: samples(),
            commit_to_received: samples(),
            decode: samples(),
            commit_to_decoded: samples(),
            commit_to_presented: samples(),
            audio_packets: 0,
            audio_latency: Vec::new(),
            microphone_packets: 0,
            microphone_latency: Vec::new(),
            sent: [[None; SENT_FRAMES]; 2],
        }
    }

    pub fn record(&mut self, frame: &EyeFrame) {
        let eye = frame.eye as usize;
        if frame.eye == Eye::Left {
            self.frames += 1;
        }
        self.bytes += frame.bytes as u64;
        self.bitrate_sum += frame.bitrate_bps;
        self.eye_frames += 1;
        self.commit_to_encode
            .push(frame.encode_start_ns.saturating_sub(frame.commit_ns));
        self.encode[eye].push(frame.encode_end_ns.saturating_sub(frame.encode_start_ns));
        if let Some(gpu) = frame.gpu_encode {
            self.gpu_encode
                .push(u64::try_from(gpu.as_nanos()).unwrap_or(u64::MAX));
        }
        self.send
            .push(frame.send_done_ns.saturating_sub(frame.encode_end_ns));
        self.commit_to_sent
            .push(frame.send_done_ns.saturating_sub(frame.commit_ns));

        self.sent[eye][frame.frame_index as usize % SENT_FRAMES] = Some((
            frame.frame_index,
            SentFrame {
                commit_ns: frame.commit_ns.cast_signed(),
                display_ns: frame.display_ns.cast_signed(),
                keyframe: frame.keyframe,
            },
        ));
    }

    /// Records the client's stage times for a frame, from its feedback.
    pub fn record_client(&mut self, eye: Eye, frame_index: u32, times: ClientTimes) {
        if let (Some(start), Some(end)) = (times.decode_start_ns, times.decode_end_ns) {
            self.decode.push(end.saturating_sub(start));
        }
        let Some(commit_ns) = self.commit_ns(eye, frame_index) else {
            return;
        };
        if let Some(received_ns) = times.received_ns {
            self.commit_to_received
                .push(received_ns.saturating_sub(commit_ns));
        }
        if let Some(decoded_ns) = times.decode_end_ns {
            self.commit_to_decoded
                .push(decoded_ns.saturating_sub(commit_ns));
        }
        if let Some(composited_ns) = times.composited_ns {
            self.commit_to_presented
                .push(composited_ns.saturating_sub(commit_ns));
        }
    }

    /// Counts one audio packet sent.
    pub fn record_audio_packet(&mut self) {
        self.audio_packets += 1;
    }

    /// Records the time from the sink receiving a sample to the headset
    /// playing it, from a playback report.
    pub fn record_audio_latency(&mut self, latency_ns: u64) {
        self.audio_latency.push(latency_ns);
    }

    /// Counts one microphone packet received.
    pub fn record_microphone_packet(&mut self) {
        self.microphone_packets += 1;
    }

    /// Records the time from the headset capturing a sample to the
    /// microphone source playing it.
    pub fn record_microphone_latency(&mut self, latency_ns: u64) {
        self.microphone_latency.push(latency_ns);
    }

    /// The frame of `eye` with `frame_index`, if it was sent recently.
    #[must_use]
    pub fn sent_frame(&self, eye: Eye, frame_index: u32) -> Option<SentFrame> {
        self.sent[eye as usize][frame_index as usize % SENT_FRAMES]
            .filter(|(index, _)| *index == frame_index)
            .map(|(_, frame)| frame)
    }

    fn commit_ns(&self, eye: Eye, frame_index: u32) -> Option<u64> {
        self.sent_frame(eye, frame_index)
            .map(|frame| frame.commit_ns.cast_unsigned())
    }

    /// Logs the summary and starts a new window once five seconds have
    /// passed since the last one. Windows without frames or audio are not
    /// logged; for the others `log_rate` gets each eye's mean encoder
    /// bitrate.
    pub fn report_if_due(&mut self, now_ns: u64, log_rate: impl FnOnce(Option<u64>)) {
        let elapsed_ns = now_ns.saturating_sub(self.window_start_ns);
        if elapsed_ns < REPORT_INTERVAL_NS {
            return;
        }
        if self.frames > 0 || self.audio_packets > 0 || self.microphone_packets > 0 {
            self.log(elapsed_ns);
            log_rate(self.mean_bitrate_bps());
        }
        self.window_start_ns = now_ns;
        self.frames = 0;
        self.bytes = 0;
        self.bitrate_sum = 0;
        self.eye_frames = 0;
        self.audio_packets = 0;
        self.microphone_packets = 0;
        let [left, right] = &mut self.encode;
        for series in [
            &mut self.commit_to_encode,
            left,
            right,
            &mut self.gpu_encode,
            &mut self.send,
            &mut self.commit_to_sent,
            &mut self.commit_to_received,
            &mut self.decode,
            &mut self.commit_to_decoded,
            &mut self.commit_to_presented,
            &mut self.audio_latency,
            &mut self.microphone_latency,
        ] {
            series.clear();
        }
    }

    fn mean_bitrate_bps(&self) -> Option<u64> {
        (self.eye_frames > 0).then(|| self.bitrate_sum / u64::from(self.eye_frames))
    }

    fn log(&mut self, elapsed_ns: u64) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "frame counts and byte totals over five seconds fit an f64"
        )]
        let (fps, mbps) = {
            let seconds = elapsed_ns as f64 / 1e9;
            (
                f64::from(self.frames) / seconds,
                self.bytes as f64 * 8.0 / seconds / 1e6,
            )
        };
        info!(
            fps = format_args!("{fps:.1}"),
            mbit_per_s = format_args!("{mbps:.2}"),
            commit_to_encode = %Percentiles::of(&mut self.commit_to_encode),
            encode_left = %Percentiles::of(&mut self.encode[0]),
            encode_right = %Percentiles::of(&mut self.encode[1]),
            gpu_encode = %Percentiles::of(&mut self.gpu_encode),
            send = %Percentiles::of(&mut self.send),
            commit_to_sent = %Percentiles::of(&mut self.commit_to_sent),
            commit_to_received = %Percentiles::of(&mut self.commit_to_received),
            decode = %Percentiles::of(&mut self.decode),
            commit_to_decoded = %Percentiles::of(&mut self.commit_to_decoded),
            commit_to_presented = %Percentiles::of(&mut self.commit_to_presented),
            audio_packets = self.audio_packets,
            audio_latency = %Percentiles::of(&mut self.audio_latency),
            microphone_packets = self.microphone_packets,
            microphone_latency = %Percentiles::of(&mut self.microphone_latency),
            "stream timing, p50/p99 in ms"
        );
    }
}

/// Logs the congestion controller's state: `bitrate_bps`, each eye's mean
/// encoder bitrate over the window, the send rate it allows, the rate the client received,
/// the loss, the parity ratio, how often the delay gradient has lowered
/// the rate, and which signals lowered it how often.
#[expect(
    clippy::cast_precision_loss,
    reason = "bitrates are far below 2^52 bit/s"
)]
pub fn log_rate(session: &ServerSession, bitrate_bps: Option<u64>) {
    let mbit = |bps: u64| format!("{:.2}", bps as f64 / 1e6);
    let none = || "-".to_owned();
    let state = session.congestion();
    info!(
        bitrate_mbit_per_s = %bitrate_bps.map_or_else(none, mbit),
        send_mbit_per_s = %state.map_or_else(none, |state| mbit(state.target_bps)),
        received_mbit_per_s = %state
            .and_then(|state| state.received_bps)
            .map_or_else(none, mbit),
        loss_percent = %state.map_or_else(none, |state| format!("{:.2}", state.loss * 100.0)),
        parity = format_args!("{:.3}", session.parity_ratio()),
        decreases = state.map_or(0, |state| state.decreases),
        causes = %state.map_or_else(none, |state| {
            let causes = state.causes;
            format!("trend:{},queue:{},loss:{}", causes.trend, causes.queue, causes.loss)
        }),
        "stream rate, each eye's encoder bitrate"
    );
}

/// p50 and p99 of a set of nanosecond durations.
#[derive(Debug, PartialEq)]
struct Percentiles(Option<(u64, u64)>);

impl Percentiles {
    fn of(samples: &mut [u64]) -> Self {
        samples.sort_unstable();
        let at = |percent: usize| samples[(samples.len() - 1) * percent / 100];
        Self((!samples.is_empty()).then(|| (at(50), at(99))))
    }
}

impl fmt::Display for Percentiles {
    #[expect(
        clippy::cast_precision_loss,
        reason = "durations below an hour are exact enough in an f64"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some((p50, p99)) => write!(f, "{:.2}/{:.2}", p50 as f64 / 1e6, p99 as f64 / 1e6),
            None => f.write_str("-"),
        }
    }
}

/// Logs the microphone's jitter buffer: its level, its rate against the
/// headset's clock and what became of the packets so far.
pub fn log_microphone() {
    let Some(stats) = microphone::stats() else {
        return;
    };
    info!(
        buffer_ms = format_args!("{:.1}", stats.level_ms),
        rate_ppm = format_args!("{:+.0}", (stats.rate - 1.0) * 1e6),
        received = stats.received,
        concealed = stats.concealed,
        late = stats.late,
        underruns = stats.underruns,
        skipped = stats.skipped,
        playing = stats.playing,
        "microphone"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(eye: Eye, frame_index: u32, commit_ns: u64) -> EyeFrame {
        EyeFrame {
            eye,
            frame_index,
            commit_ns,
            display_ns: commit_ns + 20_000_000,
            keyframe: false,
            encode_start_ns: commit_ns + 100_000,
            encode_end_ns: commit_ns + 2_000_000,
            send_done_ns: commit_ns + 2_500_000,
            gpu_encode: Some(Duration::from_micros(1500)),
            bytes: 10_000,
            bitrate_bps: 50_000_000,
        }
    }

    fn decoded(start_ns: u64, end_ns: u64) -> ClientTimes {
        ClientTimes {
            received_ns: None,
            decode_start_ns: Some(start_ns),
            decode_end_ns: Some(end_ns),
            composited_ns: None,
        }
    }

    #[test]
    fn percentiles_pick_the_nearest_rank_below() {
        let mut samples: Vec<u64> = (1..=100).rev().collect();
        assert_eq!(Percentiles::of(&mut samples), Percentiles(Some((50, 99))));
        assert_eq!(Percentiles::of(&mut [7]), Percentiles(Some((7, 7))));
        assert_eq!(Percentiles::of(&mut []).to_string(), "-");
        assert_eq!(
            Percentiles(Some((1_500_000, 12_250_000))).to_string(),
            "1.50/12.25"
        );
    }

    #[test]
    fn feedback_is_matched_to_the_commit_of_its_frame_and_eye() {
        let mut telemetry = Telemetry::new(0);
        telemetry.record(&frame(Eye::Left, 7, 1_000_000));
        telemetry.record(&frame(Eye::Right, 7, 1_200_000));
        telemetry.record_client(Eye::Right, 7, decoded(8_000_000, 9_200_000));
        telemetry.record_client(
            Eye::Left,
            7,
            ClientTimes {
                received_ns: Some(4_000_000),
                composited_ns: Some(10_000_000),
                ..ClientTimes::default()
            },
        );
        // Unknown and overwritten frame indexes count only for decode time.
        telemetry.record_client(Eye::Left, 8, decoded(8_500_000, 9_000_000));
        let wrapped = 7 + u32::try_from(SENT_FRAMES).unwrap();
        telemetry.record(&frame(Eye::Left, wrapped, 2_000_000));
        telemetry.record_client(Eye::Left, 7, decoded(8_000_000, 9_000_000));

        assert_eq!(telemetry.commit_to_decoded, [8_000_000]);
        assert_eq!(telemetry.commit_to_received, [3_000_000]);
        assert_eq!(telemetry.commit_to_presented, [9_000_000]);
        assert_eq!(telemetry.decode, [1_200_000, 500_000, 1_000_000]);
        assert_eq!(telemetry.frames, 2);
    }

    #[test]
    fn report_starts_a_new_window_but_keeps_sent_frames() {
        let mut telemetry = Telemetry::new(0);
        telemetry.record(&frame(Eye::Left, 1, 1_000_000));
        telemetry.report_if_due(REPORT_INTERVAL_NS - 1, |_| {});
        assert_eq!(telemetry.frames, 1);
        telemetry.report_if_due(REPORT_INTERVAL_NS, |_| {});
        assert_eq!(telemetry.frames, 0);
        assert_eq!(telemetry.commit_to_sent, Vec::<u64>::new());
        telemetry.record_client(Eye::Left, 1, decoded(4_000_000, 5_000_000));
        assert_eq!(telemetry.commit_to_decoded, [4_000_000]);
    }
}
