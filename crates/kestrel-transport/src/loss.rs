//! Which server datagrams arrived, for the loss report of protocol.md
//! section 7.

use kestrel_proto::feedback::LossReport;

/// Counters tracked below the highest one received, one bit each in 64
/// words. A loss report covers at most this many, 512 bitmap bytes.
const WINDOW: u64 = 64 * 64;
const WORD_MASK: usize = 63;

/// Clears every bit in `[start, end)` modulo `WINDOW` (4096) in word-sized
/// chunks. Caller ensures `end.saturating_sub(start) < WINDOW`.
pub(crate) fn clear_window_range(words: &mut [u64; 64], start: u64, end: u64) {
    let mut pos = start;
    while pos < end {
        #[allow(clippy::cast_possible_truncation)]
        let word = ((pos >> 6) as usize) & WORD_MASK;
        #[allow(clippy::cast_possible_truncation)]
        let bit_start = (pos & 63) as u32;
        let remaining = end - pos;
        let available = u64::from(64 - bit_start);
        #[allow(clippy::cast_possible_truncation)]
        let count = remaining.min(available) as u32;
        if count == 64 {
            words[word] = 0;
        } else {
            let mask = ((1u64 << count) - 1) << bit_start;
            words[word] &= !mask;
        }
        pos += u64::from(count);
    }
}

#[derive(Debug)]
pub(crate) struct LossTracker {
    highest: Option<u64>,
    /// Bit `c % WINDOW` is set if counter `c` within the window arrived.
    received: [u64; 64],
    /// Highest counter at the previous report.
    reported: Option<u64>,
}

impl LossTracker {
    pub(crate) fn new() -> Self {
        Self {
            highest: None,
            received: [0; 64],
            reported: None,
        }
    }

    pub(crate) fn record(&mut self, counter: u64) {
        match self.highest {
            Some(highest) if counter > highest => {
                let gap = counter - highest;
                if gap > 1 {
                    self.clear_gap(highest, counter, gap);
                }
                self.set(counter);
                self.highest = Some(counter);
            }
            Some(highest) => {
                if highest - counter < WINDOW {
                    self.set(counter);
                }
            }
            None => {
                self.set(counter);
                self.highest = Some(counter);
            }
        }
    }

    #[cold]
    fn clear_gap(&mut self, highest: u64, counter: u64, gap: u64) {
        if gap >= WINDOW {
            self.received.fill(0);
        } else {
            clear_window_range(&mut self.received, highest + 1, counter);
        }
    }

    /// Reports the counters since the previous report, or `None` before the
    /// first datagram.
    pub(crate) fn report(&mut self) -> Option<LossReport> {
        let highest = self.highest?;
        let since = self
            .reported
            .map_or(highest, |reported| highest.saturating_sub(reported));
        let covered = since.min(WINDOW - 1);
        let mut bitmap = vec![0u8; usize::try_from(covered.div_ceil(8)).expect("below WINDOW")];
        let full_words = covered / 64;
        for chunk in 0..full_words {
            // `covered <= highest`, so `64 * (chunk + 1) <= highest`.
            let bottom = highest - 64 * (chunk + 1);
            #[allow(clippy::cast_possible_truncation)]
            let w0 = ((bottom >> 6) as usize) & WORD_MASK;
            #[allow(clippy::cast_possible_truncation)]
            let shift = (bottom & 63) as u32;
            let bits = if shift == 0 {
                self.received[w0]
            } else {
                (self.received[w0] >> shift) | (self.received[(w0 + 1) & WORD_MASK] << (64 - shift))
            };
            let start = usize::try_from(chunk * 8).expect("below WINDOW");
            bitmap[start..start + 8].copy_from_slice(&bits.reverse_bits().to_le_bytes());
        }
        for offset in full_words * 64..covered {
            if self.get(highest - 1 - offset) {
                let offset = usize::try_from(offset).expect("below WINDOW");
                bitmap[offset / 8] |= 1 << (offset % 8);
            }
        }
        self.reported = Some(highest);
        Some(LossReport {
            highest_counter: highest,
            bitmap,
        })
    }

    fn slot(counter: u64) -> (usize, u64) {
        #[allow(clippy::cast_possible_truncation)]
        let word = ((counter >> 6) as usize) & WORD_MASK;
        (word, 1u64 << (counter & 63))
    }

    fn set(&mut self, counter: u64) {
        let (word, mask) = Self::slot(counter);
        self.received[word] |= mask;
    }

    fn get(&self, counter: u64) -> bool {
        let (word, mask) = Self::slot(counter);
        self.received[word] & mask != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_gaps_since_the_previous_report() {
        let mut tracker = LossTracker::new();
        assert_eq!(tracker.report(), None);
        for counter in [0, 1, 3, 4, 2, 7] {
            tracker.record(counter);
        }
        let report = tracker.report().expect("datagrams arrived");
        assert_eq!(report.highest_counter, 7);
        let received: Vec<_> = (0..7).map(|c| report.is_received(c)).collect();
        assert_eq!(
            received,
            [true, true, true, true, true, false, false].map(Some)
        );

        tracker.record(9);
        let report = tracker.report().expect("datagrams arrived");
        assert_eq!(report.bitmap.len(), 1);
        assert_eq!(report.is_received(8), Some(false));
        assert_eq!(report.is_received(7), Some(true));
        assert_eq!(report.is_received(6), Some(false));
    }

    #[test]
    fn jumps_beyond_the_window_forget_older_counters() {
        let mut tracker = LossTracker::new();
        tracker.record(0);
        tracker.record(WINDOW * 3);
        let report = tracker.report().expect("datagrams arrived");
        assert_eq!(
            report.bitmap.len(),
            usize::try_from(WINDOW / 8).expect("fits")
        );
        assert!(report.bitmap.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn word_wise_clear_and_report_match_bit_semantics_across_boundaries() {
        for base in [0u64, 61, 64, 4050, 4095, 8191] {
            for len in [1u64, 7, 63, 64, 65, 130, 300] {
                let mut tracker = LossTracker::new();
                // Pre-fill previous ring generation so stale bits exist if clearing fails.
                for c in base..base + len {
                    tracker.record(c);
                }
                let _ = tracker.report();
                let next_base = base + WINDOW;
                let mut expected = vec![false; usize::try_from(len).expect("small")];
                for i in 0..len {
                    if i % 7 != 2 && i % 11 != 5 {
                        tracker.record(next_base + i);
                        expected[usize::try_from(i).expect("small")] = true;
                    }
                }
                let highest = next_base + len;
                tracker.record(highest);
                let report = tracker.report().expect("report");
                assert_eq!(report.highest_counter, highest);
                for i in 0..len {
                    let c = next_base + i;
                    assert_eq!(
                        report.is_received(c),
                        Some(expected[usize::try_from(i).expect("small")]),
                        "base={base} len={len} c={c}"
                    );
                }
            }
        }
    }
}
