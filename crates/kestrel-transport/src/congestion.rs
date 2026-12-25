//! Delay-gradient congestion control for the media the server sends
//! (architecture.md section 6), after Google Congestion Control
//! ([draft-ietf-rmcat-gcc-02](https://datatracker.ietf.org/doc/html/draft-ietf-rmcat-gcc-02))
//! and WebRTC's trendline estimator.
//!
//! The client reports the receive time of a sample of datagrams (protocol.md
//! section 7), and the server remembers when it sent each one. Datagrams are
//! grouped by send time, and the change in one-way delay from one group to
//! the next is smoothed and fitted with a line. A rising line means a queue
//! is building, and the send rate drops to 85% of the rate the client
//! receives; a flat one lets the rate grow by 8% a second. A queue that
//! filled faster than the line could show stays full with a flat delay, so
//! a one-way delay more than [`QUEUE_LIMIT_US`] above the least of the last
//! 10 s for [`QUEUE_PERSIST_US`] counts as overuse too, as does loss above
//! 10%.
//!
//! When the app gives the server less to send than the rate allows, the
//! received rate shows only what was sent. It is then scaled up by the share
//! of the rate the server used, so a light stream is cut from its rate, not
//! from what it sent, and can grow back to the most.

use std::collections::VecDeque;

use kestrel_proto::feedback::{LossReport, ReceiveSample};

/// Datagrams remembered by counter: about a second of a 100 Mbit/s stream.
const HISTORY: usize = 1 << 14;

/// Datagrams sent within this long of a group's first one join the group.
const GROUP_SPAN_US: i64 = 5_000;

/// Delay variation points the trend line is fitted to.
const TREND_WINDOW: usize = 20;

/// Weight of the previous smoothed delay.
const SMOOTHING: f64 = 0.9;

/// Scales the trend before it is compared with the threshold.
const TREND_GAIN: f64 = 4.0;

/// The trend's scale grows with the number of deltas up to this many.
const TREND_DELTAS: u32 = 60;

/// How the threshold starts and the range it adapts within, in ms.
const INITIAL_THRESHOLD: f64 = 12.5;
const THRESHOLD_RANGE: (f64, f64) = (6.0, 600.0);

/// How fast the threshold follows the trend when it is above and below it.
const THRESHOLD_UP: f64 = 0.0087;
const THRESHOLD_DOWN: f64 = 0.039;

/// A trend this far above the threshold, in ms, is an outlier the threshold
/// does not adapt to.
const THRESHOLD_OUTLIER: f64 = 15.0;

/// Longest gap the threshold adapts over in one step, in ms.
const THRESHOLD_MAX_STEP_MS: f64 = 100.0;

/// How long the trend must stay above the threshold to count as overuse.
const OVERUSE_TIME_MS: f64 = 10.0;

/// Queueing delay that counts as overuse whatever the trend, once it has
/// lasted [`QUEUE_PERSIST_US`]. A frame paced over a quarter of the frame
/// interval at the link's rate queues for up to three quarters of that
/// interval, 8.3 ms at 90 Hz.
const QUEUE_LIMIT_US: i64 = 10_000;

/// How long the queueing delay must stay above [`QUEUE_LIMIT_US`]. On the
/// Steam Frame's Wi-Fi, which carried the full rate, the delay rose above the
/// limit 174 times in 8 minutes, by up to 59 ms, and stayed above it this
/// long 3 times (results/phase2-adaptive-bitrate.md). A queue the send rate
/// fills stays.
const QUEUE_PERSIST_US: i64 = 70_000;

/// The least one-way delay is kept per bucket of this length, over
/// [`BASE_BUCKETS`] buckets, so that clock drift between the two sides ages
/// out.
const BASE_BUCKET_US: i64 = 1_000_000;
const BASE_BUCKETS: usize = 10;

/// Growth per second of the send rate while the delay is flat.
const INCREASE_PER_SECOND: f64 = 1.08;

/// The send rate after overuse, as a share of the rate the client receives.
const DECREASE_FACTOR: f64 = 0.85;

/// Least time between two decreases: about one round trip plus the time
/// overuse takes to show.
const DECREASE_INTERVAL_NS: u64 = 200_000_000;

/// The rate grows to at most this multiple of the rate the client receives,
/// so that a stream that sends less than it may does not raise it without
/// bound.
const RECEIVED_HEADROOM: f64 = 1.5;

/// Receive samples the received rate is measured over.
const RECEIVED_WINDOW_US: i64 = 500_000;

/// Loss reports the loss rate is measured over.
const LOSS_WINDOW_NS: u64 = 1_000_000_000;

/// How often the loss rate adjusts the send rate.
const LOSS_INTERVAL_NS: u64 = 500_000_000;

/// Loss above this lowers the send rate by half the loss; loss below
/// [`LOSS_LOW`] lets it grow by [`LOSS_GROWTH`].
const LOSS_HIGH: f64 = 0.1;
const LOSS_LOW: f64 = 0.02;
const LOSS_GROWTH: f64 = 1.05;

/// What the delay gradient says about the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Usage {
    /// The delay is flat: the path carries what is sent.
    Normal,
    /// The delay rises: a queue is building.
    Overusing,
    /// The delay falls: a queue is draining.
    Underusing,
}

