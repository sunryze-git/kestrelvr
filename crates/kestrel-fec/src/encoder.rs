use crate::{Config, EncodeError, LENGTH_PREFIX, MAX_BLOCKS, Shard};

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
        if !(0.0..=1.0).contains(&parity_ratio) {
            return Err(EncodeError::ParityRatio(parity_ratio));
        }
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
        let declared = frame
            .first_chunk::<LENGTH_PREFIX>()
            .map(|prefix| u32::from_le_bytes(*prefix));
        if declared.and_then(|len| usize::try_from(len).ok()) != Some(frame.len()) {
            return Err(EncodeError::LengthPrefix {
                declared,
                actual: frame.len(),
            });
        }
        let blocks = self.config.block_count(frame.len());
        if blocks > MAX_BLOCKS {
            return Err(EncodeError::FrameTooLarge(frame.len()));
        }

        let payload = self.config.shard_payload();
        let data_shards = frame.len().div_ceil(payload);
        let mut padded = vec![0; data_shards * payload];
        padded[..frame.len()].copy_from_slice(frame);

        let (base, longer) = (data_shards / blocks, data_shards % blocks);
        let mut remaining = padded.as_slice();
        let mut shards = Vec::new();
        for block in 0..blocks {
            let data_count = base + usize::from(block < longer);
            let (data, rest) = remaining.split_at(data_count * payload);
            remaining = rest;
            self.encode_block(&mut shards, block, data, &parity_count);
        }
        Ok(shards)
    }

    fn encode_block(
        &self,
        shards: &mut Vec<Shard>,
        block: usize,
        data: &[u8],
        parity_count: impl Fn(u16) -> u16,
    ) {
        let payload = self.config.shard_payload();
        let data_count = u16::try_from(data.len() / payload).expect("block fits max_data_shards");
        let parity_count = parity_count(data_count).min(data_count);
        // `Config::new` checked that the codec supports the largest block
        // with as many parity shards as data shards.
        let parity = match parity_count {
            0 => Vec::new(),
            _ => reed_solomon_simd::encode(
                usize::from(data_count),
                usize::from(parity_count),
                data.chunks_exact(payload),
            )
            .expect("block shape is supported by the codec"),
        };
        let block = u8::try_from(block).expect("block index is below MAX_BLOCKS");
        let all = data.chunks_exact(payload).map(<[u8]>::to_vec).chain(parity);
        shards.extend(all.zip(0..).map(|(payload, index)| Shard {
            block,
            index,
            data_count,
            parity_count,
            payload,
        }));
    }
}

fn parity_count(data_count: u16, ratio: f32) -> u16 {
    let wanted = (ratio * f32::from(data_count)).ceil();
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let wanted = wanted as u16;
    wanted
}
