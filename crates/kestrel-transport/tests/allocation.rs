//! Steady-state datagram sealing, opening, UDP message/audio sending,
//! loss/congestion tracking, parity calculation, and redundant reassembly
//! shards must not allocate on the heap, and neither must sending or
//! reassembling a frame once the FEC workspaces are warm.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use kestrel_fec::{Config, Encoder};
use kestrel_proto::datagram::{ShardHeader, StreamId, TAG_LEN};
use kestrel_proto::feedback::{LossReport, ReceiveSample};
use kestrel_proto::frame::{FrameFlags, FrameMetadata, FramePayload};
use kestrel_proto::{Fov, Pose};
use kestrel_transport::bench_support::{
    BenchCongestion, BenchLossTracker, BenchOpener, BenchReassembler, BenchSealer, parity_count,
    send_audio_once, send_message_once,
};

thread_local! {
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: every call is forwarded to `System`, which upholds the GlobalAlloc contract.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's layout is passed through unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the pointer and layout come from `alloc` above.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the pointer, layout and size are passed through unchanged.
        unsafe { System.realloc(pointer, layout, size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

#[test]
fn steady_state_seal_and_open_do_not_allocate() {
    let key = [0x33u8; 32];
    let body = [0x7au8; 1200];
    let sealer = BenchSealer::new(key);
    let mut opener = BenchOpener::new(key);
    let mut buf = Vec::with_capacity(1200 + 64);

    // Warm up once before measuring.
    sealer.seal_packet(StreamId::INPUT, &body, &mut buf);
    assert!(opener.open(&mut buf).is_some());

    let before = allocations();
    for _ in 0..200 {
        sealer.seal_packet(StreamId::INPUT, &body, &mut buf);
        assert!(opener.open(&mut buf).is_some());
    }
    assert_eq!(
        allocations(),
        before,
        "steady-state seal + open allocated {} times",
        allocations() - before
    );

    // Media batch seal must also be zero-allocation.
    let shard_data = [0x55u8; 1200];
    let shards: Vec<(u8, u16, u16, u16, &[u8])> = (0..100u16)
        .map(|i| (0, i, 90, 10, shard_data.as_slice()))
        .collect();
    let mut shard_buf = Vec::with_capacity(1200 + usize::from(ShardHeader::LEN) + TAG_LEN);
    let before = allocations();
    let mut count = 0usize;
    sealer.seal_media_batch(StreamId::VIDEO_LEFT, 1, &shards, &mut shard_buf, |_, _| {
        count += 1;
    });
    assert_eq!(count, 100);
    assert_eq!(
        allocations(),
        before,
        "seal_media_batch allocated {} times",
        allocations() - before
    );

    // Opener epoch rollover (rekey + cipher promotion) must not allocate.
    let epoch_start = (1u64 << 20) - 2;
    let edge_sealer = BenchSealer::with_start_counter(key, epoch_start);
    let mut edge_opener = BenchOpener::new(key);
    let mut rollover_pkts: Vec<Vec<u8>> = (0..5)
        .map(|_| {
            let mut pkt = Vec::with_capacity(1200 + 64);
            edge_sealer.seal_packet(StreamId::INPUT, &body, &mut pkt);
            pkt
        })
        .collect();
    let before = allocations();
    for pkt in &mut rollover_pkts {
        assert!(edge_opener.open(pkt).is_some());
    }
    assert_eq!(
        allocations(),
        before,
        "epoch rollover open allocated {} times",
        allocations() - before
    );
}

#[test]
fn udp_send_message_and_audio_do_not_allocate() {
    let loopback = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0);
    let sender = UdpSocket::bind(loopback).expect("sender binds");
    let receiver = UdpSocket::bind(loopback).expect("receiver binds");
    let to = receiver.local_addr().expect("addr");
    let sealer = BenchSealer::new([0x11u8; 32]);
    let body = [0x22u8; 96];
    let opus = [0x44u8; 160];

    // Warm up thread-local scratch buffer.
    send_message_once(&sender, to, &sealer, StreamId::INPUT, &body);
    send_audio_once(&sender, to, &sealer, StreamId::AUDIO_OUTPUT, 0, 0, &opus);

    let before = allocations();
    for seq in 1..=50u32 {
        send_message_once(&sender, to, &sealer, StreamId::INPUT, &body);
        send_audio_once(
            &sender,
            to,
            &sealer,
            StreamId::AUDIO_OUTPUT,
            seq,
            seq * 480,
            &opus,
        );
    }
    assert_eq!(
        allocations(),
        before,
        "udp send_message / send_audio allocated {} times",
        allocations() - before
    );
}

#[test]
fn loss_tracker_congestion_and_parity_do_not_allocate() {
    let mut tracker = BenchLossTracker::new();
    let mut congestion = BenchCongestion::new();
    let mut samples = Vec::with_capacity(32);
    let bounds = (20e6, 150e6);
    let mut counter = 0u64;
    let mut time_us = 0u32;
    let mut now_ns = 0u64;

    // Warm up internal deques to steady-state capacity.
    for _ in 0..120 {
        samples.clear();
        for i in 0..40u32 {
            tracker.record(counter);
            let send_us = time_us.wrapping_add(i * 50);
            congestion.sent(counter, send_us, 1242, false);
            if i % 4 == 0 {
                samples.push(ReceiveSample {
                    counter,
                    time_us: send_us.wrapping_add(2_000),
                });
            }
            counter += 1;
        }
        congestion.received(&samples);
        let report = LossReport {
            highest_counter: counter - 1,
            bitmap: vec![0xff; 5],
        };
        now_ns += 11_111_000;
        time_us = time_us.wrapping_add(11_111);
        congestion.lost(&report, now_ns);
        let _ = congestion.update(now_ns, bounds);
    }

    let report = LossReport {
        highest_counter: counter + 39,
        bitmap: vec![0xff; 5],
    };
    let before = allocations();
    for i in 0..40u32 {
        tracker.record(counter);
        let send_us = time_us.wrapping_add(i * 50);
        congestion.sent(counter, send_us, 1242, false);
        counter += 1;
    }
    congestion.received(&samples);
    now_ns += 11_111_000;
    congestion.lost(&report, now_ns);
    let _ = congestion.update(now_ns, bounds);
    let _ = congestion.loss(now_ns);
    let _ = parity_count(0.05, 0.5, 84, 0.05);
    assert_eq!(
        allocations(),
        before,
        "loss/congestion/parity allocated {} times",
        allocations() - before
    );
}

fn encode_500k_shards() -> Vec<(ShardHeader, Vec<u8>)> {
    let bitstream = vec![0x6bu8; 500_000];
    let metadata = FrameMetadata {
        display_time: 1,
        view_pose: Pose::default(),
        fov: Fov::default(),
        flags: FrameFlags::KEYFRAME,
        reference: None,
        foveation: None,
    };
    let config = Config::new(1200, 230).expect("valid config");
    let mut payload = FramePayload {
        block_count: 1,
        metadata,
        bitstream: &bitstream,
    };
    payload.block_count = u8::try_from(config.block_count(payload.encoded_len())).expect("u8");
    let mut bytes = Vec::with_capacity(payload.encoded_len());
    payload.encode(&mut bytes).expect("encodes");
    Encoder::new(config)
        .encode(&bytes, 0.1)
        .expect("encodes")
        .into_iter()
        .map(|shard| {
            (
                ShardHeader {
                    stream: StreamId::VIDEO_LEFT,
                    counter: 0,
                    frame_index: 0,
                    block_index: shard.block,
                    shard_index: shard.index,
                    data_shards: shard.data_count,
                    parity_shards: shard.parity_count,
                    send_time_us: 0,
                },
                shard.payload,
            )
        })
        .collect()
}

#[test]
fn reassembler_redundant_and_late_shards_do_not_allocate() {
    let shards = encode_500k_shards();
    let mut reassembler = BenchReassembler::new(Duration::from_millis(100), 2);
    let now = Instant::now();
    let mut counter = 1u64;

    // Warm up frame 1.
    for (h, data) in &shards {
        let mut header = *h;
        header.frame_index = 1;
        header.counter = counter;
        counter += 1;
        reassembler.push(&header, data, now, 1);
    }

    let block0_data_count = shards[0].0.data_shards;
    let block0_data: Vec<_> = shards
        .iter()
        .filter(|(h, _)| h.block_index == 0 && h.shard_index < block0_data_count)
        .collect();
    let block0_parity: Vec<_> = shards
        .iter()
        .filter(|(h, _)| h.block_index == 0 && h.shard_index >= block0_data_count)
        .collect();
    let block1_data: Vec<_> = shards
        .iter()
        .filter(|(h, _)| h.block_index == 1 && h.shard_index < h.data_shards)
        .collect();
    let block1_parity: Vec<_> = shards
        .iter()
        .filter(|(h, _)| h.block_index == 1 && h.shard_index >= h.data_shards)
        .collect();
    assert_ne!(block0_parity.len(), 0);
    assert_ne!(block1_data.len(), 0);
    assert_ne!(block1_parity.len(), 0);

    for (h, data) in &block0_data {
        let mut header = *h;
        header.frame_index = 2;
        header.counter = counter;
        counter += 1;
        reassembler.push(&header, data, now, 1);
    }

    // Duplicate shard of block 0 and all trailing parity shards of recovered block 0
    // must not allocate.
    let before = allocations();
    let mut dup = block0_data[0].0;
    dup.frame_index = 2;
    dup.counter = counter;
    counter += 1;
    reassembler.push(&dup, &block0_data[0].1, now, 1);
    for (h, data) in &block0_parity {
        let mut header = *h;
        header.frame_index = 2;
        header.counter = counter;
        counter += 1;
        reassembler.push(&header, data, now, 1);
    }
    assert_eq!(
        allocations(),
        before,
        "duplicate and trailing parity shards of recovered block allocated {} times",
        allocations() - before
    );

    // Finish block 1 so frame 2 delivers.
    let mut delivered = 0;
    for (h, data) in &block1_data {
        let mut header = *h;
        header.frame_index = 2;
        header.counter = counter;
        counter += 1;
        delivered += reassembler.push(&header, data, now, 1).0;
    }
    assert_eq!(delivered, 1);

    // Late shards (trailing parity of completed frame 2) must not allocate.
    let before = allocations();
    for (h, data) in &block1_parity {
        let mut header = *h;
        header.frame_index = 2;
        header.counter = counter;
        counter += 1;
        reassembler.push(&header, data, now, 1);
    }
    assert_eq!(
        allocations(),
        before,
        "late shards of completed frame allocated {} times",
        allocations() - before
    );
}

/// Reassembles frames, with and without lost shards, and counts the heap
/// allocations of each after a warm-up.
#[test]
fn reassembling_a_frame_does_not_allocate_in_steady_state() {
    let shards = encode_500k_shards();
    let mut reassembler = BenchReassembler::new(Duration::from_millis(100), 2);
    let now = Instant::now();
    let mut counter = 0u64;
    let mut frame_index = 0u32;
    let mut reassemble = |reassembler: &mut BenchReassembler, lost: &[(u8, u16)]| {
        frame_index += 1;
        let mut delivered = 0;
        for (h, data) in &shards {
            if lost.contains(&(h.block_index, h.shard_index)) {
                continue;
            }
            let mut header = *h;
            header.frame_index = frame_index;
            header.counter = counter;
            counter += 1;
            delivered += reassembler.push(&header, data, now, 1).0;
        }
        delivered
    };

    // One data shard of each block lost, so each block is rebuilt from parity.
    let lossy = [(0, 3), (1, 7)];
    for _ in 0..3 {
        assert_eq!(reassemble(&mut reassembler, &[]), 1);
        assert_eq!(reassemble(&mut reassembler, &lossy), 1);
    }

    for lost in [&[][..], &lossy[..]] {
        let before = allocations();
        for _ in 0..5 {
            assert_eq!(reassemble(&mut reassembler, lost), 1);
        }
        assert_eq!(
            allocations(),
            before,
            "reassembling frames with {} lost shards allocated {} times",
            lost.len(),
            allocations() - before
        );
    }
}

#[test]
fn sending_a_frame_does_not_allocate_in_steady_state() {
    let (_server, session, _keys) = common::direct_session();
    let frames: Vec<Vec<u8>> = [500_000, 250_000, 100_000]
        .into_iter()
        .map(|len| common::bitstream(len, 1))
        .collect();
    let metadata = common::metadata(1, true);

    for _ in 0..3 {
        for bitstream in &frames {
            session
                .server
                .send_frame(kestrel_transport::Eye::Left, &metadata, bitstream)
                .expect("frame sent");
        }
    }

    let before = allocations();
    for _ in 0..5 {
        for bitstream in &frames {
            session
                .server
                .send_frame(kestrel_transport::Eye::Left, &metadata, bitstream)
                .expect("frame sent");
        }
    }
    assert_eq!(
        allocations(),
        before,
        "send_frame allocated {} times for 15 frames",
        allocations() - before
    );
}
