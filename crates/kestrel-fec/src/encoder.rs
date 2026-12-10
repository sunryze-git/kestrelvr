use std::fmt;
use std::iter::FusedIterator;

use reed_solomon_simd::ReedSolomonEncoder;

use crate::{Config, EncodeError, LENGTH_PREFIX, MAX_BLOCKS, Shard, ShardMeta, ShardRef};

/// Splits frames into FEC-protected shards.
#[derive(Clone, Copy, Debug)]
pub struct Encoder {
    config: Config,
}

impl Encoder {
    /// Creates an encoder for `config`.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self { config }
    }

    /// Encodes one frame, which starts with its length as a little-endian
    /// `u32`.
    ///
    /// Each block gets `ceil(k * parity_ratio)` parity shards, so a ratio of
    /// 0 sends data shards only. Data shards are spread evenly over the
    /// fewest blocks that respect [`Config::max_data_shards`]. Shards come out
    /// block by block, data before parity.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] if `parity_ratio` is outside `0.0..=1.0`, the
    /// length prefix does not match the frame, or the frame needs more than
    /// [`MAX_BLOCKS`] blocks.
    pub fn encode(&self, frame: &[u8], parity_ratio: f32) -> Result<Vec<Shard>, EncodeError> {
        validate_ratio(parity_ratio)?;
        self.encode_with(frame, |data_count| parity_count(data_count, parity_ratio))
    }

    /// Encodes one frame as [`encode`](Self::encode) does, with
    /// `parity_count(k)` parity shards for a block of `k` data shards, at most
    /// `k`.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] if the length prefix does not match the frame or
    /// the frame needs more than [`MAX_BLOCKS`] blocks.
    pub fn encode_with(
        &self,
        frame: &[u8],
        parity_count: impl Fn(u16) -> u16,
    ) -> Result<Vec<Shard>, EncodeError> {
        let blocks = validate_frame(self.config, frame)?;
        let payload = self.config.shard_payload();
        let data_shards = frame.len().div_ceil(payload);
        let full_data_shards = frame.len() / payload;
        let tail_len = frame.len() % payload;

        let mut tail_buf = if tail_len > 0 {
            let mut buf = vec![0; payload];
            buf[..tail_len].copy_from_slice(&frame[full_data_shards * payload..]);
            Some(buf)
        } else {
            None
        };

        let (base, longer) = (data_shards / blocks, data_shards % blocks);
        let (block_shapes, total_shards) =
            compute_block_shapes(blocks, base, longer, &parity_count);

        let mut shards = Vec::with_capacity(total_shards);
        let mut rs: Option<ReedSolomonEncoder> = None;
        let mut data_cursor = 0usize;

        for (block, &(k16, m16)) in block_shapes[..blocks].iter().enumerate() {
            encode_block_owned(
                &mut shards,
                &mut rs,
                &mut tail_buf,
                frame,
                payload,
                block,
                block + 1 == blocks,
                data_cursor,
                k16,
                m16,
            );
            data_cursor += usize::from(k16);
        }
        Ok(shards)
    }
}

/// Reusable FEC encoder that keeps its Reed-Solomon workspace, padded tail
/// buffer and parity slab across frames for zero-allocation steady-state
/// encoding.
pub struct ReusableEncoder {
    config: Config,
    rs: Option<ReedSolomonEncoder>,
    tail: Vec<u8>,
    parity: Vec<u8>,
    blocks: Vec<BlockLayout>,
}

impl fmt::Debug for ReusableEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReusableEncoder")
            .field("config", &self.config)
            .field("has_codec", &self.rs.is_some())
            .field("parity_capacity", &self.parity.capacity())
            .finish_non_exhaustive()
    }
}

impl ReusableEncoder {
    /// Creates a reusable encoder for `config`.
    #[must_use]
    pub fn new(config: Config) -> Self {
        Self {
            config,
            rs: None,
            tail: vec![0; config.shard_payload()],
            parity: Vec::new(),
            blocks: Vec::new(),
        }
    }

