use std::collections::BTreeMap;

use kestrel_fec::{
    Config, ConfigError, DecodeError, Decoder, EncodeError, Encoder, LENGTH_PREFIX, MAX_BLOCKS,
    ReusableEncoder, Shard, Unrecoverable,
};
use proptest::prelude::*;

fn config(payload: usize, max_data: u16) -> Config {
    Config::new(payload, max_data).expect("valid config")
}

/// A frame of `len` bytes, at least [`LENGTH_PREFIX`], that starts with its
/// length.
fn frame(len: usize) -> Vec<u8> {
    let mut frame: Vec<u8> = (0..len)
        .map(|i| u8::try_from((i * 7 + i / 251) % 256).expect("below 256"))
        .collect();
    let prefix = u32::try_from(len).expect("test frames fit a u32");
    frame[..LENGTH_PREFIX].copy_from_slice(&prefix.to_le_bytes());
    frame
}

fn decode_all(config: Config, shards: impl IntoIterator<Item = Shard>) -> Option<Vec<u8>> {
    let mut decoder = Decoder::new(config);
    shards
        .into_iter()
        .find_map(|shard| decoder.push(shard).expect("valid shard"))
}

fn blocks_of(shards: &[Shard]) -> BTreeMap<u8, Vec<&Shard>> {
    let mut blocks: BTreeMap<u8, Vec<&Shard>> = BTreeMap::new();
    for shard in shards {
        blocks.entry(shard.block).or_default().push(shard);
    }
    blocks
}

/// Per-shard dice for loss rank, arrival order and duplication.
type Dice = Vec<(u32, u32, bool)>;

/// Random frame, configuration and parity ratio, with dice for every shard.
fn scenario() -> impl Strategy<Value = (Config, f32, Vec<u8>, Dice)> {
    (
        (2usize..=64).prop_map(|half| half * 2),
        1u16..=12,
        0.0f32..=1.0,
        LENGTH_PREFIX..=2500,
    )
        .prop_flat_map(|(payload, max_data, ratio, len)| {
            let config = config(payload, max_data);
            let capacity = MAX_BLOCKS * usize::from(max_data) * payload;
            let frame = frame(len.min(capacity));
            let shards = Encoder::new(config)
                .encode(&frame, ratio)
                .expect("frame fits")
                .len();
            let dice = prop::collection::vec(any::<(u32, u32, bool)>(), shards);
            (Just((config, ratio, frame)), dice)
        })
        .prop_map(|((config, ratio, frame), dice)| (config, ratio, frame, dice))
}

