use std::collections::{BTreeMap, btree_map::Entry};

use reed_solomon_simd::ReedSolomonDecoder;

use crate::{Config, DecodeError, LENGTH_PREFIX, MAX_BLOCKS, Shard};

/// Collects the shards of one frame and rebuilds it.
///
/// Create one decoder per frame and drop it once the frame is delivered or
/// abandoned.
#[derive(Debug)]
pub struct Decoder {
    config: Config,
    blocks: BTreeMap<u8, Block>,
    /// Frame length in bytes, prefix included, known once block 0 is
    /// recovered.
    frame_length: Option<usize>,
    delivered: bool,
    used_parity: bool,
    failure: Option<DecodeError>,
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
            blocks: BTreeMap::new(),
            frame_length: None,
            delivered: false,
            used_parity: false,
            failure: None,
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
    pub fn push(&mut self, shard: Shard) -> Result<Option<Vec<u8>>, DecodeError> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        let shape = self.validate(&shard)?;
        if self.delivered {
            return Ok(None);
        }
        self.insert(shape, shard).inspect_err(|error| {
            if matches!(error, DecodeError::Inconsistent(_)) {
                self.failure = Some(*error);
            }
        })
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
    /// that was already returned by [`push`](Self::push).
    #[must_use]
    pub fn unrecoverable(&self) -> Option<Unrecoverable> {
        if self.delivered {
            return None;
        }
        let seen: usize = self
            .blocks
            .values()
            .filter(|block| block.data.is_none())
            .map(|block| block.shape.data - block.received.len())
            .sum();
        let unseen = self
            .frame_data_shards()
            .map_or(0, |total| total.saturating_sub(self.covered_data_shards()));
        Some(Unrecoverable {
            shards_short: seen + unseen,
        })
    }

    fn validate(&self, shard: &Shard) -> Result<BlockShape, DecodeError> {
        let expected = self.config.shard_payload();
        if shard.payload.len() != expected {
            return Err(DecodeError::PayloadSize {
                expected,
                got: shard.payload.len(),
            });
        }
        let shape = BlockShape {
            data: usize::from(shard.data_count),
            parity: usize::from(shard.parity_count),
        };
        let max = usize::from(self.config.max_data_shards());
        if shape.data == 0
            || shape.data > max
            || shape.parity > max
            || (shape.parity > 0 && !ReedSolomonDecoder::supports(shape.data, shape.parity))
        {
            return Err(DecodeError::BlockShape {
                data: shard.data_count,
                parity: shard.parity_count,
            });
        }
        if usize::from(shard.index) >= shape.total() {
            return Err(DecodeError::ShardIndex {
                index: shard.index,
                total: shape.total(),
            });
        }
        if let Some(block) = self.blocks.get(&shard.block)
            && block.shape != shape
        {
            return Err(DecodeError::BlockMismatch(shard.block));
        }
        Ok(shape)
    }

    fn insert(&mut self, shape: BlockShape, shard: Shard) -> Result<Option<Vec<u8>>, DecodeError> {
        if !self.blocks.contains_key(&shard.block)
            && let Some(total) = self.frame_data_shards()
            && self.covered_data_shards() + shape.data > total
        {
            return Err(DecodeError::Inconsistent(
                "blocks hold more data than the frame",
            ));
        }
        let block = match self.blocks.entry(shard.block) {
            Entry::Vacant(slot) => slot.insert(Block::new(shape)),
            Entry::Occupied(slot) => slot.into_mut(),
        };
        if block.data.is_some() {
            return Ok(None);
        }
        block
            .received
            .entry(usize::from(shard.index))
            .or_insert(shard.payload);
        if block.received.len() < shape.data {
            return Ok(None);
        }
        self.used_parity |= block.recover(self.config.shard_payload())?;
        if shard.block == 0 && self.frame_length.is_none() {
            self.read_frame_length()?;
        }
        self.assemble()
    }

    fn frame_data_shards(&self) -> Option<usize> {
        self.frame_length
            .map(|length| length.div_ceil(self.config.shard_payload()))
    }

    fn covered_data_shards(&self) -> usize {
        self.blocks.values().map(|block| block.shape.data).sum()
    }

    fn read_frame_length(&mut self) -> Result<(), DecodeError> {
        let data = self.blocks.get(&0).and_then(|block| block.data.as_deref());
        let prefix = data
            .and_then(|data| data.first_chunk::<LENGTH_PREFIX>())
            .ok_or(DecodeError::Inconsistent("block 0 has no length prefix"))?;
        let inconsistent = || DecodeError::Inconsistent("length prefix contradicts the blocks");
        let length = usize::try_from(u32::from_le_bytes(*prefix)).map_err(|_| inconsistent())?;
        let total = length.div_ceil(self.config.shard_payload());
        let block_zero = self.blocks[&0].shape.data;
        if length < LENGTH_PREFIX
            || total < block_zero
            || total > MAX_BLOCKS * usize::from(self.config.max_data_shards())
            || self.covered_data_shards() > total
        {
            return Err(inconsistent());
        }
        self.frame_length = Some(length);
        Ok(())
    }

    /// Returns the frame if every block is recovered and covers the whole frame.
    fn assemble(&mut self) -> Result<Option<Vec<u8>>, DecodeError> {
        let (Some(total), Some(length)) = (self.frame_data_shards(), self.frame_length) else {
            return Ok(None);
        };
        if self.covered_data_shards() < total || self.blocks.values().any(|b| b.data.is_none()) {
            return Ok(None);
        }
        if self
            .blocks
            .keys()
            .enumerate()
            .any(|(i, &key)| usize::from(key) != i)
        {
            return Err(DecodeError::Inconsistent(
                "block indexes are not contiguous",
            ));
        }
        let mut frame = Vec::with_capacity(total * self.config.shard_payload());
        for data in self
            .blocks
            .values()
            .filter_map(|block| block.data.as_deref())
        {
            frame.extend_from_slice(data);
        }
        frame.truncate(length);
        self.delivered = true;
        self.blocks.clear();
        Ok(Some(frame))
    }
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
    shape: BlockShape,
    received: BTreeMap<usize, Vec<u8>>,
    /// Concatenated data shards, set once `k` shards have arrived.
    data: Option<Vec<u8>>,
}

impl Block {
    fn new(shape: BlockShape) -> Self {
        Self {
            shape,
            received: BTreeMap::new(),
            data: None,
        }
    }

    /// Rebuilds the data shards from the `k` shards held and frees the rest.
    /// Returns whether that needed parity.
    fn recover(&mut self, shard_payload: usize) -> Result<bool, DecodeError> {
        let BlockShape { data: k, parity: m } = self.shape;
        let mut shards = std::mem::take(&mut self.received);
        let all_data = shards.range(..k).count() == k;
        if !all_data {
            let originals = shards.range(..k).map(|(&index, shard)| (index, shard));
            let recovery = shards.range(k..).map(|(&index, shard)| (index - k, shard));
            let restored = reed_solomon_simd::decode(k, m, originals, recovery)
                .map_err(|_| DecodeError::Inconsistent("codec rejected the block"))?;
            shards.extend(restored);
        }
        let mut data = Vec::with_capacity(k * shard_payload);
        for shard in shards.range(..k).map(|(_, shard)| shard) {
            data.extend_from_slice(shard);
        }
        self.data = Some(data);
        Ok(!all_data)
    }
}