    /// Configuration this encoder uses.
    #[must_use]
    pub fn config(&self) -> Config {
        self.config
    }

    /// Encodes one frame into borrowed data shards and reusable parity storage.
    ///
    /// Data shards (other than a partial final shard) borrow directly from
    /// `frame` without copying. Parity shards borrow from internal reusable
    /// storage. After warmup, encoding allocates nothing on the heap.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] if `parity_ratio` is outside `0.0..=1.0`, the
    /// length prefix does not match the frame, or the frame needs more than
    /// [`MAX_BLOCKS`] blocks.
    pub fn encode<'a>(
        &'a mut self,
        frame: &'a [u8],
        parity_ratio: f32,
    ) -> Result<EncodedFrame<'a>, EncodeError> {
        validate_ratio(parity_ratio)?;
        self.encode_with(frame, |data_count| parity_count(data_count, parity_ratio))
    }

    /// Encodes one frame as [`encode`](Self::encode) does, with
    /// `parity_count(k)` parity shards for a block of `k` data shards, at most
    /// `k`.
    ///
    /// # Errors
    ///
    /// Returns [`EncodeError`] if the length prefix does not match the frame or
    /// the frame needs more than [`MAX_BLOCKS`] blocks.
    pub fn encode_with<'a>(
        &'a mut self,
        frame: &'a [u8],
        parity_count: impl Fn(u16) -> u16,
    ) -> Result<EncodedFrame<'a>, EncodeError> {
        let block_count = validate_frame(self.config, frame)?;
        let payload = self.config.shard_payload();
        let data_shards = frame.len().div_ceil(payload);
        let full_data_shards = frame.len() / payload;
        let tail_len = frame.len() % payload;

        if tail_len > 0 {
            self.tail[..tail_len].copy_from_slice(&frame[full_data_shards * payload..]);
            self.tail[tail_len..].fill(0);
        }

        let (total_shards, parity_cursor) =
            self.fill_block_layouts(block_count, data_shards, parity_count);
        self.encode_parity_blocks(frame, payload, full_data_shards, parity_cursor);

        Ok(EncodedFrame {
            frame,
            tail: &self.tail,
            parity: &self.parity,
            blocks: &self.blocks,
            shard_payload: payload,
            full_data_shards,
            total_shards,
        })
    }

    fn fill_block_layouts(
        &mut self,
        block_count: usize,
        data_shards: usize,
        parity_count: impl Fn(u16) -> u16,
    ) -> (usize, usize) {
        let (base, longer) = (data_shards / block_count, data_shards % block_count);
        self.blocks.clear();
        let mut data_cursor = 0usize;
        let mut parity_cursor = 0usize;
        let mut total_shards = 0usize;
        for block in 0..block_count {
            let k = base + usize::from(block < longer);
            let k16 = u16::try_from(k).expect("block fits max_data_shards");
            let m16 = parity_count(k16).min(k16);
            let m = usize::from(m16);
            self.blocks.push(BlockLayout {
                block: u8::try_from(block).expect("block index is below MAX_BLOCKS"),
                data_count: k16,
                parity_count: m16,
                data_shard_start: data_cursor,
                parity_shard_start: parity_cursor,
            });
            data_cursor += k;
            parity_cursor += m;
            total_shards += k + m;
        }
        (total_shards, parity_cursor)
    }

    fn encode_parity_blocks(
        &mut self,
        frame: &[u8],
        payload: usize,
        full_data_shards: usize,
        parity_shards: usize,
    ) {
        self.parity.clear();
        self.parity.reserve(parity_shards * payload);

        for layout in &self.blocks {
            let k = usize::from(layout.data_count);
            let m = usize::from(layout.parity_count);
            if m == 0 {
                continue;
            }
            let codec = reset_or_create_rs(&mut self.rs, k, m, payload);
            for global_idx in layout.data_shard_start..layout.data_shard_start + k {
                let slice =
                    data_shard_slice(frame, &self.tail, payload, full_data_shards, global_idx);
                codec
                    .add_original_shard(slice)
                    .expect("shard size matches config");
            }
            let result = codec.encode().expect("all original shards added");
            for recovery in result.recovery_iter() {
                self.parity.extend_from_slice(recovery);
            }
        }
    }
}

