//! Systematic Reed-Solomon FEC over encoded video frames.
//!
//! An [`Encoder`] turns one frame into [`Shard`]s grouped in FEC blocks. A
//! [`Decoder`] collects the shards of one frame, in any order, and returns the
//! original bytes once every block holds at least `k` of its `k + m` shards.
//!
//! A frame starts with its own length in bytes, prefix included, as a
//! little-endian `u32`: the frame payload of `docs/protocol.md` section 5.3.
//! The decoder reads that length from the first data shard, which FEC protects
//! like any other data, and truncates the zero padding of the last shard.
//!
//! Parity comes from `reed-solomon-simd` (GF(2^16), Leopard-RS), so a block can
//! hold far more than 255 shards and most frames fit in one block.

mod decoder;
mod encoder;

pub use decoder::{Decoder, Unrecoverable};
pub use encoder::{EncodedFrame, EncodedShards, Encoder, ReusableEncoder};

use reed_solomon_simd::ReedSolomonEncoder;

/// Bytes of the length prefix every frame starts with.
pub const LENGTH_PREFIX: usize = size_of::<u32>();

/// Most FEC blocks in one frame: block indexes are a `u8`.
pub const MAX_BLOCKS: usize = 256;

/// Metadata placing one shard in its FEC block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShardMeta {
    /// FEC block this shard belongs to.
    pub block: u8,
    /// Position in the block: `0..data_count` are data shards,
    /// `data_count..data_count + parity_count` are parity.
    pub index: u16,
    /// Data shards in the block.
    pub data_count: u16,
    /// Parity shards in the block.
    pub parity_count: u16,
}

/// Borrowed view of one shard: metadata plus its payload bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShardRef<'a> {
    /// Block and index metadata.
    pub meta: ShardMeta,
    /// Shard bytes, always [`Config::shard_payload`] long.
    pub payload: &'a [u8],
}

impl ShardRef<'_> {
    /// Copies this borrowed shard into an owned [`Shard`].
    #[must_use]
    pub fn to_shard(&self) -> Shard {
        Shard {
            block: self.meta.block,
            index: self.meta.index,
            data_count: self.meta.data_count,
            parity_count: self.meta.parity_count,
            payload: self.payload.to_vec(),
        }
    }
}

/// One packet-sized piece of a frame, with the metadata the receiver needs to
/// place it in its FEC block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shard {
    /// FEC block this shard belongs to.
    pub block: u8,
    /// Position in the block: `0..k` are data shards, `k..k + m` are parity.
    pub index: u16,
    /// Data shards in the block.
    pub data_count: u16,
    /// Parity shards in the block.
    pub parity_count: u16,
    /// Shard bytes, always [`Config::shard_payload`] long.
    pub payload: Vec<u8>,
}

impl Shard {
    /// Metadata of this shard without its payload bytes.
    #[must_use]
    pub fn meta(&self) -> ShardMeta {
        ShardMeta {
            block: self.block,
            index: self.index,
            data_count: self.data_count,
            parity_count: self.parity_count,
        }
    }

    /// Borrows this shard as a [`ShardRef`].
    #[must_use]
    pub fn as_shard_ref(&self) -> ShardRef<'_> {
        ShardRef {
            meta: self.meta(),
            payload: &self.payload,
        }
    }
}

/// Parameters both sides must agree on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    shard_payload: usize,
    max_data_shards: u16,
}

impl Config {
    /// Creates a configuration.
    ///
    /// `shard_payload` is the size of every shard. It must be even and hold
    /// the length prefix. `max_data_shards` is the most data shards in one block; a
    /// frame needing more is split across blocks.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if either value is out of range.
    pub fn new(shard_payload: usize, max_data_shards: u16) -> Result<Self, ConfigError> {
        if shard_payload < LENGTH_PREFIX || !shard_payload.is_multiple_of(2) {
            return Err(ConfigError::ShardPayload(shard_payload));
        }
        let max = usize::from(max_data_shards);
        if max == 0 || !ReedSolomonEncoder::supports(max, max) {
            return Err(ConfigError::MaxDataShards(max_data_shards));
        }
        Ok(Self {
            shard_payload,
            max_data_shards,
        })
    }

    /// Size in bytes of every shard payload.
    #[must_use]
    pub fn shard_payload(&self) -> usize {
        self.shard_payload
    }

    /// Most data shards in one block.
    #[must_use]
    pub fn max_data_shards(&self) -> u16 {
        self.max_data_shards
    }

    /// Number of FEC blocks [`Encoder::encode`] splits a frame of
    /// `frame_len` bytes into.
    #[must_use]
    pub fn block_count(&self, frame_len: usize) -> usize {
        frame_len
            .div_ceil(self.shard_payload)
            .div_ceil(usize::from(self.max_data_shards))
    }
}

/// An invalid [`Config`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The payload size is odd or too small for the length prefix.
    #[error("shard payload must be even and at least {LENGTH_PREFIX} bytes, got {0}")]
    ShardPayload(usize),
    /// The block size is zero or too large for the codec.
    #[error("max data shards {0} is zero or unsupported by the codec")]
    MaxDataShards(u16),
}

/// Why [`Encoder::encode`] failed.
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
pub enum EncodeError {
    /// The parity ratio is not a number in `0.0..=1.0`.
    #[error("parity ratio must be within 0.0 and 1.0, got {0}")]
    ParityRatio(f32),
    /// The frame does not start with its own length.
    #[error("frame of {actual} bytes does not start with its length as a little-endian u32")]
    LengthPrefix {
        /// Value of the prefix, or `None` if the frame is shorter than it.
        declared: Option<u32>,
        /// Length of the frame.
        actual: usize,
    },
    /// The frame needs more than [`MAX_BLOCKS`] blocks.
    #[error("frame of {0} bytes does not fit in {MAX_BLOCKS} blocks with this configuration")]
    FrameTooLarge(usize),
}

/// Why [`Decoder::push`] rejected a shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    /// The payload length differs from [`Config::shard_payload`].
    #[error("shard payload is {got} bytes, expected {expected}")]
    PayloadSize {
        /// Length in the configuration.
        expected: usize,
        /// Length of the rejected shard.
        got: usize,
    },
    /// `data_count` is zero, `data_count` or `parity_count` is above the
    /// configured block size, or the combination is one the codec does not
    /// support.
    #[error("block of {data} data and {parity} parity shards is not valid")]
    BlockShape {
        /// Data shards claimed by the shard.
        data: u16,
        /// Parity shards claimed by the shard.
        parity: u16,
    },
    /// The shard index is outside `0..data_count + parity_count`.
    #[error("shard index {index} is outside a block of {total} shards")]
    ShardIndex {
        /// Index of the rejected shard.
        index: u16,
        /// Shards in the block.
        total: usize,
    },
    /// The shard disagrees with earlier shards of its block on `k` or `m`.
    #[error("block {0} was announced with a different shape")]
    BlockMismatch(u8),
    /// The shards of this frame contradict each other, so the frame cannot be
    /// decoded. Drop the decoder.
    #[error("frame is inconsistent: {0}")]
    Inconsistent(&'static str),
}
