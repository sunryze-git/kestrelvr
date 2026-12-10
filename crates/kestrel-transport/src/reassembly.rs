//! Rebuilds frames from media shards on the client, passes on only frames
//! whose reference the decoder has, and decides when a stream needs a
//! recovery frame (protocol.md sections 4.11 and 5.3).

use std::mem;
use std::num::NonZeroI64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kestrel_fec::{Config, DecodeError, Decoder, ShardMeta};
use kestrel_proto::datagram::ShardHeader;
use kestrel_proto::feedback::FrameTimes;
use kestrel_proto::frame::{FrameMetadata, FramePayload};

use crate::{Eye, MAX_BLOCK_SHARDS, lock};

/// Partial frames kept per stream. Older ones are given up first.
const MAX_PENDING: usize = 16;

/// First FEC blocks stored inline in each `PendingFrame` (4 blocks cover up to
/// ~1.1 MB frames with no per-frame block-table allocation).
const INLINE_BLOCKS: usize = 4;

/// Decoders kept per stream for the next frames, with their shard slabs.
const MAX_POOLED_DECODERS: usize = 4;

/// Delivered frame buffers kept for the next frames.
const MAX_POOLED_FRAMES: usize = 8;

/// Largest delivered frame buffer kept for reuse.
const MAX_POOLED_FRAME_BYTES: usize = 8 << 20;

/// How long a reordering the stream showed keeps counting towards the
/// tolerance for shards that have not arrived yet.
const REORDER_MEMORY: Duration = Duration::from_secs(1);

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
    payload: FrameBuffer,
    bitstream_start: usize,
}

impl ReceivedFrame {
    /// The encoded video frame.
    #[must_use]
    pub fn bitstream(&self) -> &[u8] {
        &self.payload.bytes[self.bitstream_start..]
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

/// The bytes of a delivered frame. Dropping it hands the buffer back to the
/// reassembler for a later frame.
#[derive(Debug)]
struct FrameBuffer {
    bytes: Vec<u8>,
    pool: Option<FramePool>,
}

impl Clone for FrameBuffer {
    fn clone(&self) -> Self {
        Self {
            bytes: self.bytes.clone(),
            pool: None,
        }
    }
}

impl PartialEq for FrameBuffer {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
    }
}

impl Drop for FrameBuffer {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.give_back(mem::take(&mut self.bytes));
        }
    }
}

/// Buffers of delivered frames, shared with the frames the app still holds.
#[derive(Debug, Clone)]
struct FramePool(Arc<Mutex<Vec<Vec<u8>>>>);

impl FramePool {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::with_capacity(MAX_POOLED_FRAMES))))
    }

    /// A buffer holding a copy of `bytes`.
    fn frame_buffer(&self, bytes: &[u8]) -> FrameBuffer {
        let mut buffer = lock(&self.0).pop().unwrap_or_default();
        buffer.extend_from_slice(bytes);
        FrameBuffer {
            bytes: buffer,
            pool: Some(self.clone()),
        }
    }

    fn give_back(&self, mut buffer: Vec<u8>) {
        let mut pooled = lock(&self.0);
        if pooled.len() < MAX_POOLED_FRAMES && buffer.capacity() <= MAX_POOLED_FRAME_BYTES {
            buffer.clear();
            pooled.push(buffer);
        }
    }
}

/// What became of one eye's frames in reassembly, counted since the client
/// started. A frame that reassembles counts once, even if the client then
/// drops it because the frame it references was not delivered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReassemblyStats {
    /// Rebuilt from data shards alone.
    pub complete: u64,
    /// Rebuilt with at least one block recovered from parity shards.
    pub recovered: u64,
    /// Never rebuilt: a block lost more shards than it has parity shards,
    /// the frame was given up at its deadline or overtaken by a newer frame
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
    /// Send `RecoveryRequest` for this stream, naming the first frame that
    /// could not be decoded and the frame the server may reference instead.
    RequestRecovery {
        eye: Eye,
        frame_index: u32,
        reference: Option<u32>,
    },
}

#[derive(Debug)]
pub(crate) struct Reassembler {
    /// How long after its first shard a frame may stay incomplete. Also how
    /// long an unanswered `RecoveryRequest` waits before it is repeated.
    deadline: Duration,
    server_minor: u16,
    /// Last validated FEC config, keyed by shard payload length.
    cached_config: Option<(usize, Config)>,
    frame_pool: FramePool,
    streams: [StreamState; 2],
}