/// The congestion controller's view, for telemetry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CongestionState {
    /// Send rate of media datagrams, headers and parity included, in bit/s.
    pub target_bps: u64,
    /// Rate at which the client received media datagrams, in bit/s.
    pub received_bps: Option<u64>,
    /// Share of the server's datagrams lost, over the last second.
    pub loss: f64,
    /// Times the delay gradient lowered the rate.
    pub decreases: u64,
    /// Which signals lowered the rate, and how often.
    pub causes: CutCauses,
}

/// Times each signal called for a lower send rate that was applied. A
/// decrease that both delay signals called for counts for each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CutCauses {
    /// The trend of the delay gradient rose past its threshold.
    pub trend: u64,
    /// The one-way delay stayed more than [`QUEUE_LIMIT_US`] above its least.
    pub queue: u64,
    /// Loss above [`LOSS_HIGH`].
    pub loss: u64,
}

/// Send history, delay gradient and loss of one connection.
#[derive(Debug)]
pub(crate) struct Congestion {
    history: SendHistory,
    send_clock: Unwrapper,
    arrival_clock: Unwrapper,
    groups: Groups,
    base_delay: BaseDelay,
    trendline: Trendline,
    received: ReceivedRate,
    loss: LossWindow,
    delay_rate: DelayRate,
    loss_rate: LossRate,
}

impl Congestion {
    pub(crate) fn new() -> Self {
        Self {
            history: SendHistory::new(),
            send_clock: Unwrapper::default(),
            arrival_clock: Unwrapper::default(),
            groups: Groups::default(),
            base_delay: BaseDelay::default(),
            trendline: Trendline::new(),
            received: ReceivedRate::default(),
            loss: LossWindow::default(),
            delay_rate: DelayRate::default(),
            loss_rate: LossRate::default(),
        }
    }

    /// Records a media datagram. `burst` marks datagrams of a frame larger
    /// than the stream's usual ones, a keyframe or a recovery frame, whose
    /// queueing delay says nothing about the path's rate.
    pub(crate) fn sent(&mut self, counter: u64, send_us: u32, bytes: usize, burst: bool) {
        self.history.record(counter, send_us, bytes, burst);
    }

    /// Records a batch of media datagrams sent in one pacing quantum.
    pub(crate) fn sent_batch(&mut self, records: &[(u64, u32, usize)], burst: bool) {
        for &(counter, send_us, bytes) in records {
            self.history.record(counter, send_us, bytes, burst);
        }
    }

    /// Takes the client's receive times of sampled datagrams.
    pub(crate) fn received(&mut self, samples: &[ReceiveSample]) {
        for sample in samples {
            let Some(datagram) = self.history.get(sample.counter) else {
                continue;
            };
            let send = self.send_clock.unwrap(datagram.send_us);
            let arrival = self.arrival_clock.unwrap(sample.time_us);
            self.received.push(arrival, send, datagram.bytes_through);
            self.base_delay.push(arrival, arrival - send);
            if let Some(delta) = self.groups.push(send, arrival, datagram.burst) {
                self.trendline
                    .update(&delta, delta.delay_us - self.base_delay.least());
            }
        }
    }

    pub(crate) fn lost(&mut self, report: &LossReport, now_ns: u64) {
        self.loss.push(report, now_ns);
    }

    /// Share of datagrams lost over the last second.
    pub(crate) fn loss(&self, now_ns: u64) -> f64 {
        self.loss.rate(now_ns)
    }

    /// Moves the send rate on from what the feedback so far shows, within
    /// `bounds` in bit/s, and returns it.
    pub(crate) fn update(&mut self, now_ns: u64, bounds: (f64, f64)) -> f64 {
        let current_loss = self.loss(now_ns);
        let throughput = self.received.throughput(1.0 - current_loss);
        let overuse = std::mem::take(&mut self.trendline.overuse);
        let delay = self.delay_rate.update(
            self.trendline.verdict.take(),
            overuse,
            throughput,
            now_ns,
            bounds,
        );
        let loss = self.loss_rate.update(current_loss, now_ns, bounds);
        delay.min(loss)
    }

    /// The send rate the last [`update`](Self::update) set, or `None`
    /// before the first.
    pub(crate) fn target_bps(&self) -> Option<f64> {
        Some(self.delay_rate.target?.min(self.loss_rate.target?))
    }

