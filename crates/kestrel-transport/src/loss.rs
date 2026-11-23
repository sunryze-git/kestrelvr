//! Which server datagrams arrived, for the loss report of protocol.md
//! section 7.

use kestrel_proto::feedback::LossReport;

/// Counters tracked below the highest one received, one bit each in 64
/// words. A loss report covers at most this many, 512 bitmap bytes.
const WINDOW: u64 = 64 * 64;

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
            Some(highest) if counter <= highest => {
                if highest - counter < WINDOW {
                    self.set(counter);
                }
            }
            Some(highest) => {
                if counter - highest >= WINDOW {
                    self.received.fill(0);
                } else {
                    (highest + 1..counter).for_each(|skipped| self.clear(skipped));
                }
                self.set(counter);
                self.highest = Some(counter);
            }
            None => {
                self.set(counter);
                self.highest = Some(counter);
            }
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
        for offset in 0..covered {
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
        let bit = counter % WINDOW;
        (
            usize::try_from(bit / 64).expect("below WINDOW"),
            1 << (bit % 64),
        )
    }

    fn set(&mut self, counter: u64) {
        let (word, mask) = Self::slot(counter);
        self.received[word] |= mask;
    }

    fn clear(&mut self, counter: u64) {
        let (word, mask) = Self::slot(counter);
        self.received[word] &= !mask;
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
}
