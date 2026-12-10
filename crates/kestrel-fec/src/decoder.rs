use std::fmt;

use reed_solomon_simd::ReedSolomonDecoder;

use crate::{Config, DecodeError, LENGTH_PREFIX, MAX_BLOCKS, Shard, ShardMeta, ShardRef};

const ABSENT: u16 = u16::MAX;

/// Maximum per-frame data slab preallocated eagerly as blocks arrive. Real VR
/// frames stay well below this and hit the zero-allocation direct-indexed fast
/// path; sparse or adversarial blocks beyond this threshold store only arrived
/// shards until `k` shards arrive.
const MAX_EAGER_SLAB_BYTES: usize = 8 * 1024 * 1024;

/// Maximum slab capacity kept across [`Decoder::reset`].
const MAX_RETAINED_SLAB_BYTES: usize = 8 * 1024 * 1024;

/// Collects the shards of one frame and rebuilds it.
///
/// Create one decoder per frame with [`Decoder::new`], or keep a decoder across
/// frames with [`Decoder::push_slice`] and [`Decoder::reset`] to reuse its
/// contiguous shard slabs and Reed-Solomon workspace without steady-state heap
/// allocations.
pub struct Decoder {
    config: Config,
    /// Maps a block id (`0..MAX_BLOCKS`) to its index in `blocks`, or `ABSENT`.
    block_slot: [u16; MAX_BLOCKS],
    blocks: Vec<Block>,
    /// Contiguous storage for data shards across blocks. Its length stays at
    /// the high-water mark across [`reset`](Self::reset) so steady-state frames
    /// skip re-zeroing.
    data_slab: Vec<u8>,
    data_slab_used: usize,
    /// Contiguous storage for arrived parity shards; stays empty on lossless
    /// frames.
    parity_slab: Vec<u8>,
    parity_slab_used: usize,
    parity_entries: Vec<ParityEntry>,
    /// Arrived data shards of sparse blocks (only used beyond `MAX_EAGER_SLAB_BYTES`).
    sparse_data_entries: Vec<SparseDataEntry>,
    /// Flat `u64` word storage backing each block's received-shard bitset.
    bitset_words: Vec<u64>,
    /// Reused only when blocks arrive out of order and [`push_slice`](Self::push_slice)
    /// must return a contiguous slice.
    assembled: Vec<u8>,
    /// Reusable Reed-Solomon decoder, initialized lazily on the first lossy block.
    rs: Option<ReedSolomonDecoder>,
    /// Frame length in bytes, prefix included, known once block 0 is recovered.
    frame_length: Option<usize>,
    state: FrameState,
    used_parity: bool,
    failure: Option<DecodeError>,
    recovered_blocks: usize,
    covered_data_shards: usize,
    covered_data_bytes: u64,
    max_block_id: u8,
    blocks_in_order: bool,
}

impl fmt::Debug for Decoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Decoder")
            .field("config", &self.config)
            .field("blocks", &self.blocks.len())
            .field("frame_length", &self.frame_length)
            .field("state", &self.state)
            .field("used_parity", &self.used_parity)
            .field("failure", &self.failure)
            .finish_non_exhaustive()
    }
}

/// What was missing when a frame was abandoned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unrecoverable {
    /// Lower bound on the shards that never arrived. Blocks that were never
    /// seen count one shard per data shard they must have held, when known.
    pub shards_short: usize,
}

