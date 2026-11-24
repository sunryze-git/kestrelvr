//! `Playout::pull` runs on the audio thread and must not allocate, also
//! when packets are lost and the buffer runs dry and starts again.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::time::Duration;

use kestrel_audio::{PACKET_FRAMES, Packetizer, Playout};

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

#[test]
fn pull_does_not_allocate() {
    let mut packetizer = Packetizer::new().unwrap();
    let samples = vec![0.25; 300 * PACKET_FRAMES * 2];
    let mut packets = Vec::new();
    packetizer
        .push(&samples, 0, |packet| {
            packets.push((packet.sequence, packet.timestamp, packet.opus.to_vec()));
        })
        .unwrap();
    let mut playout = Playout::new(Duration::from_millis(30)).unwrap();
    let mut out = vec![0.0; 2 * 256];
    let mut pulled = 0;
    // Fills, plays with a lost packet, runs dry and fills again.
    for (n, (sequence, timestamp, opus)) in packets.iter().enumerate() {
        if n % 50 != 25 {
            playout.push(*sequence, *timestamp, opus);
        }
        let before = allocations();
        // Dry spells: no packets for a while, then a burst.
        if !(100..110).contains(&(n % 150)) {
            for _ in 0..2 {
                playout.pull(&mut out, n as u64 * 10_000_000);
                pulled += 1;
            }
        }
        assert_eq!(allocations(), before, "pull allocated at packet {n}");
    }
    let stats = playout.stats();
    assert!(
        pulled > 0 && stats.concealed > 0 && stats.underruns > 0,
        "{stats:?}"
    );
}
