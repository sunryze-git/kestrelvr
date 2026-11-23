//! Rebuilds frames from media shards on the client and decides when a stream
//! needs a keyframe (protocol.md sections 4.11 and 5.3).

use std::num::NonZeroI64;
use std::time::{Duration, Instant};

use kestrel_fec::{Config, DecodeError, Decoder, Shard};
use kestrel_proto::datagram::ShardHeader;
use kestrel_proto::feedback::FrameTimes;
use kestrel_proto::frame::{FrameFlags, FrameMetadata, FramePayload};

use crate::{Eye, MAX_BLOCK_SHARDS};

/// Partial frames kept per stream. Older ones are given up first.
const MAX_PENDING: usize = 16;

/// One eye's frame, reassembled.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceivedFrame {
    pub eye: Eye,
    pub frame_index: u32,
    pub metadata: FrameMetadata,
    /// `XrTime` when the frame's first shard arrived.
    pub first_shard_received: i64,
    /// `XrTime` when every block was recovered.
    pub reassembled: i64,
    payload: Vec<u8>,
    bitstream_start: usize,
}

impl ReceivedFrame {
    /// The encoded video frame.
    #[must_use]
    pub fn bitstream(&self) -> &[u8] {
        &self.payload[self.bitstream_start..]
    }

    /// Feedback with the stages the transport has seen. Fill in the decode
    /// and display stages and send it with
    /// [`Client::send_frame_times`](crate::Client::send_frame_times).
    #[must_use]
    pub fn frame_times(&self) -> FrameTimes {
        FrameTimes {
            stream: self.eye.stream(),
            frame_index: self.frame_index,
            first_shard_received: NonZeroI64::new(self.first_shard_received),
            reassembled: NonZeroI64::new(self.reassembled),
            decode_start: None,
            decode_end: None,
            composited: None,
            displayed: None,
        }
    }
}

/// What became of one eye's frames in reassembly, counted since the client
/// started. A frame that reassembles counts once, even if the client then
/// drops it while waiting for a keyframe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReassemblyStats {
    /// Rebuilt from data shards alone.
    pub complete: u64,
    /// Rebuilt with at least one block recovered from parity shards.
    pub recovered: u64,
    /// Never rebuilt: given up at its deadline, overtaken by a newer frame
    /// that completed first, or not a single shard arrived.
    pub lost: u64,
}

#[derive(Debug)]
pub(crate) enum Outcome {
    Delivered(ReceivedFrame),
    /// A frame that will not be delivered.
    Dropped {
        eye: Eye,
        frame_index: u32,
        first_shard_received: i64,
    },
    /// Send `IdrRequest` for this stream, naming the first frame that could
    /// not be decoded.
    RequestIdr {
        eye: Eye,
        frame_index: u32,
    },
}

#[derive(Debug)]
pub(crate) struct Reassembler {
    /// How long after its first shard a frame may stay incomplete. Also the
    /// least time between two `IdrRequest`s for one stream.
    deadline: Duration,
    streams: [StreamState; 2],
}

