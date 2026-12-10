//! Allocation regression gates for `kestrel-fec`.
//!
//! Verifies both bounded allocation counts on the single-shot APIs and zero
//! steady-state heap allocations on the reusable encode and decode paths
//! (lossless and lossy, single-block and multi-block).

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use kestrel_fec::{Config, Decoder, Encoder, LENGTH_PREFIX, ReusableEncoder};

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call is forwarded to `System`, which upholds the contract.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's layout is passed through.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the pointer and layout come from `alloc` above.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the pointer and layout come from `alloc` above.
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

fn frame(size: usize) -> Vec<u8> {
    let mut frame: Vec<u8> = (0..size)
        .map(|i| u8::try_from(i * 31 % 251).expect("below 251"))
        .collect();
    let prefix = u32::try_from(size).expect("frame fits a u32");
    frame[..LENGTH_PREFIX].copy_from_slice(&prefix.to_le_bytes());
    frame
}

#[test]
fn single_shot_decode_and_encode_allocations_are_bounded() {
    let config = Config::new(1200, 256).expect("valid config");
    let encoder = Encoder::new(config);
    let data = frame(500_000);

    // Warm up reed-solomon-simd global lazy tables once.
    let warmup = encoder.encode(&data, 0.1).expect("encodes");
    {
        let mut decoder = Decoder::new(config);
        let _ = warmup
            .into_iter()
            .filter(|s| s.index != 0)
            .find_map(|s| decoder.push(s).expect("valid"));
    }

    let before_encode = allocations();
    let shards = encoder.encode(&data, 0.1).expect("encodes");
    let encode_allocs = allocations() - before_encode;

    let lossless: Vec<_> = shards
        .iter()
        .filter(|s| s.index < s.data_count)
        .cloned()
        .collect();
    let lossy: Vec<_> = shards.into_iter().filter(|s| s.index != 0).collect();

    let before_lossless = allocations();
    let mut decoder = Decoder::new(config);
    let recovered = lossless
        .into_iter()
        .find_map(|s| decoder.push(s).expect("valid"))
        .expect("recovers");
    let lossless_allocs = allocations() - before_lossless;
    assert_eq!(recovered, data);

    let before_lossy = allocations();
    let mut decoder = Decoder::new(config);
    let recovered = lossy
        .into_iter()
        .find_map(|s| decoder.push(s).expect("valid"))
        .expect("recovers");
    let lossy_allocs = allocations() - before_lossy;
    assert_eq!(recovered, data);

    // 500 KB = 417 data + 42 parity = 459 shards in 2 blocks:
    // - encode: 459 per-shard payload Vecs + 1 shards Vec + 1 RS encoder
    // - lossless decode: slab + block metadata + bitset only
    // - lossy decode: same plus parity slab and 1 shared RS decoder
    assert!(
        lossless_allocs <= 6,
        "lossless decode allocated {lossless_allocs} times (encode={encode_allocs}, lossy={lossy_allocs})"
    );
    assert!(
        lossy_allocs <= 12,
        "lossy decode allocated {lossy_allocs} times (encode={encode_allocs}, lossless={lossless_allocs})"
    );
    assert!(
        encode_allocs <= 464,
        "single-shot encode allocated {encode_allocs} times"
    );
}

#[test]
fn reusable_encode_and_decode_do_not_allocate_in_steady_state() {
    let config = Config::new(1200, 256).expect("valid config");
    let mut encoder = ReusableEncoder::new(config);
    let mut lossless_decoder = Decoder::new(config);
    let mut lossy_decoder = Decoder::new(config);

    let frames = [frame(500_000), frame(250_000), frame(100_000)];

    // Warm up at the largest frame size (lossless, lossy, and reverse block
    // arrival order) so slabs, assembled scratch and codec workspaces reach
    // their high-water mark.
    {
        let batch = encoder.encode(&frames[0], 0.1).expect("encodes");
        for shard in batch.iter().filter(|s| s.meta.index < s.meta.data_count) {
            if let Some(got) = lossless_decoder.push_ref(shard).expect("valid") {
                assert_eq!(got, frames[0].as_slice());
                break;
            }
        }
        assert!(lossless_decoder.frame().is_some());

        let reverse_lossless: Vec<_> = batch
            .iter()
            .filter(|s| s.meta.index < s.meta.data_count)
            .collect();
        lossless_decoder.reset();
        for shard in reverse_lossless.iter().rev().copied() {
            if let Some(got) = lossless_decoder.push_ref(shard).expect("valid") {
                assert_eq!(got, frames[0].as_slice());
                break;
            }
        }

        for shard in batch.iter().filter(|s| s.meta.index != 0) {
            if let Some(got) = lossy_decoder.push_ref(shard).expect("valid") {
                assert_eq!(got, frames[0].as_slice());
                break;
            }
        }
        assert!(lossy_decoder.frame().is_some());
    }

    // Steady state across varying frame sizes (500 KB, 250 KB, 100 KB, and
    // zero parity): zero heap allocations for encode, lossless decode, and
    // lossy parity recovery.
    let before = allocations();
    for round in 0..3 {
        for data in &frames {
            let ratio = if round == 2 { 0.0 } else { 0.1 };
            let batch = encoder.encode(data, ratio).expect("encodes");

            lossless_decoder.reset();
            let mut lossless_done = false;
            for shard in batch.iter().filter(|s| s.meta.index < s.meta.data_count) {
                if let Some(got) = lossless_decoder.push_ref(shard).expect("valid") {
                    assert_eq!(got, data.as_slice());
                    lossless_done = true;
                    break;
                }
            }
            assert!(lossless_done && !lossless_decoder.used_parity());

            if ratio > 0.0 {
                lossy_decoder.reset();
                let mut lossy_done = false;
                for shard in batch.iter().filter(|s| s.meta.index != 0) {
                    if let Some(got) = lossy_decoder.push_ref(shard).expect("valid") {
                        assert_eq!(got, data.as_slice());
                        lossy_done = true;
                        break;
                    }
                }
                assert!(lossy_done && lossy_decoder.used_parity());
            }
        }
    }
    assert_eq!(
        allocations(),
        before,
        "reusable FEC encode/decode allocated in steady state"
    );
}