proptest! {
    #[test]
    fn any_k_shards_per_block_recover_the_frame(
        (config, ratio, frame, dice) in scenario(),
    ) {
        let shards = Encoder::new(config).encode(&frame, ratio).expect("encodes");
        let mut reusable = ReusableEncoder::new(config);
        let reusable_shards: Vec<_> = reusable
            .encode(&frame, ratio)
            .expect("encodes")
            .iter()
            .map(|s| s.to_shard())
            .collect();
        prop_assert_eq!(&reusable_shards, &shards);
        let tagged: Vec<_> = shards.iter().zip(&dice).collect();

        // Keep k random shards of each block.
        let mut kept = Vec::new();
        for block in blocks_of(&shards).keys() {
            let mut members: Vec<_> = tagged
                .iter()
                .filter(|(shard, _)| shard.block == *block)
                .collect();
            members.sort_by_key(|(_, (rank, _, _))| *rank);
            let k = usize::from(members[0].0.data_count);
            kept.extend(members.into_iter().take(k).copied());
        }
        kept.sort_by_key(|(_, (_, order, _))| *order);

        let arrivals: Vec<_> = kept
            .into_iter()
            .flat_map(|(shard, (_, _, twice))| {
                std::iter::repeat_n(shard.clone(), 1 + usize::from(*twice))
            })
            .collect();
        prop_assert_eq!(decode_all(config, arrivals.iter().cloned()), Some(frame.clone()));

        let mut reusable_decoder = Decoder::new(config);
        let mut recovered = None;
        for shard in &arrivals {
            if let Some(bytes) = reusable_decoder.push_ref(shard.as_shard_ref()).expect("valid") {
                recovered = Some(bytes.to_vec());
                break;
            }
        }
        prop_assert_eq!(recovered, Some(frame));
    }

    #[test]
    fn corrupted_shards_never_panic(
        len in LENGTH_PREFIX..=600,
        edits in prop::collection::vec(
            (any::<prop::sample::Index>(), 0u8..6, any::<u16>(), any::<u8>()),
            0..8,
        ),
    ) {
        let config = config(16, 4);
        let mut shards = Encoder::new(config).encode(&frame(len), 0.5).expect("encodes");
        for (target, field, value, byte) in edits {
            let shard = target.get_mut(&mut shards);
            match field {
                0 => shard.block = byte,
                1 => shard.index = value,
                2 => shard.data_count = value,
                3 => shard.parity_count = value,
                4 => shard.payload.truncate(usize::from(byte % 20)),
                _ => {
                    if let Some(first) = shard.payload.first_mut() {
                        *first = byte;
                    }
                }
            }
        }
        let mut decoder = Decoder::new(config);
        for shard in shards {
            let _ = decoder.push(shard);
        }
        let _ = decoder.unrecoverable();
    }

    #[test]
    fn arbitrary_shards_never_panic_or_break_the_decoder(
        max_data in prop::sample::select(vec![4u16, 256, 32767]),
        pushes in prop::collection::vec(
            (any::<u8>(), any::<u16>(), any::<u16>(), any::<u16>(), any::<[u8; 16]>()),
            1..24,
        ),
    ) {
        let mut decoder = Decoder::new(config(16, max_data));
        for (block, index, data_count, parity_count, payload) in pushes {
            let before = decoder.unrecoverable();
            let shard = Shard { block, index, data_count, parity_count, payload: payload.to_vec() };
            match decoder.push(shard) {
                Err(DecodeError::Inconsistent(_)) => break,
                Err(_) => prop_assert_eq!(decoder.unrecoverable(), before),
                Ok(_) => {}
            }
        }
    }

    #[test]
    fn corrupted_payloads_of_recovered_blocks_never_panic(
        len in LENGTH_PREFIX..=600,
        noise in prop::collection::vec(any::<[u8; 16]>(), 64),
        drop_data in 0usize..4,
    ) {
        let config = config(16, 4);
        let mut shards = Encoder::new(config).encode(&frame(len), 0.5).expect("encodes");
        for (shard, bytes) in shards.iter_mut().zip(&noise) {
            if shard.index >= shard.data_count || shard.index % 2 == 0 {
                shard.payload.copy_from_slice(bytes);
            }
        }
        let mut decoder = Decoder::new(config);
        for shard in shards.into_iter().skip(drop_data) {
            if matches!(decoder.push(shard), Err(DecodeError::Inconsistent(_))) {
                break;
            }
        }
    }
}

#[test]
fn shortest_frame_is_one_data_shard() {
    let config = config(1200, 256);
    let shortest = frame(LENGTH_PREFIX);
    let shards = Encoder::new(config)
        .encode(&shortest, 0.1)
        .expect("encodes");
    assert_eq!(shards.iter().filter(|s| s.index < s.data_count).count(), 1);
    assert_eq!(decode_all(config, shards), Some(shortest));
}

#[test]
fn frame_filling_exactly_one_shard() {
    let config = config(1200, 256);
    let encoder = Encoder::new(config);
    let exact = frame(1200);
    let shards = encoder.encode(&exact, 0.1).expect("encodes");
    assert_eq!(shards[0].data_count, 1);
    assert_eq!(decode_all(config, shards), Some(exact));

    let one_more = frame(1201);
    let shards = encoder.encode(&one_more, 0.1).expect("encodes");
    assert_eq!(shards[0].data_count, 2);
    assert_eq!(decode_all(config, shards), Some(one_more));
}

#[test]
fn block_capacity_edges() {
    let config = config(8, 3);
    let encoder = Encoder::new(config);
    let capacity = 3 * 8;
    for (len, blocks) in [
        (capacity, 1),
        (capacity + 1, 2),
        (2 * capacity, 2),
        (2 * capacity + 1, 3),
    ] {
        let original = frame(len);
        let shards = encoder.encode(&original, 0.34).expect("encodes");
        assert_eq!(blocks_of(&shards).len(), blocks, "frame of {len} bytes");
        assert_eq!(config.block_count(len), blocks, "frame of {len} bytes");
        assert!(
            shards
                .iter()
                .all(|s| s.data_count <= 3 && s.data_count >= 1)
        );
        assert_eq!(decode_all(config, shards), Some(original));
    }
}