/// Zero-copy view of the shards produced by [`ReusableEncoder`].
///
/// Data shards borrow directly from the input frame (except a partial final
/// shard, which borrows the encoder's padded tail buffer) and parity shards
/// borrow the encoder's parity slab.
#[derive(Clone, Copy, Debug)]
pub struct EncodedFrame<'a> {
    frame: &'a [u8],
    tail: &'a [u8],
    parity: &'a [u8],
    blocks: &'a [BlockLayout],
    shard_payload: usize,
    full_data_shards: usize,
    total_shards: usize,
}

impl<'a> EncodedFrame<'a> {
    /// Total number of shards (data plus parity) across every block.
    #[must_use]
    pub fn len(&self) -> usize {
        self.total_shards
    }

    /// Whether the encoded frame contains no shards.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.total_shards == 0
    }

    /// Iterates over every shard block by block, data before parity.
    #[must_use]
    pub fn iter(&self) -> EncodedShards<'a> {
        EncodedShards {
            encoded: *self,
            block_idx: 0,
            shard_in_block: 0,
            remaining: self.total_shards,
        }
    }
}

impl<'a> IntoIterator for EncodedFrame<'a> {
    type Item = ShardRef<'a>;
    type IntoIter = EncodedShards<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &EncodedFrame<'a> {
    type Item = ShardRef<'a>;
    type IntoIter = EncodedShards<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Iterator over [`ShardRef`]s yielded by [`EncodedFrame`].
#[derive(Clone, Debug)]
pub struct EncodedShards<'a> {
    encoded: EncodedFrame<'a>,
    block_idx: usize,
    shard_in_block: usize,
    remaining: usize,
}

impl<'a> Iterator for EncodedShards<'a> {
    type Item = ShardRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        let layout = self.encoded.blocks[self.block_idx];
        let k = usize::from(layout.data_count);
        let total = k + usize::from(layout.parity_count);
        let idx = self.shard_in_block;

        self.shard_in_block += 1;
        if self.shard_in_block == total {
            self.block_idx += 1;
            self.shard_in_block = 0;
        }
        self.remaining -= 1;

        let payload = if idx < k {
            data_shard_slice(
                self.encoded.frame,
                self.encoded.tail,
                self.encoded.shard_payload,
                self.encoded.full_data_shards,
                layout.data_shard_start + idx,
            )
        } else {
            let parity_idx = layout.parity_shard_start + (idx - k);
            let offset = parity_idx * self.encoded.shard_payload;
            &self.encoded.parity[offset..offset + self.encoded.shard_payload]
        };