    pub(crate) fn state(&self, now_ns: u64) -> Option<CongestionState> {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let bps = |rate: f64| rate as u64;
        let loss = self.loss(now_ns);
        Some(CongestionState {
            target_bps: bps(self.target_bps()?),
            received_bps: self
                .received
                .throughput(1.0 - loss)
                .map(|throughput| bps(throughput.received)),
            loss,
            decreases: self.delay_rate.decreases,
            causes: CutCauses {
                loss: self.loss_rate.decreases,
                ..self.delay_rate.causes
            },
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct Sent {
    counter: u64,
    send_us: u32,
    /// Bytes of media datagrams sent up to and including this one.
    bytes_through: u64,
    burst: bool,
}

#[derive(Debug)]
struct SendHistory {
    slots: Vec<Option<Sent>>,
    bytes: u64,
}

impl SendHistory {
    fn new() -> Self {
        Self {
            slots: vec![None; HISTORY],
            bytes: 0,
        }
    }

    fn slot(counter: u64) -> usize {
        const { assert!(HISTORY.is_power_of_two()) };
        #[allow(clippy::cast_possible_truncation)]
        let index = (counter as usize) & (HISTORY - 1);
        index
    }

    fn record(&mut self, counter: u64, send_us: u32, bytes: usize, burst: bool) {
        self.bytes += bytes as u64;
        self.slots[Self::slot(counter)] = Some(Sent {
            counter,
            send_us,
            bytes_through: self.bytes,
            burst,
        });
    }

    fn get(&self, counter: u64) -> Option<Sent> {
        self.slots[Self::slot(counter)].filter(|sent| sent.counter == counter)
    }
}

/// Turns wrapping microsecond timestamps into a continuous count, assuming
/// consecutive ones are less than 35 minutes apart.
#[derive(Debug, Default)]
struct Unwrapper {
    last: Option<(u32, i64)>,
}

impl Unwrapper {
    fn unwrap(&mut self, us: u32) -> i64 {
        let unwrapped = match self.last {
            Some((last, unwrapped)) => unwrapped + i64::from(us.wrapping_sub(last).cast_signed()),
            None => i64::from(us),
        };
        self.last = Some((us, unwrapped));
        unwrapped
    }
}

/// Datagrams sent within [`GROUP_SPAN_US`] of each other, in microseconds.
#[derive(Debug, Clone, Copy)]
struct Group {
    first_send: i64,
    last_send: i64,
    last_arrival: i64,
    burst: bool,
}

/// One group's change in send and arrival spacing from the group before.
#[derive(Debug, Clone, Copy)]
#[expect(
    clippy::struct_field_names,
    reason = "every field is a time in microseconds"
)]
struct Delta {
    send_us: i64,
    arrival_us: i64,
    /// The group's last arrival.
    at_us: i64,
    /// The group's last arrival less its send time: the one-way delay plus
    /// the offset between the two clocks.
    delay_us: i64,
}

#[derive(Debug, Default)]
struct Groups {
    current: Option<Group>,
    previous: Option<Group>,
}

impl Groups {
    /// Adds a datagram and returns the delta of the group it completed, if
    /// any. Groups with burst datagrams, and the group after one, give no
    /// delta: the burst's queue would show as a rise and then a fall.
    fn push(&mut self, send: i64, arrival: i64, burst: bool) -> Option<Delta> {
        let Some(current) = &mut self.current else {
            self.current = Some(Group {
                first_send: send,
                last_send: send,
                last_arrival: arrival,
                burst,
            });
            return None;
        };
        if send < current.last_send {
            return None;
        }
        if send - current.first_send <= GROUP_SPAN_US {
            current.last_send = send;
            current.last_arrival = current.last_arrival.max(arrival);
            current.burst |= burst;
            return None;
        }
        let done = *current;
        *current = Group {
            first_send: send,
            last_send: send,
            last_arrival: arrival,
            burst,
        };
        let previous = self.previous.replace(done)?;
        (!previous.burst && !done.burst).then(|| Delta {
            send_us: done.last_send - previous.last_send,
            arrival_us: done.last_arrival - previous.last_arrival,
            at_us: done.last_arrival,
            delay_us: done.last_arrival - done.last_send,
        })
    }
}

/// WebRTC's trendline estimator and overuse detector.
#[derive(Debug)]
struct Trendline {
    first_at_us: Option<i64>,
    deltas: u32,
    accumulated_ms: f64,
    smoothed_ms: f64,
    /// Arrival in ms since the first delta, and the smoothed delay then.
    points: VecDeque<(f64, f64)>,
    previous_trend: f64,
    threshold: f64,
    threshold_updated_ms: Option<f64>,
    overuse_ms: Option<f64>,
    overuse_count: u32,
    usage: Usage,
    /// What the deltas since the rate last moved say: overuse if any of
    /// them showed it, else the latest verdict.
    verdict: Option<Usage>,
    /// The signals that showed overuse since the rate last moved.
    overuse: Overuse,
    /// Arrival of the first group of the current run of groups whose
    /// queueing delay is above [`QUEUE_LIMIT_US`].
    queue_above_since_us: Option<i64>,
}

/// Which delay signals showed overuse.
#[derive(Debug, Clone, Copy, Default)]
struct Overuse {
    trend: bool,
    queue: bool,
}

impl Trendline {
    fn new() -> Self {
        Self {
            first_at_us: None,
            deltas: 0,
            accumulated_ms: 0.0,
            smoothed_ms: 0.0,
            points: VecDeque::with_capacity(TREND_WINDOW + 1),
            previous_trend: 0.0,
            threshold: INITIAL_THRESHOLD,
            threshold_updated_ms: None,
            overuse_ms: None,
            overuse_count: 0,
            usage: Usage::Normal,
            verdict: None,
            overuse: Overuse::default(),
            queue_above_since_us: None,
        }
    }

    /// Takes the next group's delta and its queueing delay. A queue that
    /// stayed above [`QUEUE_LIMIT_US`] for [`QUEUE_PERSIST_US`] is overuse
    /// unless it shrank since the group before.
    #[allow(clippy::cast_precision_loss)]
    fn update(&mut self, delta: &Delta, queue_us: i64) {
        let ms = |us: i64| us as f64 / 1000.0;
        let first = *self.first_at_us.get_or_insert(delta.at_us);
        let now_ms = ms(delta.at_us - first);
        self.deltas = self.deltas.saturating_add(1);
        self.accumulated_ms += ms(delta.arrival_us - delta.send_us);
        self.smoothed_ms = SMOOTHING * self.smoothed_ms + (1.0 - SMOOTHING) * self.accumulated_ms;
        self.points.push_back((now_ms, self.smoothed_ms));
        if self.points.len() > TREND_WINDOW {
            self.points.pop_front();
        }
        let trend = if self.points.len() == TREND_WINDOW {
            slope(&self.points).unwrap_or(self.previous_trend)
        } else {
            self.previous_trend
        };
        self.detect(trend, ms(delta.send_us), now_ms);
        let draining = delta.arrival_us < delta.send_us;
        self.queue_above_since_us =
            (queue_us > QUEUE_LIMIT_US).then(|| self.queue_above_since_us.unwrap_or(delta.at_us));
        let queue_persists = self
            .queue_above_since_us
            .is_some_and(|since| delta.at_us - since >= QUEUE_PERSIST_US);
        if queue_persists && !draining {
            self.usage = Usage::Overusing;
            self.overuse.queue = true;
        }
        if self.verdict != Some(Usage::Overusing) {
            self.verdict = Some(self.usage);
        }
    }

    fn detect(&mut self, trend: f64, send_delta_ms: f64, now_ms: f64) {
        if self.deltas < 2 {
            return;
        }
        let modified = f64::from(self.deltas.min(TREND_DELTAS)) * trend * TREND_GAIN;
        if modified > self.threshold {
            let overuse_ms = self
                .overuse_ms
                .map_or(send_delta_ms / 2.0, |time| time + send_delta_ms);
            self.overuse_ms = Some(overuse_ms);
            self.overuse_count += 1;
            if overuse_ms > OVERUSE_TIME_MS
                && self.overuse_count > 1
                && trend >= self.previous_trend
            {
                self.overuse_ms = Some(0.0);
                self.overuse_count = 0;
                self.usage = Usage::Overusing;
                self.overuse.trend = true;
            }
        } else if modified < -self.threshold {
            self.overuse_ms = None;
            self.overuse_count = 0;
            self.usage = Usage::Underusing;
        } else {
            self.overuse_ms = None;
            self.overuse_count = 0;
            self.usage = Usage::Normal;
        }
        self.previous_trend = trend;
        self.adapt_threshold(modified, now_ms);
    }

    fn adapt_threshold(&mut self, modified: f64, now_ms: f64) {
        let last = *self.threshold_updated_ms.get_or_insert(now_ms);
        if modified.abs() > self.threshold + THRESHOLD_OUTLIER {
            self.threshold_updated_ms = Some(now_ms);
            return;
        }
        let k = if modified.abs() < self.threshold {
            THRESHOLD_DOWN
        } else {
            THRESHOLD_UP
        };
        let step_ms = (now_ms - last).min(THRESHOLD_MAX_STEP_MS);
        self.threshold += k * (modified.abs() - self.threshold) * step_ms;
        self.threshold = self.threshold.clamp(THRESHOLD_RANGE.0, THRESHOLD_RANGE.1);
        self.threshold_updated_ms = Some(now_ms);
    }
}

/// The least one-way delay of the last [`BASE_BUCKETS`] buckets, plus the
/// clock offset: the delay with no queue.
#[derive(Debug, Default)]
struct BaseDelay {
    /// Start and least delay of each bucket, oldest first.
    buckets: VecDeque<(i64, i64)>,
    least: i64,
}

impl BaseDelay {
    fn push(&mut self, arrival: i64, delay: i64) {
        match self.buckets.back_mut() {
            Some((start, least)) if arrival - *start < BASE_BUCKET_US => {
                if delay < *least {
                    *least = delay;
                    if delay < self.least {
                        self.least = delay;
                    }
                }
            }
            _ => {
                if self.buckets.is_empty() || delay < self.least {
                    self.least = delay;
                }
                self.buckets.push_back((arrival, delay));
                if self.buckets.len() > BASE_BUCKETS
                    && let Some((_, removed)) = self.buckets.pop_front()
                    && removed == self.least
                {
                    self.least = self
                        .buckets
                        .iter()
                        .map(|(_, least)| *least)
                        .min()
                        .unwrap_or(0);
                }
            }
        }
    }

    fn least(&self) -> i64 {
        self.least
    }
}

/// Least-squares slope of `points`, or `None` if they share one x.
#[allow(clippy::cast_precision_loss)]
fn slope(points: &VecDeque<(f64, f64)>) -> Option<f64> {
    let n = points.len() as f64;
    let mean_x = points.iter().map(|(x, _)| x).sum::<f64>() / n;
    let mean_y = points.iter().map(|(_, y)| y).sum::<f64>() / n;
    let (numerator, denominator) = points.iter().fold((0.0, 0.0), |(num, den), (x, y)| {
        (
            num + (x - mean_x) * (y - mean_y),
            den + (x - mean_x) * (x - mean_x),
        )
    });
    (denominator != 0.0).then_some(numerator / denominator)
}

/// The rates the server sent and the client received media at, from the
/// receive samples of the last [`RECEIVED_WINDOW_US`].
#[derive(Debug, Default)]
struct ReceivedRate {
    samples: VecDeque<Sample>,
}

/// A sampled datagram's arrival and send time, and the bytes sent up to and
/// including it.
#[derive(Debug, Clone, Copy)]
struct Sample {
    arrival: i64,
    send: i64,
    bytes_through: u64,
}

/// What the server sent and the client received over the same datagrams, in
/// bit/s.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Throughput {
    sent: f64,
    received: f64,
}

impl Throughput {
    /// The received rate as if the server had sent at `target`. A server
    /// that sent less than `target` allows, because the app gave it less,
    /// says nothing of the path above what it sent, so the received rate is
    /// scaled up by the share of `target` it used.
    fn at(self, target: f64) -> f64 {
        let used = (self.sent / target).min(1.0);
        if used > 0.0 {
            self.received / used
        } else {
            target
        }
    }
}

impl ReceivedRate {
    fn push(&mut self, arrival: i64, send: i64, bytes_through: u64) {
        if self.samples.back().is_some_and(|last| {
            arrival < last.arrival || send < last.send || bytes_through < last.bytes_through
        }) {
            return;
        }
        self.samples.push_back(Sample {
            arrival,
            send,
            bytes_through,
        });
        while self
            .samples
            .front()
            .is_some_and(|first| arrival - first.arrival > RECEIVED_WINDOW_US)
        {
            self.samples.pop_front();
        }
    }