impl Reassembler {
    pub(crate) fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            server_minor: 0,
            cached_config: None,
            frame_pool: FramePool::new(),
            streams: [StreamState::new(), StreamState::new()],
        }
    }

    /// Forgets every frame, for a new or resumed session with a server of
    /// minor version `server_minor`. Each stream then waits for a keyframe.
    /// The counts are kept.
    pub(crate) fn reset(&mut self, server_minor: u16) {
        self.server_minor = server_minor;
        for stream in &mut self.streams {
            let mut counter_pool = mem::take(&mut stream.counter_pool);
            let mut decoder_pool = mem::take(&mut stream.decoder_pool);
            for frame in stream.pending.drain(..) {
                recycle_counters(&mut counter_pool, frame.counters);
                recycle_decoder(&mut decoder_pool, frame.decoder);
            }
            *stream = StreamState {
                stats: stream.stats,
                counter_pool,
                decoder_pool,
                ..StreamState::new()
            };
        }
    }

    /// The counts of each eye, left first.
    pub(crate) fn stats(&self) -> [ReassemblyStats; 2] {
        self.streams.each_ref().map(|stream| stream.stats)
    }

    fn config_for(&mut self, shard_payload: usize) -> Option<Config> {
        if let Some((len, config)) = self.cached_config
            && len == shard_payload
        {
            return Some(config);
        }
        let config = Config::new(shard_payload, MAX_BLOCK_SHARDS).ok()?;
        self.cached_config = Some((shard_payload, config));
        Some(config)
    }

    pub(crate) fn push(
        &mut self,
        header: &ShardHeader,
        payload: &[u8],
        now: Instant,
        mut xr_now: impl FnMut() -> i64,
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
        let requests = self.requests();
        let frame_index = header.frame_index;
        let stream = &mut self.streams[eye.index()];
        stream.observe_order(header.counter, now);
        if stream
            .last_finished
            .is_some_and(|last| !is_newer(frame_index, last))
        {
            return;
        }
        let mut first_xr = None;
        let existing = stream.position(frame_index);
        let position = if let Some(position) = existing {
            position
        } else {
            let Some(config) = self.config_for(payload.len()) else {
                return;
            };
            let stream = &mut self.streams[eye.index()];
            if stream.pending.len() >= MAX_PENDING
                && let Some(oldest) = stream.oldest(|_| true)
            {
                stream.fail(eye, oldest, now, requests, out);
            }
            let counters = stream.counter_pool.pop().unwrap_or_default();
            let decoder = match stream.decoder_pool.pop() {
                Some(mut decoder) => {
                    decoder.reset_with(config);
                    decoder
                }
                None => Decoder::new(config),
            };
            let xr = xr_now();
            first_xr = Some(xr);
            stream.pending.push(PendingFrame::new(
                frame_index,
                payload.len(),
                decoder,
                xr,
                now,
                counters,
            ));
            stream.pending.len() - 1
        };
        let stream = &mut self.streams[eye.index()];
        let frame = &mut stream.pending[position];
        // A valid duplicate shard or trailing parity shard of an already
        // recovered block has no effect on `Decoder`, so skip it.
        if frame.is_shard_redundant(header, payload.len()) {
            frame.note_arrival(header);
            let settled = stream.settled;
            if self.server_minor >= 1
                && let Some(lost) = stream.oldest(|frame| frame.cannot_complete(settled))
            {
                stream.fail(eye, lost, now, requests, out);
            }
            return;
        }
        let meta = ShardMeta {
            block: header.block_index,
            index: header.shard_index,
            data_count: header.data_shards,
            parity_count: header.parity_shards,
        };
        let decoder = &mut frame.decoder;
        match decoder.push_slice(meta, payload) {
            Ok(Some(bytes)) => {
                let bytes = self.frame_pool.frame_buffer(bytes);
                if decoder.used_parity() {
                    stream.stats.recovered += 1;
                } else {
                    stream.stats.complete += 1;
                }
                let done_xr = first_xr.unwrap_or_else(xr_now);
                stream.complete(eye, frame_index, bytes, (now, done_xr), requests, out);
            }
            Ok(None) => {
                frame.note_arrival(header);
                let settled = stream.settled;
                // From 1.1 the server sends each frame's shards in order
                // (protocol.md section 5.2), so a shard missing before later
                // ones of its frame is lost.
                if self.server_minor >= 1
                    && let Some(lost) = stream.oldest(|frame| frame.cannot_complete(settled))
                {
                    stream.fail(eye, lost, now, requests, out);
                }
            }
            Err(DecodeError::Inconsistent(_)) => {
                stream.fail(eye, frame_index, now, requests, out);
            }
            Err(error) => tracing::debug!("dropping a malformed shard: {error}"),
        }
    }

    /// Whether either eye has an incomplete frame awaiting more shards.
    pub(crate) fn has_pending(&self) -> bool {
        self.streams.iter().any(|stream| !stream.pending.is_empty())
    }

    /// Gives up on frames that passed their deadline.
    pub(crate) fn expire(&mut self, now: Instant, out: &mut Vec<Outcome>) {
        let (deadline, requests) = (self.deadline, self.requests());
        for (eye, stream) in Eye::BOTH.into_iter().zip(&mut self.streams) {
            while let Some(expired) = stream.oldest(|frame| frame.started + deadline <= now) {
                stream.fail(eye, expired, now, requests, out);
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

    /// The app did not take a delivered frame, so its decoder still holds
    /// the frame `frame_index` references, or nothing for a keyframe.
    pub(crate) fn not_taken(
        &mut self,
        eye: Eye,
        frame_index: u32,
        reference: Option<u32>,
        now: Instant,
        out: &mut Vec<Outcome>,
    ) {
        let requests = self.requests();
        let stream = &mut self.streams[eye.index()];
        stream.decodable = reference;
        stream.request(eye, frame_index, Cause::Lost, now, requests, out);
    }

    /// The app's decoder failed, and the app has asked for a keyframe.
    /// Frames are dropped until one arrives.
    pub(crate) fn keyframe_requested(&mut self, eye: Eye, now: Instant) {
        let stream = &mut self.streams[eye.index()];
        stream.decodable = None;
        stream.last_request = Some(now);
    }

    fn requests(&self) -> Requests {
        Requests {
            interval: self.deadline,
            with_reference: self.server_minor >= 2,
        }
    }
}

/// How a stream asks for recovery.
#[derive(Debug, Clone, Copy)]
struct Requests {
    /// How long an unanswered request waits before it is repeated.
    interval: Duration,
    /// The server can recover from a reference frame (protocol 1.2), so
    /// requests name one, and every lost frame gets its own request.
    with_reference: bool,
}

/// Why a frame will not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// It was not reassembled, or the app did not take it.
    Lost,
    /// The frame it references was not delivered.
    Unreferenced,
}

#[derive(Debug)]
struct StreamState {
    pending: Vec<PendingFrame>,
    /// Recycled `PendingFrame::counters` buffers to avoid per-frame allocations.
    counter_pool: Vec<Vec<(u64, u8, u16)>>,
    /// Reset decoders that keep their slabs for the next frames.
    decoder_pool: Vec<Decoder>,
    /// Newest frame delivered or given up on.
    last_finished: Option<u32>,
    /// The last frame delivered, if every frame its reference chain needs
    /// was delivered too. A frame that is not a keyframe is delivered only
    /// if it references this one.
    decodable: Option<u32>,
    /// When the last request since a frame was delivered was sent.
    last_request: Option<Instant>,
    stats: ReassemblyStats,
    /// Highest packet counter received on the stream.
    newest_counter: Option<u64>,
    /// Shards with a counter up to this one have arrived unless they are
    /// lost: the newest counter less a margin for the reordering the stream
    /// has shown.
    settled: u64,
    reordering: Reordering,
}

/// How far behind the newest counter shards have arrived recently.
#[derive(Debug, Clone, Copy)]
struct Reordering {
    since: Option<Instant>,
    /// Deepest reordering since `since`.
    current: u64,
    /// Deepest reordering in the interval before.
    previous: u64,
}

/// Per-block arrival bitset and shape, supporting O(1) prefix arrival counts.
#[derive(Debug, Clone, Copy)]
struct BlockTrack {
    data_shards: u16,
    parity_shards: u16,
    received_count: u16,
    /// Bit `i` is set if shard `i` (`0..255`) arrived.
    bits: [u64; 4],
}

impl BlockTrack {
    fn new(data_shards: u16, parity_shards: u16) -> Self {
        Self {
            data_shards,
            parity_shards,
            received_count: 0,
            bits: [0; 4],
        }
    }

    fn has_shard(self, index: u16) -> bool {
        let idx = usize::from(index);
        let word = idx >> 6;
        word < 4 && (self.bits[word] & (1u64 << (idx & 63)) != 0)
    }

    fn mark(&mut self, index: u16) {
        let idx = usize::from(index);
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        if self.bits[word] & bit == 0 {
            self.bits[word] |= bit;
            self.received_count += 1;
        }
    }

    fn is_recovered(self) -> bool {
        self.received_count >= self.data_shards
    }

    /// Number of distinct arrived shards in this block with index `< passed`.
    fn received_before(self, passed: u16) -> u16 {
        let passed = usize::from(passed);
        let full_words = passed / 64;
        let rem_bits = passed & 63;
        let mut count = 0u32;
        for word in &self.bits[..full_words] {
            count += word.count_ones();
        }
        if rem_bits > 0 && full_words < 4 {
            let mask = (1u64 << rem_bits) - 1;
            count += (self.bits[full_words] & mask).count_ones();
        }
        #[allow(clippy::cast_possible_truncation)]
        let total = count as u16;
        total
    }
}

#[derive(Debug)]
struct PendingFrame {
    index: u32,
    shard_payload: usize,
    decoder: Decoder,
    first_shard_received: i64,
    started: Instant,
    /// `(counter, block_index, shard_index)` of arrived shards, sorted by `counter`.
    counters: Vec<(u64, u8, u16)>,
    inline_blocks: [Option<BlockTrack>; INLINE_BLOCKS],
    extra_blocks: Vec<Option<BlockTrack>>,
    /// Smallest block index (`0..=256`) that has not yet reached `data_shards`.
    first_unrecovered: u16,
}

fn recycle_counters(pool: &mut Vec<Vec<(u64, u8, u16)>>, mut counters: Vec<(u64, u8, u16)>) {
    if pool.len() < MAX_PENDING {
        counters.clear();
        pool.push(counters);
    }
}

fn recycle_decoder(pool: &mut Vec<Decoder>, mut decoder: Decoder) {
    if pool.len() < MAX_POOLED_DECODERS {
        decoder.reset();
        pool.push(decoder);
    }
}

impl PendingFrame {
    fn new(
        index: u32,
        shard_payload: usize,
        decoder: Decoder,
        first_shard_received: i64,
        started: Instant,
        counters: Vec<(u64, u8, u16)>,
    ) -> Self {
        Self {
            index,
            shard_payload,
            decoder,
            first_shard_received,
            started,
            counters,
            inline_blocks: [None; INLINE_BLOCKS],
            extra_blocks: Vec::new(),
            first_unrecovered: 0,
        }
    }

    fn block(&self, block_index: u8) -> Option<BlockTrack> {
        let idx = usize::from(block_index);
        if idx < INLINE_BLOCKS {
            self.inline_blocks[idx]
        } else {
            self.extra_blocks
                .get(idx - INLINE_BLOCKS)
                .copied()
                .flatten()
        }
    }

    fn block_mut(
        &mut self,
        block_index: u8,
        data_shards: u16,
        parity_shards: u16,
    ) -> &mut BlockTrack {
        let idx = usize::from(block_index);
        let slot = if idx < INLINE_BLOCKS {
            &mut self.inline_blocks[idx]
        } else {
            let extra = idx - INLINE_BLOCKS;
            if self.extra_blocks.len() <= extra {
                self.extra_blocks.resize(extra + 1, None);
            }
            &mut self.extra_blocks[extra]
        };
        slot.get_or_insert_with(|| BlockTrack::new(data_shards, parity_shards))
    }

    /// True if `Decoder::push` is guaranteed to accept this shard as a no-op
    /// `Ok(None)`: valid payload size, matching already-validated block shape,
    /// valid shard index, and either the block is already recovered or the
    /// shard is a duplicate.
    fn is_shard_redundant(&self, header: &ShardHeader, payload_len: usize) -> bool {
        if payload_len != self.shard_payload {
            return false;
        }
        let Some(block) = self.block(header.block_index) else {
            return false;
        };
        if header.data_shards != block.data_shards || header.parity_shards != block.parity_shards {
            return false;
        }
        if header.shard_index >= block.data_shards + block.parity_shards {
            return false;
        }
        block.is_recovered() || block.has_shard(header.shard_index)
    }

    fn note_arrival(&mut self, header: &ShardHeader) {
        let block = self.block_mut(header.block_index, header.data_shards, header.parity_shards);
        block.mark(header.shard_index);
        if block.is_recovered() && u16::from(header.block_index) == self.first_unrecovered {
            while let Ok(idx) = u8::try_from(self.first_unrecovered) {
                if self.block(idx).is_some_and(BlockTrack::is_recovered) {
                    self.first_unrecovered += 1;
                } else {
                    break;
                }
            }
        }
        let entry = (header.counter, header.block_index, header.shard_index);
        if self
            .counters
            .last()
            .is_none_or(|&(last_counter, ..)| header.counter >= last_counter)
        {
            self.counters.push(entry);
        } else {
            let pos = self
                .counters
                .iter()
                .rposition(|&(c, ..)| c <= header.counter)
                .map_or(0, |i| i + 1);
            self.counters.insert(pos, entry);
        }
    }

    /// Whether a block has lost more shards than parity can replace,
    /// counting a shard as lost once a later shard of the frame has arrived
    /// with a counter up to `settled`.
    fn cannot_complete(&self, settled: u64) -> bool {
        let Some(&(last_counter, last_block, last_index)) = self.counters.last() else {
            return false;
        };
        let (last_block, last_index) = if last_counter <= settled {
            (last_block, last_index)
        } else {
            let idx = self.counters.partition_point(|&(c, ..)| c <= settled);
            let Some(&(_, b, s)) = idx.checked_sub(1).and_then(|i| self.counters.get(i)) else {
                return false;
            };
            (b, s)
        };
        // Every block before `last_block` has all `data + parity` shards passed,
        // so missing > parity is equivalent to received < data (not recovered).
        if self.first_unrecovered < u16::from(last_block) {
            return true;
        }
        let Some(block) = self.block(last_block) else {
            return true;
        };
        let passed = last_index + 1;
        let received = block.received_before(passed);
        passed.saturating_sub(received) > block.parity_shards
    }
}

impl StreamState {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
            counter_pool: Vec::new(),
            decoder_pool: Vec::new(),
            last_finished: None,
            decodable: None,
            last_request: None,
            stats: ReassemblyStats::default(),
            newest_counter: None,
            settled: 0,
            reordering: Reordering {
                since: None,
                current: 0,
                previous: 0,
            },
        }
    }

    /// Tracks the newest counter and how far behind it shards arrive.
    fn observe_order(&mut self, counter: u64, now: Instant) {
        let reordering = &mut self.reordering;
        if reordering
            .since
            .is_none_or(|since| now.duration_since(since) >= REORDER_MEMORY)
        {
            reordering.since = Some(now);
            reordering.previous = reordering.current;
            reordering.current = 0;
        }
        match self.newest_counter {
            Some(newest) if counter < newest => {
                reordering.current = reordering.current.max(newest - counter);
            }
            _ => self.newest_counter = Some(counter),
        }
        // Twice the deepest recent reordering, as a margin for deeper ones.
        let tolerance = 2 * reordering.current.max(reordering.previous);
        self.settled = self.newest_counter.unwrap_or(0).saturating_sub(tolerance);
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
        let mut i = 0;
        while i < self.pending.len() {
            if self.pending[i].index == frame_index {
                let frame = self.pending.remove(i);
                first_shard = Some(frame.first_shard_received);
                recycle_counters(&mut self.counter_pool, frame.counters);
                recycle_decoder(&mut self.decoder_pool, frame.decoder);
            } else if is_newer(frame_index, self.pending[i].index) {
                let frame = self.pending.remove(i);
                out.push(Outcome::Dropped {
                    eye,
                    frame_index: frame.index,
                    first_shard_received: frame.first_shard_received,
                });
                dropped += 1;
                recycle_counters(&mut self.counter_pool, frame.counters);
                recycle_decoder(&mut self.decoder_pool, frame.decoder);
            } else {
                i += 1;
            }
        }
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
        payload: FrameBuffer,
        (now, xr_now): (Instant, i64),
        requests: Requests,
        out: &mut Vec<Outcome>,
    ) {
        let (first_shard, first_missing) = self.finish(eye, frame_index, out);
        let first_shard_received = first_shard.unwrap_or(xr_now);
        let decoded = FramePayload::decode(&payload.bytes)
            .map(|frame| (frame.metadata, payload.bytes.len() - frame.bitstream.len()));
        match decoded {
            Ok((metadata, bitstream_start))
                if metadata
                    .reference_of(frame_index)
                    .is_none_or(|reference| self.decodable == Some(reference)) =>
            {
                self.decodable = Some(frame_index);
                self.last_request = None;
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
                // Frames between the previous finished one and this one were
                // not reassembled.
                let (first_undecodable, cause) = match first_missing {
                    Some(missing) => (missing, Cause::Lost),
                    None => (frame_index, Cause::Unreferenced),
                };
                self.request(eye, first_undecodable, cause, now, requests, out);
            }
        }
    }

    fn fail(
        &mut self,
        eye: Eye,
        frame_index: u32,
        now: Instant,
        requests: Requests,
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
        self.request(
            eye,
            first_missing.unwrap_or(frame_index),
            Cause::Lost,
            now,
            requests,
            out,
        );
    }

    /// Asks for recovery, unless a request is outstanding. With a 1.2
    /// server every lost frame is requested, because the server ignores
    /// requests it has already answered and the lost frame may have been
    /// the answer.
    fn request(
        &mut self,
        eye: Eye,
        frame_index: u32,
        cause: Cause,
        now: Instant,
        requests: Requests,
        out: &mut Vec<Outcome>,
    ) {
        let due = (requests.with_reference && cause == Cause::Lost)
            || self
                .last_request
                .is_none_or(|last| now.duration_since(last) >= requests.interval);
        if due {
            self.last_request = Some(now);
            out.push(Outcome::RequestRecovery {
                eye,
                frame_index,
                reference: self.decodable.filter(|_| requests.with_reference),
            });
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
    use kestrel_proto::frame::FrameFlags;
    use kestrel_proto::{Fov, Pose};

    use super::*;

    const DEADLINE: Duration = Duration::from_millis(50);

    fn shards(frame_index: u32, keyframe: bool, len: usize) -> Vec<(ShardHeader, Vec<u8>)> {
        frame_shards(frame_index, keyframe, None, len)
    }

    /// A P frame that names the frame it references, as from a 1.2 server.
    fn referencing(frame_index: u32, reference: u32, len: usize) -> Vec<(ShardHeader, Vec<u8>)> {
        frame_shards(frame_index, false, Some(reference), len)
    }

    fn frame_shards(
        frame_index: u32,
        keyframe: bool,
        reference: Option<u32>,
        len: usize,
    ) -> Vec<(ShardHeader, Vec<u8>)> {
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
            reference,
            foveation: None,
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
        /// Packet counters handed out by `send`.
        sent: u64,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                reassembler: Reassembler::new(DEADLINE),
                start: Instant::now(),
                out: Vec::new(),
                sent: 0,
            }
        }

        /// A harness for a 1.1 server, which sends shards in order.
        fn in_order() -> Self {
            let mut harness = Self::new();
            harness.reassembler.reset(1);
            harness
        }

        /// A harness for a 1.2 server, which recovers from a reference.
        fn recovering() -> Self {
            let mut harness = Self::new();
            harness.reassembler.reset(2);
            harness
        }

        /// Gives the shards packet counters in the order the server sends
        /// them.
        fn send(&mut self, shards: Vec<(ShardHeader, Vec<u8>)>) -> Vec<(ShardHeader, Vec<u8>)> {
            shards
                .into_iter()
                .map(|(header, payload)| {
                    self.sent += 1;
                    (
                        ShardHeader {
                            counter: self.sent,
                            ..header
                        },
                        payload,
                    )
                })
                .collect()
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
                    .push(&header, &payload, now, || xr, &mut self.out);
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
                Outcome::RequestRecovery {
                    frame_index,
                    reference: None,
                    ..
                } => format!("request {frame_index}"),
                Outcome::RequestRecovery {
                    frame_index,
                    reference: Some(reference),
                    ..
                } => format!("request {frame_index} from {reference}"),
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
            ["dropped 0", "request 0"]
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
    fn incomplete_frame_past_its_deadline_requests_a_keyframe() {
        let mut harness = Harness::new();
        harness.push_all(0, shards(0, true, 500));
        let mut partial = shards(1, false, 3000);
        partial.truncate(5);
        assert!(harness.push_all(10, partial).is_empty());
        assert!(harness.expire(59).is_empty());
        assert_eq!(summary(&harness.expire(60)), ["dropped 1", "request 1"]);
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
            ["dropped 1", "dropped 3", "request 1"]
        );
        // Requests are spaced by the deadline while the keyframe is missing.
        assert_eq!(
            summary(&harness.push_all(40, shards(4, false, 500))),
            ["dropped 4"]
        );
        assert_eq!(
            summary(&harness.push_all(80, shards(5, false, 500))),
            ["dropped 5", "request 5"]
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
        harness.reassembler.reset(0);
        assert_eq!(
            summary(&harness.push_all(10, shards(3, false, 500))),
            ["dropped 3", "request 3"]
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
        harness.reassembler.reset(0);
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

    /// Frame 1 of 3000 bytes with one more data shard missing from the
    /// middle of its block than the block has parity shards, in send order.
    fn frame_short_of_parity(harness: &mut Harness) -> Vec<(ShardHeader, Vec<u8>)> {
        let mut frame = harness.send(shards(1, false, 3000));
        let parity = usize::from(frame[0].0.parity_shards);
        frame.drain(2..3 + parity);
        frame
    }

    #[test]
    fn a_block_short_of_parity_is_lost_once_later_shards_arrive() {
        let mut harness = Harness::in_order();
        let keyframe = harness.send(shards(0, true, 500));
        harness.push_all(0, keyframe);
        let mut frame = frame_short_of_parity(&mut harness);
        let tail = frame.split_off(3);
        // Shards 0 and 1 and the first after the gap.
        assert_eq!(
            summary(&harness.push_all(10, frame)),
            ["dropped 1", "request 1"]
        );
        assert!(harness.push_all(11, tail).is_empty());
        let next = harness.send(shards(2, true, 500));
        assert_eq!(summary(&harness.push_all(20, next)), ["delivered 2"]);
        assert_eq!(harness.reassembler.stats()[0].lost, 1);
    }

    #[test]
    fn without_send_order_the_loss_waits_for_the_next_frame() {
        let mut harness = Harness::new();
        let keyframe = harness.send(shards(0, true, 500));
        harness.push_all(0, keyframe);
        let frame = frame_short_of_parity(&mut harness);
        assert!(harness.push_all(10, frame).is_empty());
        let next = harness.send(shards(2, false, 500));
        assert_eq!(
            summary(&harness.push_all(20, next)),
            ["dropped 1", "dropped 2", "request 1"]
        );
    }

    #[test]
    fn shards_within_the_reordering_seen_are_waited_for() {
        let mut harness = Harness::in_order();
        let keyframe = harness.send(shards(0, true, 500));
        harness.push_all(0, keyframe);
        // Frame 1 arrives with shard 5 three places early.
        let mut frame = harness.send(shards(1, false, 3000));
        let early = frame.remove(5);
        frame.insert(2, early);
        assert_eq!(summary(&harness.push_all(10, frame)), ["delivered 1"]);
        // Frame 2 arrives with more shards than parity late, but not later
        // than twice what frame 1 showed.
        let mut frame = harness.send(shards(2, false, 3000));
        let parity = usize::from(frame[0].0.parity_shards);
        let late: Vec<_> = frame.drain(2..3 + parity).collect();
        let rest = frame.split_off(4);
        assert!(harness.push_all(20, frame).is_empty());
        assert!(harness.push_all(21, late).is_empty());
        assert_eq!(summary(&harness.push_all(22, rest)), ["delivered 2"]);
    }

    #[test]
    fn recovery_frame_referencing_the_last_delivered_one_is_delivered() {
        let mut harness = Harness::recovering();
        let keyframe = harness.send(shards(0, true, 500));
        harness.push_all(0, keyframe);
        let first = harness.send(referencing(1, 0, 500));
        assert_eq!(summary(&harness.push_all(10, first)), ["delivered 1"]);
        let mut lost = harness.send(referencing(2, 1, 3000));
        let parity = usize::from(lost[0].0.parity_shards);
        lost.drain(2..3 + parity);
        assert_eq!(
            summary(&harness.push_all(20, lost)),
            ["dropped 2", "request 2 from 1"]
        );
        // Sent before the request arrived, so it references the lost frame.
        let next = harness.send(referencing(3, 2, 500));
        assert_eq!(summary(&harness.push_all(30, next)), ["dropped 3"]);
        let recovery = harness.send(referencing(4, 1, 500));
        assert_eq!(summary(&harness.push_all(40, recovery)), ["delivered 4"]);
        let after = harness.send(referencing(5, 4, 500));
        assert_eq!(summary(&harness.push_all(50, after)), ["delivered 5"]);
    }

    #[test]
    fn every_lost_frame_is_requested_with_a_1_2_server() {
        let mut harness = Harness::recovering();
        let keyframe = harness.send(shards(0, true, 500));
        harness.push_all(0, keyframe);
        let mut partial = harness.send(shards(1, false, 3000));
        partial.truncate(5);
        harness.push_all(10, partial);
        let next = harness.send(referencing(2, 1, 500));
        assert_eq!(
            summary(&harness.push_all(20, next)),
            ["dropped 1", "dropped 2", "request 1 from 0"]
        );
        // The answer is lost as well, and is asked for again at once.
        let mut answer = harness.send(shards(3, false, 3000));
        answer.truncate(5);
        harness.push_all(25, answer);
        let next = harness.send(referencing(4, 3, 500));
        assert_eq!(
            summary(&harness.push_all(30, next)),
            ["dropped 3", "dropped 4", "request 3 from 0"]
        );
        // Frames that only miss their reference are not asked for again
        // before the deadline.
        let next = harness.send(referencing(5, 4, 500));
        assert_eq!(summary(&harness.push_all(40, next)), ["dropped 5"]);
        let next = harness.send(referencing(6, 5, 500));
        assert_eq!(
            summary(&harness.push_all(80, next)),
            ["dropped 6", "request 6 from 0"]
        );
    }

    #[test]
    fn a_frame_the_app_did_not_take_is_not_a_reference() {
        let mut harness = Harness::recovering();
        {
            let shards = harness.send(shards(0, true, 500));
            harness.push_all(0, shards)
        };
        {
            let shards = harness.send(referencing(1, 0, 500));
            harness.push_all(10, shards)
        };
        harness
            .reassembler
            .not_taken(Eye::Left, 1, Some(0), harness.start, &mut harness.out);
        assert_eq!(
            summary(&std::mem::take(&mut harness.out)),
            ["request 1 from 0"]
        );
        assert_eq!(
            summary(&{
                let shards = harness.send(referencing(2, 1, 500));
                harness.push_all(20, shards)
            }),
            ["dropped 2"]
        );
        assert_eq!(
            summary(&{
                let shards = harness.send(referencing(3, 0, 500));
                harness.push_all(30, shards)
            }),
            ["delivered 3"]
        );
    }

    #[test]
    fn after_a_decoder_failure_only_a_keyframe_is_delivered() {
        let mut harness = Harness::recovering();
        {
            let shards = harness.send(shards(0, true, 500));
            harness.push_all(0, shards)
        };
        {
            let shards = harness.send(referencing(1, 0, 500));
            harness.push_all(10, shards)
        };
        harness
            .reassembler
            .keyframe_requested(Eye::Left, harness.start + Duration::from_millis(15));
        assert_eq!(
            summary(&{
                let shards = harness.send(referencing(2, 1, 500));
                harness.push_all(20, shards)
            }),
            ["dropped 2"]
        );
        assert_eq!(
            summary(&{
                let shards = harness.send(shards(3, true, 500));
                harness.push_all(30, shards)
            }),
            ["delivered 3"]
        );
    }

    /// Reference O(N) scan of `cannot_complete` matching the original specification.
    fn reference_cannot_complete(
        arrived: &[(u8, u16, u64)],
        blocks: &[Option<(u16, u16)>],
        settled: u64,
    ) -> bool {
        let Some(&(last_block, last_index, _)) = arrived
            .iter()
            .filter(|(.., counter)| *counter <= settled)
            .max_by_key(|(.., counter)| *counter)
        else {
            return false;
        };
        (0..=last_block).any(|block| {
            let Some(Some((shards, parity))) = blocks.get(usize::from(block)) else {
                return true;
            };
            let passed = if block == last_block {
                last_index + 1
            } else {
                *shards
            };
            let received = arrived
                .iter()
                .filter(|(arrived_block, index, _)| *arrived_block == block && *index < passed)
                .count();
            usize::from(passed).saturating_sub(received) > usize::from(*parity)
        })
    }

    #[test]
    fn incremental_cannot_complete_matches_reference_across_reordering_and_many_blocks() {
        let config = Config::new(200, MAX_BLOCK_SHARDS).expect("valid");
        let now = Instant::now();
        // 6 blocks (exceeding INLINE_BLOCKS = 4), each 20 data + 4 parity.
        let mut frame = PendingFrame::new(1, 200, Decoder::new(config), 1, now, Vec::new());
        let mut arrived: Vec<(u8, u16, u64)> = Vec::new();
        let mut blocks: Vec<Option<(u16, u16)>> = Vec::new();

        // Build shards with deterministic reordering, drops, and block-order gaps.
        let mut events: Vec<ShardHeader> = Vec::new();
        let mut counter = 10u64;
        for block in 0..6u8 {
            for idx in 0..24u16 {
                counter += 1;
                // Drop 3 shards in block 0 (recoverable, parity=4), 5 in block 4 (unrecoverable),
                // and skip all of block 3 temporarily to test missing earlier block.
                if (block == 0 && matches!(idx, 2 | 7 | 15))
                    || (block == 3)
                    || (block == 4 && matches!(idx, 1 | 3 | 5 | 7 | 9))
                {
                    continue;
                }
                events.push(ShardHeader {
                    stream: Eye::Left.stream(),
                    counter,
                    frame_index: 1,
                    block_index: block,
                    shard_index: idx,
                    data_shards: 20,
                    parity_shards: 4,
                    send_time_us: 0,
                });
            }
        }
        // Reorder every 7-element window.
        for chunk in events.chunks_mut(7) {
            chunk.reverse();
        }
        for header in &events {
            frame.note_arrival(header);
            let b = usize::from(header.block_index);
            if blocks.len() <= b {
                blocks.resize(b + 1, None);
            }
            blocks[b] = Some((
                header.data_shards + header.parity_shards,
                header.parity_shards,
            ));
            arrived.push((header.block_index, header.shard_index, header.counter));
            // Check across a sweep of settled watermarks (below, inside, above).
            for settled in [
                0,
                header.counter.saturating_sub(25),
                header.counter.saturating_sub(7),
                header.counter.saturating_sub(1),
                header.counter,
                header.counter + 10,
            ] {
                assert_eq!(
                    frame.cannot_complete(settled),
                    reference_cannot_complete(&arrived, &blocks, settled),
                    "mismatch at block={} idx={} counter={} settled={}",
                    header.block_index,
                    header.shard_index,
                    header.counter,
                    settled
                );
            }
        }
    }

    #[test]
    fn multiblock_trailing_parity_and_duplicates_deliver_cleanly() {
        let mut harness = Harness::recovering();
        // 15_000 bytes at 200-byte shards with max 50 shards/block produces 2 blocks.
        let frame = harness.send(shards(0, true, 15_000));
        let max_block = frame.iter().map(|(h, _)| h.block_index).max().unwrap_or(0);
        assert!(max_block >= 1, "test requires multiple blocks");
        let mut with_dups = Vec::new();
        for (i, (h, p)) in frame.into_iter().enumerate() {
            with_dups.push((h, p.clone()));
            if i == 0 || (h.block_index == 0 && h.shard_index == h.data_shards) {
                let mut dup = h;
                dup.counter = harness.sent + 1;
                harness.sent += 1;
                with_dups.push((dup, p));
            }
        }
        let outcomes = harness.push_all(0, with_dups);
        assert_eq!(summary(&outcomes), ["delivered 0"]);
    }
}
