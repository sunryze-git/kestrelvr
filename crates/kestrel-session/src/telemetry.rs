//! Per-frame stage timestamps, a periodic latency summary in the log, and
//! the statistics the session sends kestrel-server about once a second.

use std::fmt;
use std::mem;
use std::time::Duration;

use kestrel_session_link::{Stage, StageLatency};
use kestrel_transport::{CongestionState, Eye, ServerSession};
use tracing::info;

use crate::microphone;
use crate::pacing::SentFrame;

/// How often the summary is logged.
pub(crate) const REPORT_INTERVAL_NS: u64 = 5_000_000_000;

/// How often statistics go to kestrel-server.
pub(crate) const LIVE_INTERVAL_NS: u64 = 1_000_000_000;

/// Sent frames remembered per eye, to match client feedback by frame index.
/// Feedback arrives within a few frames, so this covers well over a second.
const SENT_FRAMES: usize = 256;

/// Samples per series that fit a second without growing: both eyes at
/// 120 Hz.
const SAMPLES_PER_SECOND: usize = 2 * 120;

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
    /// The frame references an older frame than the one before it, to
    /// recover from a loss.
    pub recovers: bool,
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

/// The congestion controller's view of the link, for the statistics.
#[derive(Debug, Clone, Copy)]
pub struct LinkState {
    pub congestion: Option<CongestionState>,
    pub parity: f32,
}

impl LinkState {
    #[must_use]
    pub fn of(session: &ServerSession) -> Self {
        Self {
            congestion: session.congestion(),
            parity: session.parity_ratio(),
        }
    }
}

/// Collects stage times, logs their percentiles every five seconds and
/// summarizes them for kestrel-server every second.
#[derive(Debug)]
pub struct Telemetry {
    log: Window,
    live: Window,
    recovery_requests: u64,
    recovery_frames: u64,
    keyframes: u64,
    /// Recently sent frames by frame index, a ring per eye.
    sent: [[Option<(u32, SentFrame)>; SENT_FRAMES]; 2],
}

/// Stage times and counts over one window. Durations are in nanoseconds.
#[derive(Debug)]
struct Window {
    start_ns: u64,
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
}

/// Reusable buffers owned by the event thread so periodic sorting, formatting
/// and logging run outside the [`Telemetry`] mutex.
#[derive(Debug)]
pub(crate) struct FlushBuffers {
    log: Window,
    live: Window,
}

impl FlushBuffers {
    pub(crate) fn new(now_ns: u64) -> Self {
        Self {
            log: Window::new(now_ns, SAMPLES_PER_SECOND * 5),
            live: Window::new(now_ns, SAMPLES_PER_SECOND),
        }
    }
}

/// Snapshot of a due telemetry flush taken under the [`Telemetry`] mutex so
/// percentiles, congestion queries and logging run without holding the lock.
pub(crate) struct DueFlush<'a> {
    log_elapsed_ns: Option<u64>,
    live_elapsed_ns: Option<u64>,
    recovery_requests: u64,
    recovery_frames: u64,
    keyframes: u64,
    buffers: &'a mut FlushBuffers,
}

impl DueFlush<'_> {
    pub(crate) fn finish(
        self,
        log_rate: impl FnOnce(Option<u64>),
        link: impl FnOnce() -> LinkState,
    ) -> Option<kestrel_session_link::Telemetry> {
        if let Some(elapsed_ns) = self.log_elapsed_ns {
            let log = &mut self.buffers.log;
            if log.frames > 0 || log.audio_packets > 0 || log.microphone_packets > 0 {
                log.log(elapsed_ns);
                log_rate(log.mean_bitrate_bps());
            }
        }
        let elapsed_ns = self.live_elapsed_ns?;
        let link = link();
        let window = &mut self.buffers.live;
        let (frame_rate, video_mbps) = window.rates(elapsed_ns);
        let congestion = link.congestion;
        Some(kestrel_session_link::Telemetry {
            frame_rate,
            video_mbps,
            encoder_mbps: window.mean_bitrate_bps().map(mbit),
            send_rate_mbps: congestion.map(|state| mbit(state.target_bps)),
            received_mbps: congestion.and_then(|state| state.received_bps.map(mbit)),
            loss_percent: congestion.map(|state| state.loss * 100.0),
            parity: f64::from(link.parity),
            rate_decreases: congestion.map_or(0, |state| state.decreases),
            recovery_requests: self.recovery_requests,
            recovery_frames: self.recovery_frames,
            keyframes: self.keyframes,
            latency: window.latency(),
        })
    }
}