impl Reassembler {
    pub(crate) fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            streams: [StreamState::new(), StreamState::new()],
        }
    }

    /// Forgets every frame, for a new or resumed session. Each stream then
    /// waits for a keyframe. The counts are kept.
    pub(crate) fn reset(&mut self) {
        for stream in &mut self.streams {
            *stream = StreamState {
                stats: stream.stats,
                ..StreamState::new()
            };
        }
    }

    /// The counts of each eye, left first.
    pub(crate) fn stats(&self) -> [ReassemblyStats; 2] {
        self.streams.each_ref().map(|stream| stream.stats)
    }

    pub(crate) fn push(
        &mut self,
        header: &ShardHeader,
        payload: &[u8],
        at: (Instant, i64),
        out: &mut Vec<Outcome>,
    ) {
        let Some(eye) = Eye::from_stream(header.stream) else {
            return;
        };
        if u32::from(header.data_shards) + u32::from(header.parity_shards)
            > u32::from(MAX_BLOCK_SHARDS)
        {
            return;
        }
        let deadline = self.deadline;
        let stream = &mut self.streams[eye.index()];
        let frame_index = header.frame_index;
        if stream
            .last_finished
            .is_some_and(|last| !is_newer(frame_index, last))
        {
            return;
        }
        let position = if let Some(position) = stream.position(frame_index) {
            position
        } else {
            let Ok(config) = Config::new(payload.len(), MAX_BLOCK_SHARDS) else {
                return;
            };
            if stream.pending.len() >= MAX_PENDING
                && let Some(oldest) = stream.oldest(|_| true)
            {
                stream.fail(eye, oldest, at.0, deadline, out);
            }
            stream.pending.push(PendingFrame {
                index: frame_index,
                decoder: Decoder::new(config),
                first_shard_received: at.1,
                started: at.0,
            });
            stream.pending.len() - 1
        };
        let shard = Shard {
            block: header.block_index,
            index: header.shard_index,
            data_count: header.data_shards,
            parity_count: header.parity_shards,
            payload: payload.to_vec(),
        };
        let decoder = &mut stream.pending[position].decoder;
        match decoder.push(shard) {
            Ok(Some(bytes)) => {
                if decoder.used_parity() {
                    stream.stats.recovered += 1;
                } else {
                    stream.stats.complete += 1;
                }
                stream.complete(eye, frame_index, bytes, at, deadline, out);
            }
            Ok(None) => {}
            Err(DecodeError::Inconsistent(_)) => {
                stream.fail(eye, frame_index, at.0, deadline, out);
            }
            Err(error) => tracing::debug!("dropping a malformed shard: {error}"),
        }
    }

    /// Gives up on frames that passed their deadline.
    pub(crate) fn expire(&mut self, now: Instant, out: &mut Vec<Outcome>) {
        let deadline = self.deadline;
        for (eye, stream) in Eye::BOTH.into_iter().zip(&mut self.streams) {
            while let Some(expired) = stream.oldest(|frame| frame.started + deadline <= now) {
                stream.fail(eye, expired, now, deadline, out);
            }
        }
    }

    /// When [`expire`](Self::expire) next has work.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.streams
            .iter()
            .flat_map(|stream| &stream.pending)
            .map(|frame| frame.started + self.deadline)
            .min()
    }

    /// The app did not take a delivered frame, so later frames of the stream
    /// cannot be decoded until a keyframe.
    pub(crate) fn not_taken(
        &mut self,
        eye: Eye,
        frame_index: u32,
        now: Instant,
        out: &mut Vec<Outcome>,
    ) {
        self.streams[eye.index()].request_idr(eye, frame_index, now, self.deadline, out);
    }
}

#[derive(Debug)]
struct StreamState {
    pending: Vec<PendingFrame>,
    /// Newest frame delivered or given up on.
    last_finished: Option<u32>,
    awaiting_keyframe: bool,
    last_idr_request: Option<Instant>,
    stats: ReassemblyStats,
}

#[derive(Debug)]
struct PendingFrame {
    index: u32,
    decoder: Decoder,
    first_shard_received: i64,
    started: Instant,
}