    /// The received rate is scaled by `delivered`, the share of datagrams
    /// that arrived.
    #[allow(clippy::cast_precision_loss)]
    fn throughput(&self, delivered: f64) -> Option<Throughput> {
        let first = self.samples.front()?;
        let last = self.samples.back()?;
        let arrival_us = last.arrival - first.arrival;
        let send_us = last.send - first.send;
        if arrival_us < RECEIVED_WINDOW_US / 5 || send_us <= 0 {
            return None;
        }
        let bits = (last.bytes_through - first.bytes_through) as f64 * 8.0;
        Some(Throughput {
            sent: bits * 1e6 / send_us as f64,
            received: bits * 1e6 / arrival_us as f64 * delivered,
        })
    }
}

/// Datagrams covered and lost by recent loss reports.
#[derive(Debug)]
struct LossWindow {
    /// When each report arrived, the counters it covered and those lost.
    reports: VecDeque<(u64, u64, u64)>,
    /// The highest counter of the previous report.
    highest: Option<u64>,
    covered_sum: u64,
    lost_sum: u64,
    /// True while report timestamps are non-decreasing, enabling O(1) rate reads.
    monotonic: bool,
}

impl Default for LossWindow {
    fn default() -> Self {
        Self {
            reports: VecDeque::new(),
            highest: None,
            covered_sum: 0,
            lost_sum: 0,
            monotonic: true,
        }
    }
}

impl LossWindow {
    fn push(&mut self, report: &LossReport, now_ns: u64) {
        let bits = report.bitmap.len() as u64 * 8;
        // A report covers the counters since the previous one, down to the
        // previous highest, which that report counted; the bits of its last
        // byte past them are clear. The first report covers every counter
        // below its highest one.
        let (covered, new) = match self.highest {
            Some(previous) if report.highest_counter <= previous => return,
            Some(previous) => {
                let covered = (report.highest_counter - previous).min(bits);
                (covered, covered)
            }
            None => {
                let covered = bits.min(report.highest_counter);
                (covered, covered + 1)
            }
        };
        self.highest = Some(report.highest_counter);
        let lost = count_lost_bits(&report.bitmap, covered);
        if self.reports.back().is_some_and(|&(at, ..)| now_ns < at) {
            self.monotonic = false;
        }
        self.reports.push_back((now_ns, new, lost));
        self.covered_sum += new;
        self.lost_sum += lost;
        while self
            .reports
            .front()
            .is_some_and(|(at, ..)| now_ns.saturating_sub(*at) > LOSS_WINDOW_NS)
        {
            if let Some((_, c, l)) = self.reports.pop_front() {
                self.covered_sum -= c;
                self.lost_sum -= l;
            }
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn rate(&self, now_ns: u64) -> f64 {
        let (mut covered, mut lost) = if self.monotonic {
            (self.covered_sum, self.lost_sum)
        } else {
            return self.rate_scan(now_ns);
        };
        if self
            .reports
            .front()
            .is_some_and(|(at, ..)| now_ns.saturating_sub(*at) > LOSS_WINDOW_NS)
        {
            for &(at, c, l) in &self.reports {
                if now_ns.saturating_sub(at) <= LOSS_WINDOW_NS {
                    break;
                }
                covered -= c;
                lost -= l;
            }
        }
        if covered == 0 {
            0.0
        } else {
            lost as f64 / covered as f64
        }
    }

    #[allow(clippy::cast_precision_loss)]
    fn rate_scan(&self, now_ns: u64) -> f64 {
        let (covered, lost) = self
            .reports
            .iter()
            .filter(|(at, ..)| now_ns.saturating_sub(*at) <= LOSS_WINDOW_NS)
            .fold((0, 0), |(covered, lost), (_, c, l)| (covered + c, lost + l));
        if covered == 0 {
            0.0
        } else {
            lost as f64 / covered as f64
        }
    }
}

/// Counts zero bits among the first `covered` LSB-first bits of `bitmap`.
fn count_lost_bits(bitmap: &[u8], covered: u64) -> u64 {
    let full_bytes = usize::try_from(covered / 8).expect("covered <= bitmap bits");
    let mut lost: u64 = bitmap[..full_bytes]
        .iter()
        .map(|byte| u64::from(byte.count_zeros()))
        .sum();
    #[allow(clippy::cast_possible_truncation)]
    let rem = (covered & 7) as u32;
    if rem > 0 {
        let mask = (1u8 << rem) - 1;
        let received = (bitmap[full_bytes] & mask).count_ones();
        lost += u64::from(rem - received);
    }
    lost
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RateState {
    Hold,
    Increase,
    Decrease,
}

/// The delay-based send rate: additive-increase, multiplicative-decrease
/// on the trendline's verdict.
#[derive(Debug)]
struct DelayRate {
    target: Option<f64>,
    state: RateState,
    updated_ns: Option<u64>,
    decreased_ns: Option<u64>,
    decreases: u64,
    causes: CutCauses,
}

impl Default for DelayRate {
    fn default() -> Self {
        Self {
            target: None,
            state: RateState::Increase,
            updated_ns: None,
            decreased_ns: None,
            decreases: 0,
            causes: CutCauses::default(),
        }
    }
}

impl DelayRate {
    /// Moves the rate on, taking `usage` as the verdict of deltas that
    /// arrived since the last update, if any did, and `overuse` as the
    /// signals that showed overuse in them.
    #[allow(clippy::cast_precision_loss)]
    fn update(
        &mut self,
        usage: Option<Usage>,
        overuse: Overuse,
        throughput: Option<Throughput>,
        now_ns: u64,
        (least, most): (f64, f64),
    ) -> f64 {
        let current = self.target.unwrap_or(most);
        self.state = match (usage, self.state) {
            (Some(Usage::Overusing), _) => RateState::Decrease,
            (Some(Usage::Underusing), _) => RateState::Hold,
            (Some(Usage::Normal), RateState::Hold) => RateState::Increase,
            (Some(Usage::Normal) | None, state) => state,
        };
        let elapsed_s = self
            .updated_ns
            .map_or(0.0, |at| now_ns.saturating_sub(at) as f64 / 1e9)
            .min(1.0);
        let received = throughput.map(|throughput| throughput.at(current));
        let next = match (self.state, received) {
            (RateState::Increase, Some(received)) => {
                let grown = current * INCREASE_PER_SECOND.powf(elapsed_s);
                let cap = received * RECEIVED_HEADROOM;
                if grown > cap { current.max(cap) } else { grown }
            }
            (RateState::Decrease, received) => {
                self.state = RateState::Hold;
                let due = self
                    .decreased_ns
                    .is_none_or(|at| now_ns.saturating_sub(at) >= DECREASE_INTERVAL_NS);
                match received {
                    Some(received) if due => {
                        self.decreased_ns = Some(now_ns);
                        self.decreases += 1;
                        self.causes.trend += u64::from(overuse.trend);
                        self.causes.queue += u64::from(overuse.queue);
                        (received * DECREASE_FACTOR).min(current)
                    }
                    _ => current,
                }
            }
            (RateState::Increase | RateState::Hold, _) => current,
        };
        let next = next.clamp(least, most);
        self.target = Some(next);
        self.updated_ns = Some(now_ns);
        next
    }
}

/// The loss-based send rate of GCC: lowered by half the loss above 10%,
/// raised by 5% below 2%.
#[derive(Debug, Default)]
struct LossRate {
    target: Option<f64>,
    updated_ns: Option<u64>,
    decreases: u64,
}

impl LossRate {
    fn update(&mut self, loss: f64, now_ns: u64, (least, most): (f64, f64)) -> f64 {
        let current = self.target.unwrap_or(most);
        let due = self
            .updated_ns
            .is_none_or(|at| now_ns.saturating_sub(at) >= LOSS_INTERVAL_NS);
        let next = if due {
            self.updated_ns = Some(now_ns);
            if loss > LOSS_HIGH {
                self.decreases += 1;
                current * (1.0 - 0.5 * loss)
            } else if loss < LOSS_LOW {
                current * LOSS_GROWTH
            } else {
                current
            }
        } else {
            current
        };
        let next = next.clamp(least, most);
        self.target = Some(next);
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loss::LossTracker;

    const FRAME_US: i64 = 11_111;
    const DATAGRAM: usize = 1242;
    const BOUNDS: (f64, f64) = (20e6, 150e6);
    const TREND: Overuse = Overuse {
        trend: true,
        queue: false,
    };

    /// A server that sends all the rate allows, of which `received` arrives.
    fn busy(received: f64) -> Throughput {
        Throughput {
            sent: BOUNDS.1,
            received,
        }
    }

    /// A server at the controller's rate, both eyes paced over a quarter of
    /// the frame interval, through a drop-tail link to a client that
    /// samples every fourth datagram and reports once per frame.
    struct Simulation {
        link_bps: f64,
        queue_us: i64,
        /// Every this many frames the left eye sends a frame this many times
        /// its share, flagged or not as a burst.
        keyframes: Option<(u32, usize, bool)>,
    }

    struct Outcome {
        /// Send rate at the end of each second.
        targets: Vec<f64>,
        /// Longest queueing delay in each second, in microseconds.
        queues: Vec<i64>,
        drops: u64,
        decreases: u64,
    }

    impl Simulation {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_possible_wrap,
            clippy::cast_precision_loss,
            clippy::cast_sign_loss
        )]
        fn run(&self, seconds: u32) -> Outcome {
            let mut congestion = Congestion::new();
            let mut tracker = LossTracker::new();
            let mut counter = 0u64;
            let mut link_free = 0i64;
            let mut received = 0u64;
            let mut samples = Vec::new();
            let mut outcome = Outcome {
                targets: Vec::new(),
                queues: vec![0; seconds as usize],
                drops: 0,
                decreases: 0,
            };
            let mut target = BOUNDS.1;
            for frame in 0..seconds * 90 {
                let start = i64::from(frame) * FRAME_US;
                let share = target / 2.0 / 90.0 / 8.0;
                let mut eyes = [(share, false); 2];
                if let Some((every, size, flagged)) = self.keyframes
                    && frame % every == 0
                {
                    eyes[0] = (share * size as f64, flagged);
                }
                let datagrams: Vec<bool> = eyes
                    .iter()
                    .flat_map(|(bytes, burst)| {
                        std::iter::repeat_n(*burst, (bytes / DATAGRAM as f64).ceil() as usize)
                    })
                    .collect();
                let spread = FRAME_US / 4;
                for (position, burst) in datagrams.iter().enumerate() {
                    let send = start + spread * position as i64 / datagrams.len() as i64;
                    congestion.sent(counter, send as u32, DATAGRAM, *burst);
                    let queued = (link_free - send).max(0);
                    let second = (send / 1_000_000) as usize;
                    outcome.queues[second] = outcome.queues[second].max(queued);
                    if queued > self.queue_us {
                        outcome.drops += 1;
                    } else {
                        let serialize = (DATAGRAM as f64 * 8.0 / self.link_bps * 1e6) as i64;
                        link_free = send.max(link_free) + serialize;
                        let arrival = link_free + 2_000;
                        tracker.record(counter);
                        received += 1;
                        if received.is_multiple_of(4) {
                            samples.push(ReceiveSample {
                                counter,
                                time_us: arrival as u32,
                            });
                        }
                    }
                    counter += 1;
                }
                let now_ns = ((start + FRAME_US) * 1000) as u64;
                congestion.received(&std::mem::take(&mut samples));
                if let Some(report) = tracker.report() {
                    congestion.lost(&report, now_ns);
                }
                target = congestion.update(now_ns, BOUNDS);
                if (frame + 1) % 90 == 0 {
                    outcome.targets.push(target);
                }
            }
            outcome.decreases = congestion.delay_rate.decreases;
            outcome
        }
    }

    #[test]
    fn settles_below_a_bottleneck_without_filling_its_queue() {
        let outcome = Simulation {
            link_bps: 100e6,
            queue_us: 20_000,
            keyframes: None,
        }
        .run(30);
        let late = &outcome.targets[20..];
        let mean = late.iter().sum::<f64>() / 10.0;
        assert!((70e6..100e6).contains(&mean), "{:?}", outcome.targets);
        assert!(outcome.decreases >= 1);
        let worst_late_queue = outcome.queues[5..].iter().max().copied();
        assert!(
            worst_late_queue < Some(20_000),
            "queues {:?}",
            outcome.queues
        );
    }

    #[test]
    fn keyframes_on_a_free_path_leave_the_rate_alone() {
        let keyframes = |flagged| Simulation {
            link_bps: 200e6,
            queue_us: 200_000,
            keyframes: Some((90, 8, flagged)),
        };
        let flagged = keyframes(true).run(20);
        assert_eq!(flagged.decreases, 0, "{:?}", flagged.targets);
        assert!(
            flagged
                .targets
                .iter()
                .all(|target| *target >= BOUNDS.1 * 0.99)
        );
        let unflagged = keyframes(false).run(20);
        assert!(unflagged.decreases > 0, "{:?}", unflagged.targets);
    }

    #[test]
    fn rising_delay_is_overuse_and_flat_delay_normal() {
        let mut trendline = Trendline::new();
        for group in 0..40 {
            trendline.update(
                &Delta {
                    send_us: 5_000,
                    arrival_us: 5_000,
                    at_us: group * 5_000,
                    delay_us: 2_000,
                },
                0,
            );
        }
        assert_eq!(trendline.usage, Usage::Normal);
        for group in 40..80 {
            trendline.update(
                &Delta {
                    send_us: 5_000,
                    arrival_us: 5_500,
                    at_us: group * 5_500,
                    delay_us: 2_000 + (group - 39) * 500,
                },
                0,
            );
        }
        assert_eq!(trendline.usage, Usage::Overusing);
    }

    #[test]
    fn a_queue_is_overuse_only_once_it_stays() {
        let flat = |trendline: &mut Trendline, group: i64, queue_us: i64| {
            trendline.update(
                &Delta {
                    send_us: 11_000,
                    arrival_us: 11_000,
                    at_us: group * 11_000,
                    delay_us: 2_000 + queue_us,
                },
                queue_us,
            );
            trendline.overuse.queue
        };
        let mut trendline = Trendline::new();
        for group in 0..20 {
            assert!(!flat(&mut trendline, group, 1_000));
        }
        // Wi-Fi holds a group back for 30 ms, then delivers the rest.
        assert!(!flat(&mut trendline, 20, 30_000));
        for group in 21..40 {
            assert!(!flat(&mut trendline, group, 1_000));
        }
        // A full queue stays.
        let mut first = None;
        for group in 40..80 {
            if flat(&mut trendline, group, 20_000) {
                first.get_or_insert(group);
            }
        }
        let after_us = (first.expect("overuse") - 40) * 11_000;
        assert!((QUEUE_PERSIST_US..QUEUE_PERSIST_US + 11_000).contains(&after_us));
    }

    #[test]
    fn overuse_drops_to_85_percent_of_the_received_rate_once_per_interval() {
        let mut rate = DelayRate::default();
        // The rate starts at the most and does not fall to 1.5 times what
        // arrives, but grows no further.
        assert_eq!(
            rate.update(
                Some(Usage::Normal),
                Overuse::default(),
                Some(busy(90e6)),
                0,
                BOUNDS
            ),
            150e6
        );
        let decreased = rate.update(
            Some(Usage::Overusing),
            TREND,
            Some(busy(90e6)),
            1_000_000,
            BOUNDS,
        );
        assert!((decreased - 76.5e6).abs() < 1.0);
        let again = rate.update(
            Some(Usage::Overusing),
            TREND,
            Some(busy(70e6)),
            100_000_000,
            BOUNDS,
        );
        assert_eq!(again, decreased);
        // Without new deltas the overuse is not applied again.
        assert_eq!(
            rate.update(
                None,
                Overuse::default(),
                Some(busy(60e6)),
                400_000_000,
                BOUNDS
            ),
            decreased
        );
        assert_eq!(rate.decreases, 1);
        assert_eq!(rate.causes.trend, 1);
        let grown = rate.update(
            Some(Usage::Normal),
            Overuse::default(),
            Some(busy(76e6)),
            1_400_000_000,
            BOUNDS,
        );
        assert!((grown - decreased * 1.08).abs() < 1.0);
        let capped = rate.update(
            Some(Usage::Normal),
            Overuse::default(),
            Some(busy(40e6)),
            2_400_000_000,
            BOUNDS,
        );
        assert_eq!(capped, grown);
    }

    #[test]
    fn a_light_stream_is_cut_from_its_rate_and_grows_back_to_the_most() {
        let light = Some(Throughput {
            sent: 4e6,
            received: 4e6,
        });
        let mut rate = DelayRate::default();
        rate.update(Some(Usage::Normal), Overuse::default(), light, 0, BOUNDS);
        let decreased = rate.update(Some(Usage::Overusing), TREND, light, 1_000_000, BOUNDS);
        assert!((decreased - 0.85 * BOUNDS.1).abs() < 1.0, "{decreased}");
        let mut at_ns = 1_000_000;
        let mut grown = decreased;
        while at_ns < 4_000_000_000 {
            at_ns += 100_000_000;
            grown = rate.update(
                Some(Usage::Normal),
                Overuse::default(),
                light,
                at_ns,
                BOUNDS,
            );
        }
        assert_eq!(grown, BOUNDS.1);
    }

    #[test]
    fn loss_reports_count_only_new_counters() {
        let mut window = LossWindow::default();
        let mut tracker = LossTracker::new();
        for counter in (0..100).filter(|counter| counter % 10 != 3) {
            tracker.record(counter);
        }
        window.push(&tracker.report().expect("datagrams arrived"), 0);
        for counter in 100..150 {
            tracker.record(counter);
        }
        window.push(&tracker.report().expect("datagrams arrived"), 1);
        assert!((window.rate(2) - 10.0 / 150.0).abs() < 1e-9);
        assert_eq!(window.rate(2_000_000_000), 0.0);
    }

    #[test]
    fn count_lost_bits_matches_per_bit_check() {
        let bitmap = [0b1010_0101u8, 0b1111_0000, 0b0000_1111, 0b0110_1001];
        let report = LossReport {
            highest_counter: 100,
            bitmap: bitmap.to_vec(),
        };
        for covered in 0..=32u64 {
            let expected = (0..covered)
                .filter(|offset| {
                    report.is_received(report.highest_counter - 1 - offset) == Some(false)
                })
                .count() as u64;
            assert_eq!(
                count_lost_bits(&bitmap, covered),
                expected,
                "covered={covered}"
            );
        }
    }
}