#[test]
fn largest_frame_uses_all_blocks() {
    let config = config(4, 2);
    let encoder = Encoder::new(config);
    let largest = MAX_BLOCKS * 2 * 4;
    let original = frame(largest);
    let shards = encoder.encode(&original, 0.5).expect("encodes");
    assert_eq!(blocks_of(&shards).len(), MAX_BLOCKS);
    assert_eq!(decode_all(config, shards), Some(original));
    assert_eq!(
        encoder.encode(&frame(largest + 1), 0.5),
        Err(EncodeError::FrameTooLarge(largest + 1)),
    );
}

#[test]
fn parity_count_follows_ratio() {
    let encoder = Encoder::new(config(12, 256));
    let parity = |len, ratio| encoder.encode(&frame(len), ratio).expect("encodes")[0].parity_count;
    assert_eq!(parity(12 * 100, 0.0), 0);
    assert_eq!(parity(12, 0.01), 1);
    assert_eq!(parity(12 * 100, 0.1), 10);
    assert_eq!(parity(12 * 100 + 1, 0.1), 11);
    assert_eq!(parity(12 * 100, 1.0), 100);
}

#[test]
fn frame_without_parity_needs_every_data_shard() {
    let config = config(16, 4);
    let original = frame(100);
    let shards = Encoder::new(config)
        .encode(&original, 0.0)
        .expect("encodes");
    assert!(shards.iter().all(|s| s.parity_count == 0));
    assert_eq!(decode_all(config, shards.clone()), Some(original));

    let mut decoder = Decoder::new(config);
    for shard in shards.into_iter().skip(1) {
        assert_eq!(decoder.push(shard), Ok(None));
    }
    assert_eq!(
        decoder.unrecoverable(),
        Some(Unrecoverable { shards_short: 1 })
    );
}

#[test]
fn codec_supports_the_largest_configured_block() {
    let config = Config::new(2 * 1200, u16::MAX / 2).expect("valid config");
    let shards = Encoder::new(config)
        .encode(&frame(300_000), 1.0)
        .expect("encodes");
    assert_eq!(
        decode_all(config, shards.into_iter().rev()),
        Some(frame(300_000))
    );
}

#[test]
fn rejects_invalid_encoder_input() {
    let encoder = Encoder::new(config(1200, 256));
    for ratio in [-0.1, 1.1, f32::NAN, f32::INFINITY] {
        assert!(matches!(
            encoder.encode(&frame(8), ratio),
            Err(EncodeError::ParityRatio(_))
        ));
    }
    assert_eq!(
        encoder.encode(&[1, 0], 0.1),
        Err(EncodeError::LengthPrefix {
            declared: None,
            actual: 2
        })
    );
    let mut wrong = frame(8);
    wrong[0] = 9;
    assert_eq!(
        encoder.encode(&wrong, 0.1),
        Err(EncodeError::LengthPrefix {
            declared: Some(9),
            actual: 8
        })
    );
}

#[test]
fn rejects_invalid_config() {
    assert_eq!(Config::new(0, 8), Err(ConfigError::ShardPayload(0)));
    assert_eq!(Config::new(2, 8), Err(ConfigError::ShardPayload(2)));
    assert_eq!(Config::new(1201, 8), Err(ConfigError::ShardPayload(1201)));
    assert_eq!(Config::new(1200, 0), Err(ConfigError::MaxDataShards(0)));
    assert_eq!(
        Config::new(1200, u16::MAX),
        Err(ConfigError::MaxDataShards(u16::MAX))
    );
}

#[test]
fn reports_whether_parity_rebuilt_the_frame() {
    let config = config(16, 4);
    let original = frame(100);
    let shards = Encoder::new(config)
        .encode(&original, 0.5)
        .expect("encodes");
    let decode = |shards: Vec<Shard>| {
        let mut decoder = Decoder::new(config);
        let frame = shards
            .into_iter()
            .find_map(|shard| decoder.push(shard).expect("valid shard"));
        (frame, decoder.used_parity())
    };
    assert_eq!(decode(shards.clone()), (Some(original.clone()), false));
    let mut without_one = shards;
    without_one.remove(1);
    assert_eq!(decode(without_one), (Some(original), true));
}

#[test]
fn ignores_shards_after_delivery() {
    let config = config(16, 4);
    let original = frame(100);
    let shards = Encoder::new(config)
        .encode(&original, 0.5)
        .expect("encodes");
    let mut decoder = Decoder::new(config);
    let delivered: Vec<_> = shards
        .iter()
        .filter_map(|shard| decoder.push(shard.clone()).expect("valid shard"))
        .collect();
    assert_eq!(delivered, [original]);
    assert_eq!(decoder.unrecoverable(), None);
}