impl StreamState {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            last_finished: None,
            awaiting_keyframe: true,
            last_idr_request: None,
            stats: ReassemblyStats::default(),
        }
    }

    fn position(&self, frame_index: u32) -> Option<usize> {
        self.pending
            .iter()
            .position(|frame| frame.index == frame_index)
    }

    /// The oldest pending frame that matches `filter`.
    fn oldest(&self, filter: impl Fn(&PendingFrame) -> bool) -> Option<u32> {
        self.pending
            .iter()
            .filter(|frame| filter(frame))
            .map(|frame| frame.index)
            .reduce(|oldest, index| {
                if is_newer(oldest, index) {
                    index
                } else {
                    oldest
                }
            })
    }

    /// Removes `frame_index` and every older pending frame, which can no
    /// longer complete before it. Returns when `frame_index` arrived and the
    /// first frame between the previously finished one and `frame_index`
    /// that was not delivered.
    fn finish(
        &mut self,
        eye: Eye,
        frame_index: u32,
        out: &mut Vec<Outcome>,
    ) -> (Option<i64>, Option<u32>) {
        let mut first_shard = None;
        let mut dropped = 0;
        self.pending.retain(|frame| {
            if frame.index == frame_index {
                first_shard = Some(frame.first_shard_received);
                false
            } else if is_newer(frame_index, frame.index) {
                out.push(Outcome::Dropped {
                    eye,
                    frame_index: frame.index,
                    first_shard_received: frame.first_shard_received,
                });
                dropped += 1;
                false
            } else {
                true
            }
        });
        // Every frame between the previous finished one and this one was
        // lost, whether shards of it arrived or not. Before the first
        // finished frame only the dropped ones are known.
        self.stats.lost += match self.last_finished {
            Some(last) if is_newer(frame_index, last) => {
                u64::from(frame_index.wrapping_sub(last) - 1)
            }
            Some(_) => 0,
            None => dropped,
        };
        let first_missing = self
            .last_finished
            .map(|last| last.wrapping_add(1))
            .filter(|&next| next != frame_index);
        if self
            .last_finished
            .is_none_or(|last| is_newer(frame_index, last))
        {
            self.last_finished = Some(frame_index);
        }
        (first_shard, first_missing)
    }

    fn complete(
        &mut self,
        eye: Eye,
        frame_index: u32,
        payload: Vec<u8>,
        (now, xr_now): (Instant, i64),
        deadline: Duration,
        out: &mut Vec<Outcome>,
    ) {
        let (first_shard, first_missing) = self.finish(eye, frame_index, out);
        let first_shard_received = first_shard.unwrap_or(xr_now);
        let decoded = FramePayload::decode(&payload)
            .map(|frame| (frame.metadata, payload.len() - frame.bitstream.len()));
        let usable = match &decoded {
            Ok((metadata, _)) if metadata.flags.contains(FrameFlags::KEYFRAME) => {
                self.awaiting_keyframe = false;
                self.last_idr_request = None;
                true
            }
            Ok(_) => !self.awaiting_keyframe && first_missing.is_none(),
            Err(_) => false,
        };
        match decoded {
            Ok((metadata, bitstream_start)) if usable => {
                out.push(Outcome::Delivered(ReceivedFrame {
                    eye,
                    frame_index,
                    metadata,
                    first_shard_received,
                    reassembled: xr_now,
                    payload,
                    bitstream_start,
                }));
            }
            _ => {
                out.push(Outcome::Dropped {
                    eye,
                    frame_index,
                    first_shard_received,
                });
                let first_undecodable = first_missing.unwrap_or(frame_index);
                self.request_idr(eye, first_undecodable, now, deadline, out);
            }
        }
    }

    fn fail(
        &mut self,
        eye: Eye,
        frame_index: u32,
        now: Instant,
        deadline: Duration,
        out: &mut Vec<Outcome>,
    ) {
        let (first_shard, first_missing) = self.finish(eye, frame_index, out);
        self.stats.lost += 1;
        if let Some(first_shard_received) = first_shard {
            out.push(Outcome::Dropped {
                eye,
                frame_index,
                first_shard_received,
            });
        }
        self.request_idr(
            eye,
            first_missing.unwrap_or(frame_index),
            now,
            deadline,
            out,
        );
    }

    fn request_idr(
        &mut self,
        eye: Eye,
        frame_index: u32,
        now: Instant,
        interval: Duration,
        out: &mut Vec<Outcome>,
    ) {
        self.awaiting_keyframe = true;
        if self
            .last_idr_request
            .is_none_or(|last| now.duration_since(last) >= interval)
        {
            self.last_idr_request = Some(now);
            out.push(Outcome::RequestIdr { eye, frame_index });
        }
    }
}