        Some(ShardRef {
            meta: ShardMeta {
                block: layout.block,
                index: u16::try_from(idx).expect("shard index fits u16"),
                data_count: layout.data_count,
                parity_count: layout.parity_count,
            },
            payload,
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for EncodedShards<'_> {}
impl FusedIterator for EncodedShards<'_> {}

#[derive(Clone, Copy, Debug)]
struct BlockLayout {
    block: u8,
    data_count: u16,
    parity_count: u16,
    data_shard_start: usize,
    parity_shard_start: usize,
}

fn compute_block_shapes(
    blocks: usize,
    base: usize,
    longer: usize,
    parity_count: impl Fn(u16) -> u16,
) -> ([(u16, u16); MAX_BLOCKS], usize) {
    let mut block_shapes = [(0u16, 0u16); MAX_BLOCKS];
    let mut total_shards = 0usize;
    for (block, slot) in block_shapes[..blocks].iter_mut().enumerate() {
        let k = base + usize::from(block < longer);
        let k16 = u16::try_from(k).expect("block fits max_data_shards");
        let m16 = parity_count(k16).min(k16);
        *slot = (k16, m16);
        total_shards += k + usize::from(m16);
    }
    (block_shapes, total_shards)
}

#[allow(clippy::too_many_arguments)]
fn encode_block_owned(
    shards: &mut Vec<Shard>,
    rs: &mut Option<ReedSolomonEncoder>,
    tail_buf: &mut Option<Vec<u8>>,
    frame: &[u8],
    payload: usize,
    block: usize,
    is_last_block: bool,
    data_cursor: usize,
    k16: u16,
    m16: u16,
) {
    let block_u8 = u8::try_from(block).expect("block index is below MAX_BLOCKS");
    let k = usize::from(k16);
    let m = usize::from(m16);

    let regular_in_block = if is_last_block && tail_buf.is_some() {
        k - 1
    } else {
        k
    };
    for idx in 0..regular_in_block {
        let offset = (data_cursor + idx) * payload;
        shards.push(Shard {
            block: block_u8,
            index: u16::try_from(idx).expect("shard index fits u16"),
            data_count: k16,
            parity_count: m16,
            payload: frame[offset..offset + payload].to_vec(),
        });
    }
    if is_last_block && let Some(tail) = tail_buf.take() {
        shards.push(Shard {
            block: block_u8,
            index: k16 - 1,
            data_count: k16,
            parity_count: m16,
            payload: tail,
        });
    }

    if m > 0 {
        // `Config::new` checked that the codec supports the largest block
        // with as many parity shards as data shards.
        let codec = reset_or_create_rs(rs, k, m, payload);
        for idx in 0..regular_in_block {
            let offset = (data_cursor + idx) * payload;
            codec
                .add_original_shard(&frame[offset..offset + payload])
                .expect("shard size matches config");
        }
        if regular_in_block < k {
            let last = shards.last().expect("last data shard was pushed");
            codec
                .add_original_shard(&last.payload)
                .expect("shard size matches config");
        }
        let result = codec.encode().expect("all original shards added");
        for (offset, parity) in result.recovery_iter().enumerate() {
            shards.push(Shard {
                block: block_u8,
                index: k16 + u16::try_from(offset).expect("parity index fits u16"),
                data_count: k16,
                parity_count: m16,
                payload: parity.to_vec(),
            });
        }
    }
}

fn validate_ratio(parity_ratio: f32) -> Result<(), EncodeError> {
    if !(0.0..=1.0).contains(&parity_ratio) {
        return Err(EncodeError::ParityRatio(parity_ratio));
    }
    Ok(())
}

fn validate_frame(config: Config, frame: &[u8]) -> Result<usize, EncodeError> {
    let declared = frame
        .first_chunk::<LENGTH_PREFIX>()
        .map(|prefix| u32::from_le_bytes(*prefix));
    if declared.and_then(|len| usize::try_from(len).ok()) != Some(frame.len()) {
        return Err(EncodeError::LengthPrefix {
            declared,
            actual: frame.len(),
        });
    }
    let blocks = config.block_count(frame.len());
    if blocks > MAX_BLOCKS {
        return Err(EncodeError::FrameTooLarge(frame.len()));
    }
    Ok(blocks)
}

fn data_shard_slice<'a>(
    frame: &'a [u8],
    tail: &'a [u8],
    payload: usize,
    full_data_shards: usize,
    global_shard_idx: usize,
) -> &'a [u8] {
    if global_shard_idx < full_data_shards {
        let offset = global_shard_idx * payload;
        &frame[offset..offset + payload]
    } else {
        tail
    }
}

fn reset_or_create_rs(
    slot: &mut Option<ReedSolomonEncoder>,
    k: usize,
    m: usize,
    payload: usize,
) -> &mut ReedSolomonEncoder {
    match slot {
        Some(encoder) => {
            encoder
                .reset(k, m, payload)
                .expect("block shape is supported by the codec");
            encoder
        }
        slot => slot.insert(
            ReedSolomonEncoder::new(k, m, payload).expect("block shape is supported by the codec"),
        ),
    }
}

fn parity_count(data_count: u16, ratio: f32) -> u16 {
    let wanted = (ratio * f32::from(data_count)).ceil();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let wanted = wanted as u16;
    wanted
}