#[test]
fn reports_missing_shards() {
    let config = config(16, 4);
    let shards = Encoder::new(config)
        .encode(&frame(100), 0.5)
        .expect("encodes");
    let block_zero = shards.iter().filter(|s| s.block == 0).count();
    assert!(block_zero > 4, "test needs parity shards to drop");

    let mut decoder = Decoder::new(config);
    assert_eq!(
        decoder.unrecoverable(),
        Some(Unrecoverable { shards_short: 0 })
    );
    // Block 0 gets one shard fewer than it needs, and block 1 arrives nowhere.
    let k = usize::from(shards[0].data_count);
    for shard in shards.iter().filter(|s| s.block == 0).take(k - 1) {
        assert_eq!(decoder.push(shard.clone()), Ok(None));
    }
    assert_eq!(
        decoder.unrecoverable(),
        Some(Unrecoverable { shards_short: 1 })
    );
}

#[test]
fn reports_shards_of_unseen_blocks_once_the_length_is_known() {
    let config = config(16, 4);
    let shards = Encoder::new(config)
        .encode(&frame(100), 0.5)
        .expect("encodes");
    let mut decoder = Decoder::new(config);
    let k = usize::from(shards[0].data_count);
    for shard in shards.iter().filter(|s| s.block == 0).take(k) {
        assert_eq!(decoder.push(shard.clone()), Ok(None));
    }
    let total = 100usize.div_ceil(16);
    assert_eq!(
        decoder.unrecoverable(),
        Some(Unrecoverable {
            shards_short: total - k
        })
    );
}

#[test]
fn rejects_malformed_shards() {
    let config = config(16, 4);
    let good = Encoder::new(config)
        .encode(&frame(100), 0.5)
        .expect("encodes");
    let template = good[0].clone();
    let push = |edit: &dyn Fn(&mut Shard)| {
        let mut shard = template.clone();
        edit(&mut shard);
        Decoder::new(config).push(shard)
    };

    assert_eq!(
        push(&|s| _ = s.payload.pop()),
        Err(DecodeError::PayloadSize {
            expected: 16,
            got: 15
        })
    );
    assert_eq!(
        push(&|s| s.payload.push(0)),
        Err(DecodeError::PayloadSize {
            expected: 16,
            got: 17
        })
    );
    for (data, parity) in [(0, 2), (0, 0), (5, 2), (2, 5)] {
        assert_eq!(
            push(&|s| (s.data_count, s.parity_count) = (data, parity)),
            Err(DecodeError::BlockShape { data, parity }),
        );
    }
    assert_eq!(
        push(&|s| s.index = 4 + 2),
        Err(DecodeError::ShardIndex { index: 6, total: 6 }),
    );
    assert_eq!(
        push(&|s| s.index = u16::MAX),
        Err(DecodeError::ShardIndex {
            index: u16::MAX,
            total: 6
        }),
    );
}

#[test]
fn rejects_shards_that_change_a_blocks_shape() {
    let config = config(16, 4);
    let shards = Encoder::new(config)
        .encode(&frame(40), 0.5)
        .expect("encodes");
    let mut decoder = Decoder::new(config);
    assert_eq!(decoder.push(shards[0].clone()), Ok(None));
    let mut other = shards[1].clone();
    other.parity_count += 1;
    assert_eq!(decoder.push(other), Err(DecodeError::BlockMismatch(0)));
    // The decoder still works.
    let rest = shards[1..].iter().cloned();
    assert_eq!(
        rest.into_iter()
            .find_map(|s| decoder.push(s).expect("valid")),
        Some(frame(40))
    );
}

#[test]
fn inconsistent_length_prefix_fails_the_frame() {
    let config = config(16, 4);
    let mut shards = Encoder::new(config)
        .encode(&frame(40), 0.5)
        .expect("encodes");
    // Claim a frame far larger than the blocks that exist.
    shards[0].payload[..4].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut decoder = Decoder::new(config);
    let result = shards
        .into_iter()
        .map(|s| decoder.push(s))
        .find(Result::is_err);
    let Some(Err(error @ DecodeError::Inconsistent(_))) = result else {
        panic!("expected an inconsistent frame, got {result:?}");
    };
    let valid = Encoder::new(config)
        .encode(&frame(8), 0.5)
        .expect("encodes");
    assert_eq!(decoder.push(valid[0].clone()), Err(error));
}