/// Whether wrapping frame index `a` comes after `b`.
fn is_newer(a: u32, b: u32) -> bool {
    a.wrapping_sub(b).cast_signed() > 0
}

#[cfg(test)]
mod tests {
    use kestrel_fec::Encoder;
    use kestrel_proto::{Fov, Pose};

    use super::*;

    const DEADLINE: Duration = Duration::from_millis(50);

    fn shards(frame_index: u32, keyframe: bool, len: usize) -> Vec<(ShardHeader, Vec<u8>)> {
        let bitstream: Vec<u8> = (0..len)
            .map(|i| u8::try_from(i % 251).expect("below 251"))
            .collect();
        let metadata = FrameMetadata {
            display_time: i64::from(frame_index),
            view_pose: Pose::default(),
            fov: Fov::default(),
            flags: if keyframe {
                FrameFlags::KEYFRAME
            } else {
                FrameFlags::empty()
            },
        };
        let config = Config::new(200, 50).expect("valid");
        let mut payload_bytes = Vec::new();
        let mut payload = FramePayload {
            block_count: 1,
            metadata,
            bitstream: &bitstream,
        };
        payload.block_count = config
            .block_count(payload.encoded_len())
            .try_into()
            .expect("few blocks");
        payload.encode(&mut payload_bytes).expect("encodes");
        Encoder::new(config)
            .encode(&payload_bytes, 0.2)
            .expect("encodes")
            .into_iter()
            .map(|shard| {
                let header = ShardHeader {
                    stream: Eye::Left.stream(),
                    counter: 0,
                    frame_index,
                    block_index: shard.block,
                    shard_index: shard.index,
                    data_shards: shard.data_count,
                    parity_shards: shard.parity_count,
                    send_time_us: 0,
                };
                (header, shard.payload)
            })
            .collect()
    }