impl Decoder {
    /// Creates a decoder for one frame.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            block_slot: [ABSENT; MAX_BLOCKS],
            blocks: Vec::new(),
            data_slab: Vec::new(),
            data_slab_used: 0,
            parity_slab: Vec::new(),
            parity_slab_used: 0,
            parity_entries: Vec::new(),
            sparse_data_entries: Vec::new(),
            bitset_words: Vec::new(),
            assembled: Vec::new(),
            rs: None,
            frame_length: None,
            state: FrameState::Receiving,
            used_parity: false,
            failure: None,
            recovered_blocks: 0,
            covered_data_shards: 0,
            covered_data_bytes: 0,
            max_block_id: 0,
            blocks_in_order: true,
        }
    }

    /// Configuration this decoder uses.
    #[must_use]
    pub fn config(&self) -> Config {
        self.config
    }

    /// Resets per-frame state so this decoder can decode another frame while
    /// keeping its slabs and Reed-Solomon workspace allocated.
    pub fn reset(&mut self) {
        self.clear_active_blocks();
        if self.data_slab.capacity() > MAX_RETAINED_SLAB_BYTES {
            self.data_slab = Vec::new();
        }
        if self.parity_slab.capacity() > MAX_RETAINED_SLAB_BYTES {
            self.parity_slab = Vec::new();
        }
        if self.assembled.capacity() > MAX_RETAINED_SLAB_BYTES {
            self.assembled = Vec::new();
        }
        self.data_slab_used = 0;
        self.parity_slab_used = 0;
        self.frame_length = None;
        self.state = FrameState::Receiving;
        self.used_parity = false;
        self.failure = None;
        self.recovered_blocks = 0;
        self.covered_data_shards = 0;
        self.covered_data_bytes = 0;
        self.max_block_id = 0;
        self.blocks_in_order = true;
    }

    /// Resets per-frame state for a new [`Config`], reusing existing buffer
    /// capacity.
    pub fn reset_with(&mut self, config: Config) {
        self.config = config;
        self.reset();
    }

    /// Returns the completed frame slice after [`push_slice`](Self::push_slice)
    /// or [`push_ref`](Self::push_ref) delivered it, until [`reset`](Self::reset)
    /// is called.
    #[must_use]
    pub fn frame(&self) -> Option<&[u8]> {
        let length = self.frame_length?;
        match self.state {
            FrameState::DeliveredInDataSlab => Some(&self.data_slab[..length]),
            FrameState::DeliveredInAssembled => Some(&self.assembled[..length]),
            FrameState::Receiving | FrameState::DeliveredOwned => None,
        }
    }

    /// Adds a shard and returns the frame once it is complete.
    ///
    /// Shards may arrive in any order. Duplicates, and shards of blocks that
    /// are already recovered, are ignored. After the frame is returned, later
    /// shards are ignored and return `Ok(None)`.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] for a malformed shard, which is dropped without
    /// affecting the decoder. [`DecodeError::Inconsistent`] is final: every
    /// later call returns it too.
    #[allow(clippy::needless_pass_by_value)]
    pub fn push(&mut self, shard: Shard) -> Result<Option<Vec<u8>>, DecodeError> {
        let meta = shard.meta();
        let Some(length) = self.ingest_and_check(meta, &shard.payload)? else {
            return Ok(None);
        };
        let frame = if self.blocks_in_order {
            let mut frame = std::mem::take(&mut self.data_slab);
            frame.truncate(length);
            self.data_slab_used = 0;
            frame
        } else {
            let mut frame =
                Vec::with_capacity(self.covered_data_shards * self.config.shard_payload());
            copy_blocks_in_order(
                &self.block_slot,
                &self.blocks,
                &self.data_slab,
                self.config.shard_payload(),
                &mut frame,
            );
            frame.truncate(length);
            frame
        };
        self.clear_active_blocks();
        self.state = FrameState::DeliveredOwned;
        Ok(Some(frame))
    }

    /// Adds a borrowed shard and returns a borrowed slice of the completed
    /// frame once every block is recovered.
    ///
    /// Unlike [`push`](Self::push), this takes a payload slice directly and
    /// retains the internal slab for reuse across [`reset`](Self::reset).
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] under the same rules as [`push`](Self::push).
    pub fn push_slice(
        &mut self,
        meta: ShardMeta,
        payload: &[u8],
    ) -> Result<Option<&[u8]>, DecodeError> {
        let Some(length) = self.ingest_and_check(meta, payload)? else {
            return Ok(None);
        };
        self.state = if self.blocks_in_order {
            FrameState::DeliveredInDataSlab
        } else {
            self.assembled.clear();
            self.assembled
                .reserve(self.covered_data_shards * self.config.shard_payload());
            copy_blocks_in_order(
                &self.block_slot,
                &self.blocks,
                &self.data_slab,
                self.config.shard_payload(),
                &mut self.assembled,
            );
            self.assembled.truncate(length);
            FrameState::DeliveredInAssembled
        };
        self.clear_active_blocks();
        Ok(self.frame())
    }

    /// Adds a [`ShardRef`] via [`push_slice`](Self::push_slice).
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError`] under the same rules as [`push`](Self::push).
    pub fn push_ref(&mut self, shard: ShardRef<'_>) -> Result<Option<&[u8]>, DecodeError> {
        self.push_slice(shard.meta, shard.payload)
    }

    /// Whether a block was rebuilt from parity shards because some of its
    /// data shards had not arrived.
    #[must_use]
    pub fn used_parity(&self) -> bool {
        self.used_parity
    }

    /// Reports the shortfall if the frame has not been delivered.
    ///
    /// Call it when the frame's deadline passes. Returns `None` for a frame
    /// that was already returned by [`push`](Self::push) or
    /// [`push_slice`](Self::push_slice).
    #[must_use]
    pub fn unrecoverable(&self) -> Option<Unrecoverable> {
        if self.state != FrameState::Receiving {
            return None;
        }
        let seen: usize = self
            .blocks
            .iter()
            .filter(|block| !block.recovered)
            .map(|block| block.shape.data - block.received_count)
            .sum();
        let unseen = self
            .frame_data_shards()
            .map_or(0, |total| total.saturating_sub(self.covered_data_shards));
        Some(Unrecoverable {
            shards_short: seen + unseen,
        })
    }

    fn clear_active_blocks(&mut self) {
        for block in &self.blocks {
            self.block_slot[usize::from(block.id)] = ABSENT;
        }
        self.blocks.clear();
        self.parity_entries.clear();
        self.sparse_data_entries.clear();
        self.bitset_words.clear();
    }

    fn ingest_and_check(
        &mut self,
        meta: ShardMeta,
        payload: &[u8],
    ) -> Result<Option<usize>, DecodeError> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        let shape = self.validate(meta, payload)?;
        if self.state != FrameState::Receiving {
            return Ok(None);
        }
        self.insert(meta, shape, payload).inspect_err(|error| {
            if matches!(error, DecodeError::Inconsistent(_)) {
                self.failure = Some(*error);
            }
        })
    }

    fn validate(&self, meta: ShardMeta, payload: &[u8]) -> Result<BlockShape, DecodeError> {
        let expected = self.config.shard_payload();
        if payload.len() != expected {
            return Err(DecodeError::PayloadSize {
                expected,
                got: payload.len(),
            });
        }
        let shape = BlockShape {
            data: usize::from(meta.data_count),
            parity: usize::from(meta.parity_count),
        };
        let max = usize::from(self.config.max_data_shards());
        if shape.data == 0
            || shape.data > max
            || shape.parity > max
            || (shape.parity > 0 && !ReedSolomonDecoder::supports(shape.data, shape.parity))
        {
            return Err(DecodeError::BlockShape {
                data: meta.data_count,
                parity: meta.parity_count,
            });
        }
        if usize::from(meta.index) >= shape.total() {
            return Err(DecodeError::ShardIndex {
                index: meta.index,
                total: shape.total(),
            });
        }
        let slot = self.block_slot[usize::from(meta.block)];
        if slot != ABSENT && self.blocks[usize::from(slot)].shape != shape {
            return Err(DecodeError::BlockMismatch(meta.block));
        }
        Ok(shape)
    }

    fn insert(
        &mut self,
        meta: ShardMeta,
        shape: BlockShape,
        payload: &[u8],
    ) -> Result<Option<usize>, DecodeError> {
        let slot = self.get_or_insert_block(meta.block, shape)?;
        if self.blocks[slot].recovered {
            return Ok(None);
        }

        let shard_idx = usize::from(meta.index);
        let bitset_offset = self.blocks[slot].bitset_offset;
        let word_idx = bitset_offset + shard_idx / 64;
        let bit_mask = 1u64 << (shard_idx % 64);
        if self.bitset_words[word_idx] & bit_mask != 0 {
            return Ok(None);
        }
        self.bitset_words[word_idx] |= bit_mask;

        let shard_payload = self.config.shard_payload();
        if shard_idx < shape.data {
            if self.blocks[slot].sparse {
                let slab_offset = self.parity_slab_used;
                let needed = slab_offset + shard_payload;
                if self.parity_slab.len() < needed {
                    self.parity_slab.resize(needed, 0);
                }
                self.parity_slab[slab_offset..needed].copy_from_slice(payload);
                self.parity_slab_used = needed;
                self.sparse_data_entries.push(SparseDataEntry {
                    block_slot: u16::try_from(slot).expect("at most MAX_BLOCKS blocks"),
                    shard_index: meta.index,
                    slab_offset,
                });
            } else {
                let offset = self.blocks[slot].data_offset + shard_idx * shard_payload;
                self.data_slab[offset..offset + shard_payload].copy_from_slice(payload);
            }
            self.blocks[slot].data_received += 1;
        } else {
            let slab_offset = self.parity_slab_used;
            let needed = slab_offset + shard_payload;
            if self.parity_slab.len() < needed {
                self.parity_slab.resize(needed, 0);
            }
            self.parity_slab[slab_offset..needed].copy_from_slice(payload);
            self.parity_slab_used = needed;
            self.parity_entries.push(ParityEntry {
                block_slot: u16::try_from(slot).expect("at most MAX_BLOCKS blocks"),
                recovery_index: meta.index - meta.data_count,
                slab_offset,
            });
        }

        self.blocks[slot].received_count += 1;
        if self.blocks[slot].received_count < shape.data {
            return Ok(None);
        }

        self.recover_block(slot)?;
        self.recovered_blocks += 1;
        if meta.block == 0 && self.frame_length.is_none() {
            self.read_frame_length()?;
        }
        self.check_complete()
    }

    fn get_or_insert_block(
        &mut self,
        block_id: u8,
        shape: BlockShape,
    ) -> Result<usize, DecodeError> {
        let existing = self.block_slot[usize::from(block_id)];
        if existing != ABSENT {
            return Ok(usize::from(existing));
        }
        if let Some(total) = self.frame_data_shards()
            && self.covered_data_shards + shape.data > total
        {
            return Err(DecodeError::Inconsistent(
                "blocks hold more data than the frame",
            ));
        }

        let slot = self.blocks.len();
        if usize::from(block_id) != slot {
            self.blocks_in_order = false;
        }
        if slot == 0 || block_id > self.max_block_id {
            self.max_block_id = block_id;
        }

        let shard_payload = self.config.shard_payload();
        let block_bytes_u64 = (shape.data as u64)
            .checked_mul(shard_payload as u64)
            .ok_or(DecodeError::Inconsistent(
                "blocks hold more data than a frame can hold",
            ))?;
        let new_covered_bytes = self.covered_data_bytes.checked_add(block_bytes_u64).ok_or(
            DecodeError::Inconsistent("blocks hold more data than a frame can hold"),
        )?;
        // A valid frame carries a u32 byte length prefix, so padded block bytes
        // cannot exceed u32::MAX + shard_payload - 1.
        let max_frame_bytes = u64::from(u32::MAX) + (shard_payload as u64).saturating_sub(1);
        if new_covered_bytes > max_frame_bytes || usize::try_from(new_covered_bytes).is_err() {
            return Err(DecodeError::Inconsistent(
                "blocks hold more data than a frame can hold",
            ));
        }

        let block_bytes = usize::try_from(block_bytes_u64).expect("checked above");
        let (data_offset, sparse) = match self.data_slab_used.checked_add(block_bytes) {
            Some(needed) if needed <= MAX_EAGER_SLAB_BYTES => {
                let offset = self.data_slab_used;
                if self.data_slab.len() < needed {
                    self.data_slab.resize(needed, 0);
                }
                self.data_slab_used = needed;
                (offset, false)
            }
            _ => {
                self.blocks_in_order = false;
                (0, true)
            }
        };

        let bitset_offset = self.bitset_words.len();
        let bitset_words = shape.total().div_ceil(64);
        self.bitset_words.resize(bitset_offset + bitset_words, 0);

        self.blocks.push(Block {
            id: block_id,
            shape,
            data_offset,
            sparse,
            bitset_offset,
            bitset_words,
            received_count: 0,
            data_received: 0,
            recovered: false,
        });
        self.block_slot[usize::from(block_id)] =
            u16::try_from(slot).expect("at most MAX_BLOCKS blocks");
        self.covered_data_shards += shape.data;
        self.covered_data_bytes = new_covered_bytes;
        Ok(slot)
    }

    fn recover_block(&mut self, slot: usize) -> Result<(), DecodeError> {
        let shard_payload = self.config.shard_payload();
        if self.blocks[slot].sparse {
            let block_bytes = self.blocks[slot]
                .shape
                .data
                .checked_mul(shard_payload)
                .ok_or(DecodeError::Inconsistent(
                    "blocks hold more data than a frame can hold",
                ))?;
            let data_offset = self.data_slab_used;
            let needed = data_offset
                .checked_add(block_bytes)
                .ok_or(DecodeError::Inconsistent(
                    "blocks hold more data than a frame can hold",
                ))?;
            if self.data_slab.len() < needed {
                self.data_slab.resize(needed, 0);
            }
            self.data_slab_used = needed;
            let slot_u16 = u16::try_from(slot).expect("at most MAX_BLOCKS blocks");
            for entry in &self.sparse_data_entries {
                if entry.block_slot == slot_u16 {
                    let dst = data_offset + usize::from(entry.shard_index) * shard_payload;
                    let src = entry.slab_offset;
                    self.data_slab[dst..dst + shard_payload]
                        .copy_from_slice(&self.parity_slab[src..src + shard_payload]);
                }
            }
            self.blocks[slot].data_offset = data_offset;
            self.blocks[slot].sparse = false;
        }

        let block = &self.blocks[slot];
        let BlockShape { data: k, parity: m } = block.shape;
        if block.data_received == k {
            self.blocks[slot].recovered = true;
            return Ok(());
        }

        let data_offset = block.data_offset;
        let bitset_offset = block.bitset_offset;
        let bitset_words = block.bitset_words;
        let slot_u16 = u16::try_from(slot).expect("at most MAX_BLOCKS blocks");

        let codec = match &mut self.rs {
            Some(codec) => {
                codec
                    .reset(k, m, shard_payload)
                    .map_err(|_| DecodeError::Inconsistent("codec rejected the block"))?;
                codec
            }
            entry => entry.insert(
                ReedSolomonDecoder::new(k, m, shard_payload)
                    .map_err(|_| DecodeError::Inconsistent("codec rejected the block"))?,
            ),
        };

        let mut base = 0usize;
        for &word in &self.bitset_words[bitset_offset..bitset_offset + bitset_words] {
            if base >= k {
                break;
            }
            let mut bits = word;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                let idx = base + tz;
                if idx >= k {
                    break;
                }
                let off = data_offset + idx * shard_payload;
                codec
                    .add_original_shard(idx, &self.data_slab[off..off + shard_payload])
                    .map_err(|_| DecodeError::Inconsistent("codec rejected the block"))?;
                bits &= bits - 1;
            }
            base += 64;
        }

        for entry in &self.parity_entries {
            if entry.block_slot == slot_u16 {
                let off = entry.slab_offset;
                codec
                    .add_recovery_shard(
                        usize::from(entry.recovery_index),
                        &self.parity_slab[off..off + shard_payload],
                    )
                    .map_err(|_| DecodeError::Inconsistent("codec rejected the block"))?;
            }
        }

        let restored = codec
            .decode()
            .map_err(|_| DecodeError::Inconsistent("codec rejected the block"))?;
        for (idx, shard) in restored.restored_original_iter() {
            let off = data_offset + idx * shard_payload;
            self.data_slab[off..off + shard_payload].copy_from_slice(shard);
        }

        self.blocks[slot].recovered = true;
        self.used_parity = true;
        Ok(())
    }

    fn frame_data_shards(&self) -> Option<usize> {
        self.frame_length
            .map(|length| length.div_ceil(self.config.shard_payload()))
    }

    fn read_frame_length(&mut self) -> Result<(), DecodeError> {
        let slot = self.block_slot[0];
        if slot == ABSENT {
            return Err(DecodeError::Inconsistent("block 0 has no length prefix"));
        }
        let block_zero = &self.blocks[usize::from(slot)];
        if !block_zero.recovered {
            return Err(DecodeError::Inconsistent("block 0 has no length prefix"));
        }
        let prefix = self
            .data_slab
            .get(block_zero.data_offset..block_zero.data_offset + LENGTH_PREFIX)
            .and_then(|slice| slice.first_chunk::<LENGTH_PREFIX>())
            .ok_or(DecodeError::Inconsistent("block 0 has no length prefix"))?;
        let inconsistent = || DecodeError::Inconsistent("length prefix contradicts the blocks");
        let length = usize::try_from(u32::from_le_bytes(*prefix)).map_err(|_| inconsistent())?;
        let total = length.div_ceil(self.config.shard_payload());
        if length < LENGTH_PREFIX
            || total < block_zero.shape.data
            || total > MAX_BLOCKS * usize::from(self.config.max_data_shards())
            || self.covered_data_shards > total
        {
            return Err(inconsistent());
        }
        self.frame_length = Some(length);
        Ok(())
    }

    /// Returns the frame byte length if every block is recovered and covers the
    /// whole frame.
    fn check_complete(&self) -> Result<Option<usize>, DecodeError> {
        let (Some(total), Some(length)) = (self.frame_data_shards(), self.frame_length) else {
            return Ok(None);
        };
        if self.covered_data_shards < total || self.recovered_blocks < self.blocks.len() {
            return Ok(None);
        }
        if self.blocks.is_empty() || usize::from(self.max_block_id) + 1 != self.blocks.len() {
            return Err(DecodeError::Inconsistent(
                "block indexes are not contiguous",
            ));
        }
        Ok(Some(length))
    }
}

fn copy_blocks_in_order(
    block_slot: &[u16; MAX_BLOCKS],
    blocks: &[Block],
    data_slab: &[u8],
    shard_payload: usize,
    out: &mut Vec<u8>,
) {
    for &slot in &block_slot[..blocks.len()] {
        let block = &blocks[usize::from(slot)];
        let bytes = block.shape.data * shard_payload;
        out.extend_from_slice(&data_slab[block.data_offset..block.data_offset + bytes]);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameState {
    Receiving,
    DeliveredOwned,
    DeliveredInDataSlab,
    DeliveredInAssembled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BlockShape {
    data: usize,
    parity: usize,
}

impl BlockShape {
    fn total(self) -> usize {
        self.data + self.parity
    }
}

#[derive(Debug)]
struct Block {
    id: u8,
    shape: BlockShape,
    data_offset: usize,
    sparse: bool,
    bitset_offset: usize,
    bitset_words: usize,
    received_count: usize,
    data_received: usize,
    recovered: bool,
}

#[derive(Clone, Copy, Debug)]
struct SparseDataEntry {
    block_slot: u16,
    shard_index: u16,
    slab_offset: usize,
}

#[derive(Clone, Copy, Debug)]
struct ParityEntry {
    block_slot: u16,
    recovery_index: u16,
    slab_offset: usize,
}