#[test]
fn blocks_beyond_the_length_prefix_are_inconsistent() {
    let config = config(16, 4);
    let shards = Encoder::new(config)
        .encode(&frame(40), 0.5)
        .expect("encodes");
    let mut stray = shards[0].clone();
    (stray.block, stray.data_count, stray.parity_count) = (1, 2, 1);
    let mut decoder = Decoder::new(config);
    assert_eq!(decoder.push(stray), Ok(None));
    let result = shards
        .into_iter()
        .map(|s| decoder.push(s))
        .find(Result::is_err);
    assert!(matches!(result, Some(Err(DecodeError::Inconsistent(_)))));
}

#[test]
fn parity_count_per_block_comes_from_the_function_capped_at_k() {
    let config = config(12, 4);
    let encoder = Encoder::new(config);
    let original = frame(12 * 7);
    let shards = encoder
        .encode_with(&original, |data_count| data_count * 2 - 1)
        .expect("encodes");
    let shapes: Vec<_> = blocks_of(&shards)
        .values()
        .map(|block| (block[0].data_count, block[0].parity_count, block.len()))
        .collect();
    assert_eq!(shapes, [(4, 4, 8), (3, 3, 6)]);
    let parity_only = shards.into_iter().filter(|s| s.index >= s.data_count);
    assert_eq!(decode_all(config, parity_only), Some(original));
}

#[test]
fn reusable_encoder_matches_encoder_across_varying_frame_sizes() {
    let config = config(16, 4);
    let stateless = Encoder::new(config);
    let mut reusable = ReusableEncoder::new(config);
    assert_eq!(reusable.config(), config);

    // Exercise shortest frame, exact multiples, partial tails, single-block,
    // multi-block, zero parity, high parity, and shrinking/growing reuse.
    for (len, ratio) in [
        (LENGTH_PREFIX, 0.0),
        (LENGTH_PREFIX, 0.5),
        (16, 0.25),
        (17, 0.25),
        (64, 0.5),
        (65, 1.0),
        (250, 0.3),
        (20, 0.1),
        (300, 0.0),
        (300, 0.5),
    ] {
        let original = frame(len);
        let expected = stateless.encode(&original, ratio).expect("encodes");
        let encoded = reusable.encode(&original, ratio).expect("encodes");
        assert_eq!(encoded.len(), expected.len());
        assert!(!encoded.is_empty());
        let actual: Vec<Shard> = encoded.iter().map(|s| s.to_shard()).collect();
        assert_eq!(actual, expected, "mismatch for len={len} ratio={ratio}");
    }
}

#[test]
fn reusable_encoder_rejects_invalid_input() {
    let mut encoder = ReusableEncoder::new(config(1200, 256));
    assert!(matches!(
        encoder.encode(&frame(8), -0.1),
        Err(EncodeError::ParityRatio(_))
    ));
    assert_eq!(
        encoder.encode(&[1, 0], 0.1).expect_err("short frame"),
        EncodeError::LengthPrefix {
            declared: None,
            actual: 2
        }
    );
}