impl Telemetry {
    #[must_use]
    pub fn new(now_ns: u64) -> Self {
        Self {
            log: Window::new(now_ns, SAMPLES_PER_SECOND * 5),
            live: Window::new(now_ns, SAMPLES_PER_SECOND),
            recovery_requests: 0,
            recovery_frames: 0,
            keyframes: 0,
            sent: [[None; SENT_FRAMES]; 2],
        }
    }

    pub fn record(&mut self, frame: &EyeFrame) {
        self.log.record(frame);
        self.live.record(frame);
        self.keyframes += u64::from(frame.keyframe);
        self.recovery_frames += u64::from(frame.recovers);
        self.sent[frame.eye as usize][frame.frame_index as usize % SENT_FRAMES] = Some((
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
        let commit_ns = self.commit_ns(eye, frame_index);
        self.log.record_client(times, commit_ns);
        self.live.record_client(times, commit_ns);
    }

    /// Counts one audio packet sent.
    pub fn record_audio_packet(&mut self) {
        self.log.audio_packets += 1;
        self.live.audio_packets += 1;
    }

    /// Records the time from the sink receiving a sample to the headset
    /// playing it, from a playback report.
    pub fn record_audio_latency(&mut self, latency_ns: u64) {
        self.log.audio_latency.push(latency_ns);
        self.live.audio_latency.push(latency_ns);
    }

    /// Counts one microphone packet received.
    pub fn record_microphone_packet(&mut self) {
        self.log.microphone_packets += 1;
        self.live.microphone_packets += 1;
    }

    /// Records the time from the headset capturing a sample to the
    /// microphone source playing it.
    pub fn record_microphone_latency(&mut self, latency_ns: u64) {
        self.log.microphone_latency.push(latency_ns);
        self.live.microphone_latency.push(latency_ns);
    }

    /// Counts one recovery request from the headset.
    pub fn record_recovery_request(&mut self) {
        self.recovery_requests += 1;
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

    /// Swaps out whichever periodic windows are due at `now_ns` into `buffers`,
    /// returning a flush handle to process after releasing the mutex.
    pub(crate) fn take_due<'a>(
        &mut self,
        now_ns: u64,
        buffers: &'a mut FlushBuffers,
    ) -> Option<DueFlush<'a>> {
        let log_elapsed = now_ns.saturating_sub(self.log.start_ns);
        let log_elapsed_ns = (log_elapsed >= REPORT_INTERVAL_NS).then(|| {
            buffers.log.clear(now_ns);
            mem::swap(&mut self.log, &mut buffers.log);
            log_elapsed
        });
        let live_elapsed = now_ns.saturating_sub(self.live.start_ns);
        let live_elapsed_ns = (live_elapsed >= LIVE_INTERVAL_NS).then(|| {
            buffers.live.clear(now_ns);
            mem::swap(&mut self.live, &mut buffers.live);
            live_elapsed
        });
        if log_elapsed_ns.is_none() && live_elapsed_ns.is_none() {
            return None;
        }
        Some(DueFlush {
            log_elapsed_ns,
            live_elapsed_ns,
            recovery_requests: self.recovery_requests,
            recovery_frames: self.recovery_frames,
            keyframes: self.keyframes,
            buffers,
        })
    }

    pub(crate) fn next_due_ns(&self) -> u64 {
        self.log
            .start_ns
            .saturating_add(REPORT_INTERVAL_NS)
            .min(self.live.start_ns.saturating_add(LIVE_INTERVAL_NS))
    }

    /// Logs the summary and starts a new window once five seconds have
    /// passed since the last one. Windows without frames or audio are not
    /// logged; for the others `log_rate` gets each eye's mean encoder
    /// bitrate.
    pub fn report_if_due(&mut self, now_ns: u64, log_rate: impl FnOnce(Option<u64>)) {
        let elapsed_ns = now_ns.saturating_sub(self.log.start_ns);
        if elapsed_ns < REPORT_INTERVAL_NS {
            return;
        }
        if self.log.frames > 0 || self.log.audio_packets > 0 || self.log.microphone_packets > 0 {
            self.log.log(elapsed_ns);
            log_rate(self.log.mean_bitrate_bps());
        }
        self.log.clear(now_ns);
    }

    /// The statistics of the last second, and a new window, once a second
    /// has passed since the last call that returned them.
    pub fn live_if_due(
        &mut self,
        now_ns: u64,
        link: impl FnOnce() -> LinkState,
    ) -> Option<kestrel_session_link::Telemetry> {
        let elapsed_ns = now_ns.saturating_sub(self.live.start_ns);
        if elapsed_ns < LIVE_INTERVAL_NS {
            return None;
        }
        let link = link();
        let window = &mut self.live;
        let (frame_rate, video_mbps) = window.rates(elapsed_ns);
        let congestion = link.congestion;
        let telemetry = kestrel_session_link::Telemetry {
            frame_rate,
            video_mbps,
            encoder_mbps: window.mean_bitrate_bps().map(mbit),
            send_rate_mbps: congestion.map(|state| mbit(state.target_bps)),
            received_mbps: congestion.and_then(|state| state.received_bps.map(mbit)),
            loss_percent: congestion.map(|state| state.loss * 100.0),
            parity: f64::from(link.parity),
            rate_decreases: congestion.map_or(0, |state| state.decreases),
            recovery_requests: self.recovery_requests,
            recovery_frames: self.recovery_frames,
            keyframes: self.keyframes,
            latency: window.latency(),
        };
        window.clear(now_ns);
        Some(telemetry)
    }
}

impl Window {
    fn new(now_ns: u64, capacity: usize) -> Self {
        let samples = || Vec::with_capacity(capacity);
        Self {
            start_ns: now_ns,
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
        }
    }