    struct Harness {
        reassembler: Reassembler,
        start: Instant,
        out: Vec<Outcome>,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                reassembler: Reassembler::new(DEADLINE),
                start: Instant::now(),
                out: Vec::new(),
            }
        }

        fn push_all(
            &mut self,
            at_ms: u64,
            shards: impl IntoIterator<Item = (ShardHeader, Vec<u8>)>,
        ) -> Vec<Outcome> {
            let now = self.start + Duration::from_millis(at_ms);
            let xr = i64::try_from(at_ms).expect("small") + 1;
            for (header, payload) in shards {
                self.reassembler
                    .push(&header, &payload, (now, xr), &mut self.out);
            }
            std::mem::take(&mut self.out)
        }

        fn expire(&mut self, at_ms: u64) -> Vec<Outcome> {
            let now = self.start + Duration::from_millis(at_ms);
            self.reassembler.expire(now, &mut self.out);
            std::mem::take(&mut self.out)
        }
    }

    fn summary(outcomes: &[Outcome]) -> Vec<String> {
        outcomes
            .iter()
            .map(|outcome| match outcome {
                Outcome::Delivered(frame) => format!("delivered {}", frame.frame_index),
                Outcome::Dropped { frame_index, .. } => format!("dropped {frame_index}"),
                Outcome::RequestIdr { frame_index, .. } => format!("idr {frame_index}"),
            })
            .collect()
    }

    #[test]
    fn delivers_a_frame_rebuilt_from_parity() {
        let mut harness = Harness::new();
        let mut frame = shards(0, true, 3000);
        frame.remove(1);
        frame.remove(4);
        let outcomes = harness.push_all(0, frame);
        let [Outcome::Delivered(delivered)] = outcomes.as_slice() else {
            panic!("expected one frame, got {:?}", summary(&outcomes));
        };
        assert_eq!(delivered.bitstream().len(), 3000);
        assert_eq!(delivered.bitstream()[..3], [0, 1, 2]);
        assert_eq!(delivered.metadata.flags, FrameFlags::KEYFRAME);
        assert_eq!(delivered.first_shard_received, 1);
    }

    #[test]
    fn waits_for_a_keyframe_at_session_start() {
        let mut harness = Harness::new();
        assert_eq!(
            summary(&harness.push_all(0, shards(0, false, 500))),
            ["dropped 0", "idr 0"]
        );
        assert_eq!(
            summary(&harness.push_all(10, shards(1, true, 500))),
            ["delivered 1"]
        );
        assert_eq!(
            summary(&harness.push_all(20, shards(2, false, 500))),
            ["delivered 2"]
        );
    }

    #[test]
    fn incomplete_frame_past_its_deadline_requests_an_idr() {
        let mut harness = Harness::new();
        harness.push_all(0, shards(0, true, 500));
        let mut partial = shards(1, false, 3000);
        partial.truncate(5);
        assert!(harness.push_all(10, partial).is_empty());
        assert!(harness.expire(59).is_empty());
        assert_eq!(summary(&harness.expire(60)), ["dropped 1", "idr 1"]);
        assert_eq!(
            harness.reassembler.next_deadline(),
            None,
            "nothing is pending"
        );
    }

    #[test]
    fn newer_frame_gives_up_older_ones_and_needs_a_keyframe() {
        let mut harness = Harness::new();
        harness.push_all(0, shards(0, true, 500));
        let mut partial = shards(1, false, 3000);
        partial.truncate(5);
        harness.push_all(10, partial);
        // Frame 2 never arrives at all.
        assert_eq!(
            summary(&harness.push_all(30, shards(3, false, 500))),
            ["dropped 1", "dropped 3", "idr 1"]
        );
        // Requests are spaced by the deadline while the keyframe is missing.
        assert_eq!(
            summary(&harness.push_all(40, shards(4, false, 500))),
            ["dropped 4"]
        );
        assert_eq!(
            summary(&harness.push_all(80, shards(5, false, 500))),
            ["dropped 5", "idr 5"]
        );
        assert_eq!(
            summary(&harness.push_all(90, shards(6, true, 500))),
            ["delivered 6"]
        );
        // Late shards of finished frames are ignored.
        assert!(harness.push_all(95, shards(4, true, 500)).is_empty());
    }

    #[test]
    fn reset_forgets_frames_and_waits_for_a_keyframe() {
        let mut harness = Harness::new();
        harness.push_all(0, shards(7, true, 500));
        harness.reassembler.reset();
        assert_eq!(
            summary(&harness.push_all(10, shards(3, false, 500))),
            ["dropped 3", "idr 3"]
        );
    }

    #[test]
    fn counts_complete_recovered_and_lost_frames() {
        let mut harness = Harness::new();
        harness.push_all(0, shards(0, true, 3000));
        let mut recovered = shards(1, false, 3000);
        recovered.remove(1);
        harness.push_all(10, recovered);
        // Frame 2 never arrives, and frame 3 is still incomplete at its
        // deadline.
        let mut partial = shards(3, false, 3000);
        partial.truncate(5);
        harness.push_all(20, partial);
        harness.expire(70);
        harness.reassembler.reset();
        harness.push_all(80, shards(9, true, 500));
        // Frame 11 completes before frame 10.
        let mut overtaken = shards(10, false, 3000);
        overtaken.truncate(5);
        harness.push_all(90, overtaken);
        harness.push_all(100, shards(11, false, 500));

        assert_eq!(
            harness.reassembler.stats(),
            [
                ReassemblyStats {
                    complete: 3,
                    recovered: 1,
                    lost: 3,
                },
                ReassemblyStats::default(),
            ]
        );
    }
}