#[test]
fn reusable_decoder_resets_cleanly_across_lossless_lossy_abandoned_and_out_of_order_frames() {
    let config = config(16, 4);
    let mut encoder = ReusableEncoder::new(config);
    let mut decoder = Decoder::new(config);
    assert_eq!(decoder.config(), config);

    // 1. Multi-block lossless frame, shards arriving in order.
    let f1 = frame(100);
    let shards1: Vec<_> = encoder
        .encode(&f1, 0.5)
        .expect("encodes")
        .iter()
        .map(|s| s.to_shard())
        .collect();
    let mut delivered = None;
    for shard in &shards1 {
        if let Some(bytes) = decoder.push_ref(shard.as_shard_ref()).expect("valid") {
            delivered = Some(bytes.to_vec());
            break;
        }
    }
    assert_eq!(delivered, Some(f1.clone()));
    assert!(!decoder.used_parity());
    assert_eq!(decoder.frame(), Some(f1.as_slice()));
    assert_eq!(decoder.unrecoverable(), None);
    // Late shard after delivery is ignored while frame remains readable.
    assert_eq!(decoder.push_ref(shards1[0].as_shard_ref()), Ok(None));
    assert_eq!(decoder.frame(), Some(f1.as_slice()));

    // 2. Reset, then abandon an incomplete frame partway through.
    decoder.reset();
    assert_eq!(decoder.frame(), None);
    assert_eq!(decoder.push_ref(shards1[0].as_shard_ref()), Ok(None));
    assert!(decoder.unrecoverable().is_some());

    // 3. Reset, then feed a lossy frame with blocks arriving in reverse order.
    decoder.reset();
    let f2 = frame(150);
    let shards2: Vec<_> = encoder
        .encode(&f2, 0.5)
        .expect("encodes")
        .iter()
        .filter(|s| s.meta.index != 0)
        .map(|s| s.to_shard())
        .collect();
    let mut delivered = None;
    for shard in shards2.iter().rev() {
        if let Some(bytes) = decoder.push_ref(shard.as_shard_ref()).expect("valid") {
            delivered = Some(bytes.to_vec());
            break;
        }
    }
    assert_eq!(delivered, Some(f2.clone()));
    assert!(decoder.used_parity());
    assert_eq!(decoder.frame(), Some(f2.as_slice()));

    // 4. Reset after an inconsistent frame clears the sticky failure.
    decoder.reset();
    let mut broken = shards1;
    broken[0].payload[..4].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut err = None;
    for shard in &broken {
        if let Err(error) = decoder.push_ref(shard.as_shard_ref()) {
            err = Some(error);
            break;
        }
    }
    assert!(matches!(err, Some(DecodeError::Inconsistent(_))));

    // 5. Reset with a different config and decode cleanly.
    let other_config = config_with(24, 6);
    decoder.reset_with(other_config);
    assert_eq!(decoder.config(), other_config);
    let f3 = frame(200);
    let shards3 = Encoder::new(other_config)
        .encode(&f3, 0.25)
        .expect("encodes");
    let mut delivered = None;
    for shard in &shards3 {
        if let Some(bytes) = decoder.push_ref(shard.as_shard_ref()).expect("valid") {
            delivered = Some(bytes.to_vec());
            break;
        }
    }
    assert_eq!(delivered, Some(f3));
}

fn config_with(payload: usize, max_data: u16) -> Config {
    Config::new(payload, max_data).expect("valid config")
}

#[test]
fn frames_beyond_the_eager_slab_recover_through_sparse_blocks() {
    // 5000 shards of 1200 B make 6 MB blocks. The first fits the 8 MiB eager
    // slab; the second spills into sparse storage.
    let config = config(1200, 5000);
    let original = frame(14_000_000);
    let shards = Encoder::new(config)
        .encode(&original, 0.02)
        .expect("encodes");
    let blocks = blocks_of(&shards);
    assert!(blocks.len() >= 3, "frame must span several blocks");

    // Drop the first two data shards and the last data shard of each block,
    // then deliver the blocks in reverse order, shards reversed.
    let delivered: Vec<&Shard> = shards
        .iter()
        .filter(|shard| {
            let last = shard.data_count - 1;
            shard.index != 0 && shard.index != 1 && shard.index != last
        })
        .rev()
        .collect();
    assert!(delivered.len() < shards.len());

    let mut by_push = Decoder::new(config);
    let recovered = delivered
        .iter()
        .find_map(|shard| by_push.push((*shard).clone()).expect("valid shard"));
    assert!(
        recovered.as_deref().is_some_and(|bytes| bytes == original),
        "frame not recovered byte for byte"
    );
    assert!(by_push.used_parity());

    let mut by_slice = Decoder::new(config);
    let recovered = delivered.iter().find_map(|shard| {
        by_slice
            .push_slice(shard.meta(), &shard.payload)
            .expect("valid shard")
            .map(<[u8]>::to_vec)
    });
    assert!(
        recovered.as_deref().is_some_and(|bytes| bytes == original),
        "frame not recovered byte for byte"
    );
}

#[test]
fn sparse_large_blocks_do_not_amplify_memory_or_overflow() {
    // 256 single-shard blocks claiming k=32767 at 2400 B/shard would demand
    // ~20.1 GB if eagerly resized; sparse ingestion rejects > u32::MAX frame
    // bytes and stores only arrived shards below that bound.
    let big = Config::new(2400, 32767).expect("valid config");
    let mut decoder = Decoder::new(big);
    let payload = vec![0u8; 2400];
    let mut rejected = false;
    for block in 0u8..=255 {
        let meta = kestrel_fec::ShardMeta {
            block,
            index: 0,
            data_count: 32767,
            parity_count: 0,
        };
        match decoder.push_slice(meta, &payload) {
            Ok(None) => {}
            Err(DecodeError::Inconsistent(_)) => {
                rejected = true;
                break;
            }
            other => panic!("unexpected result at block {block}: {other:?}"),
        }
    }
    assert!(rejected, "20 GB of declared blocks must be rejected");
    decoder.reset();
}