    fn record(&mut self, frame: &EyeFrame) {
        if frame.eye == Eye::Left {
            self.frames += 1;
        }
        self.bytes += frame.bytes as u64;
        self.bitrate_sum += frame.bitrate_bps;
        self.eye_frames += 1;
        self.commit_to_encode
            .push(frame.encode_start_ns.saturating_sub(frame.commit_ns));
        self.encode[frame.eye as usize]
            .push(frame.encode_end_ns.saturating_sub(frame.encode_start_ns));
        if let Some(gpu) = frame.gpu_encode {
            self.gpu_encode
                .push(u64::try_from(gpu.as_nanos()).unwrap_or(u64::MAX));
        }
        self.send
            .push(frame.send_done_ns.saturating_sub(frame.encode_end_ns));
        self.commit_to_sent
            .push(frame.send_done_ns.saturating_sub(frame.commit_ns));
    }

    /// Records the client's stage times for a frame committed at
    /// `commit_ns`, if it is known.
    fn record_client(&mut self, times: ClientTimes, commit_ns: Option<u64>) {
        if let (Some(start), Some(end)) = (times.decode_start_ns, times.decode_end_ns) {
            self.decode.push(end.saturating_sub(start));
        }
        let Some(commit_ns) = commit_ns else {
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

    fn clear(&mut self, now_ns: u64) {
        self.start_ns = now_ns;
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

    /// Frames per second and Mbit/s of video over `elapsed_ns`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "frame counts and byte totals over five seconds fit an f64"
    )]
    fn rates(&self, elapsed_ns: u64) -> (f64, f64) {
        let seconds = elapsed_ns as f64 / 1e9;
        (
            f64::from(self.frames) / seconds,
            self.bytes as f64 * 8.0 / seconds / 1e6,
        )
    }

    /// p50 and p99 of each stage with samples, both eyes' encodes as one.
    fn latency(&mut self) -> Vec<StageLatency> {
        let mut encode = [self.encode[0].as_slice(), self.encode[1].as_slice()].concat();
        [
            (Stage::CommitToEncode, &mut self.commit_to_encode),
            (Stage::Encode, &mut encode),
            (Stage::GpuEncode, &mut self.gpu_encode),
            (Stage::Send, &mut self.send),
            (Stage::CommitToSent, &mut self.commit_to_sent),
            (Stage::CommitToReceived, &mut self.commit_to_received),
            (Stage::Decode, &mut self.decode),
            (Stage::CommitToDecoded, &mut self.commit_to_decoded),
            (Stage::CommitToPresented, &mut self.commit_to_presented),
            (Stage::Audio, &mut self.audio_latency),
            (Stage::Microphone, &mut self.microphone_latency),
        ]
        .into_iter()
        .filter_map(|(stage, samples)| {
            let (p50, p99) = Percentiles::of(samples).0?;
            Some(StageLatency {
                stage,
                p50_ms: millis(p50),
                p99_ms: millis(p99),
            })
        })
        .collect()
    }

    fn log(&mut self, elapsed_ns: u64) {
        let (fps, mbps) = self.rates(elapsed_ns);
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

#[expect(
    clippy::cast_precision_loss,
    reason = "bitrates are far below 2^52 bit/s"
)]
fn mbit(bps: u64) -> f64 {
    bps as f64 / 1e6
}

#[expect(
    clippy::cast_precision_loss,
    reason = "durations below an hour are exact enough in an f64"
)]
fn millis(ns: u64) -> f64 {
    ns as f64 / 1e6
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
            recovers: false,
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

        assert_eq!(telemetry.log.commit_to_decoded, [8_000_000]);
        assert_eq!(telemetry.log.commit_to_received, [3_000_000]);
        assert_eq!(telemetry.log.commit_to_presented, [9_000_000]);
        assert_eq!(telemetry.log.decode, [1_200_000, 500_000, 1_000_000]);
        assert_eq!(telemetry.log.frames, 2);
    }

    #[test]
    fn report_starts_a_new_window_but_keeps_sent_frames() {
        let mut telemetry = Telemetry::new(0);
        telemetry.record(&frame(Eye::Left, 1, 1_000_000));
        telemetry.report_if_due(REPORT_INTERVAL_NS - 1, |_| {});
        assert_eq!(telemetry.log.frames, 1);
        telemetry.report_if_due(REPORT_INTERVAL_NS, |_| {});
        assert_eq!(telemetry.log.frames, 0);
        assert_eq!(telemetry.log.commit_to_sent, Vec::<u64>::new());
        telemetry.record_client(Eye::Left, 1, decoded(4_000_000, 5_000_000));
        assert_eq!(telemetry.log.commit_to_decoded, [4_000_000]);
    }

    fn link_state() -> LinkState {
        LinkState {
            congestion: Some(CongestionState {
                target_bps: 120_000_000,
                received_bps: Some(98_000_000),
                loss: 0.0025,
                decreases: 3,
                causes: kestrel_transport::CutCauses::default(),
            }),
            parity: 0.1,
        }
    }

    #[test]
    fn live_statistics_cover_one_second_and_count_recoveries_throughout() {
        let mut telemetry = Telemetry::new(0);
        for index in 0..90 {
            let commit_ns = u64::from(index) * 11_000_000;
            for eye in [Eye::Left, Eye::Right] {
                let mut eye_frame = frame(eye, index, commit_ns);
                eye_frame.keyframe = index == 0;
                eye_frame.recovers = index == 40 && eye == Eye::Right;
                telemetry.record(&eye_frame);
            }
            telemetry.record_client(
                Eye::Left,
                index,
                decoded(commit_ns + 3_000_000, commit_ns + 4_000_000),
            );
        }
        telemetry.record_recovery_request();
        assert_eq!(telemetry.live_if_due(999_999_999, || unreachable!()), None);

        let live = telemetry
            .live_if_due(LIVE_INTERVAL_NS, link_state)
            .expect("a second has passed");
        assert!((live.frame_rate - 90.0).abs() < 1e-9);
        assert!((live.video_mbps - 14.4).abs() < 1e-9);
        assert_eq!(live.encoder_mbps, Some(50.0));
        assert_eq!(live.send_rate_mbps, Some(120.0));
        assert_eq!(live.received_mbps, Some(98.0));
        assert_eq!(live.loss_percent, Some(0.25));
        assert_eq!(live.rate_decreases, 3);
        assert_eq!(
            (live.recovery_requests, live.recovery_frames, live.keyframes),
            (1, 1, 2)
        );
        let stages: Vec<Stage> = live.latency.iter().map(|stage| stage.stage).collect();
        assert_eq!(
            stages,
            [
                Stage::CommitToEncode,
                Stage::Encode,
                Stage::GpuEncode,
                Stage::Send,
                Stage::CommitToSent,
                Stage::Decode,
                Stage::CommitToDecoded,
            ]
        );
        assert_eq!(
            live.latency[6],
            StageLatency {
                stage: Stage::CommitToDecoded,
                p50_ms: 4.0,
                p99_ms: 4.0,
            }
        );

        let quiet = telemetry
            .live_if_due(2 * LIVE_INTERVAL_NS, link_state)
            .expect("another second has passed");
        assert!(quiet.frame_rate.abs() < f64::EPSILON);
        assert_eq!(quiet.encoder_mbps, None);
        assert_eq!(quiet.latency, []);
        assert_eq!(quiet.keyframes, 2);
        assert_eq!(telemetry.log.frames, 90);
    }

    #[test]
    fn microphone_latency_reaches_the_log_and_the_live_statistics() {
        let mut telemetry = Telemetry::new(0);
        telemetry.record_microphone_packet();
        telemetry.record_microphone_latency(42_500_000);
        assert_eq!(telemetry.log.microphone_packets, 1);
        let live = telemetry
            .live_if_due(LIVE_INTERVAL_NS, link_state)
            .expect("a second has passed");
        assert_eq!(
            live.latency,
            [StageLatency {
                stage: Stage::Microphone,
                p50_ms: 42.5,
                p99_ms: 42.5,
            }]
        );
        assert_eq!(telemetry.log.microphone_latency, [42_500_000]);
    }

    #[test]
    fn take_due_flushes_outside_the_lock_with_the_same_statistics() {
        let mut telemetry = Telemetry::new(0);
        let mut buffers = FlushBuffers::new(0);
        assert_eq!(telemetry.next_due_ns(), LIVE_INTERVAL_NS);

        for index in 0..90 {
            let commit_ns = u64::from(index) * 11_000_000;
            for eye in [Eye::Left, Eye::Right] {
                telemetry.record(&frame(eye, index, commit_ns));
            }
        }
        assert!(
            telemetry
                .take_due(LIVE_INTERVAL_NS - 1, &mut buffers)
                .is_none()
        );

        let due = telemetry
            .take_due(LIVE_INTERVAL_NS, &mut buffers)
            .expect("live window due");
        assert_eq!(telemetry.next_due_ns(), 2 * LIVE_INTERVAL_NS);
        // The live window was swapped out; the 5-second log window is untouched.
        assert_eq!(telemetry.live.frames, 0);
        assert_eq!(telemetry.log.frames, 90);

        let mut rate_logged = false;
        let live = due
            .finish(|_| rate_logged = true, link_state)
            .expect("live statistics");
        assert!(!rate_logged);
        assert!((live.frame_rate - 90.0).abs() < 1e-9);
        assert_eq!(live.encoder_mbps, Some(50.0));

        // At 5 seconds, both the log and live windows flush.
        let due = telemetry
            .take_due(REPORT_INTERVAL_NS, &mut buffers)
            .expect("report and live windows due");
        let mut logged_bitrate = None;
        let live = due.finish(|bitrate| logged_bitrate = bitrate, link_state);
        assert_eq!(logged_bitrate, Some(50_000_000));
        assert!(live.is_some());
        assert_eq!(telemetry.log.frames, 0);
    }
}
