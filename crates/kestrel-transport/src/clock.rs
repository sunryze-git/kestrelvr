//! Clock sync estimates (protocol.md section 8).

use std::collections::VecDeque;
use std::time::Duration;

/// How often the server sends a clock query.
pub(crate) const QUERY_INTERVAL: Duration = Duration::from_millis(100);

/// Samples older than this are discarded. Short enough that the drift of
/// two crystal clocks, tens of parts per million, stays well below 1 ms.
const WINDOW_NS: u64 = 2_000_000_000;

/// Maps headset `XrTime` to server monotonic time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockOffset {
    /// `XrTime` minus server time, in nanoseconds.
    pub offset_ns: i64,
    /// Round trip of the clock sync exchange the offset comes from. The
    /// offset is off by at most half of it.
    pub round_trip_ns: u64,
}

impl ClockOffset {
    /// Builds the estimate from one exchange: server send `t0`, client
    /// receive `t1`, client send `t2` and server receive `t3`. Returns `None`
    /// for times that cannot come from a real exchange.
    pub(crate) fn from_exchange(t0: u64, t1: i64, t2: i64, t3: u64) -> Option<Self> {
        let (t0, t1, t2, t3) = (
            i128::from(t0),
            i128::from(t1),
            i128::from(t2),
            i128::from(t3),
        );
        let round_trip = (t3 - t0) - (t2 - t1);
        if t3 < t0 || t2 < t1 || round_trip < 0 {
            return None;
        }
        Some(Self {
            offset_ns: i64::try_from(i128::midpoint(t1 - t0, t2 - t3)).ok()?,
            round_trip_ns: u64::try_from(round_trip).ok()?,
        })
    }

    #[must_use]
    pub fn to_xr_time(&self, server_ns: u64) -> i64 {
        server_ns.cast_signed().wrapping_add(self.offset_ns)
    }

    #[must_use]
    pub fn to_server_ns(&self, xr_time: i64) -> u64 {
        xr_time.wrapping_sub(self.offset_ns).cast_unsigned()
    }
}

/// Keeps the sample with the smallest key among those taken within the last
/// [`WINDOW_NS`].
#[derive(Debug)]
pub(crate) struct MinWindow<K, V> {
    samples: VecDeque<(u64, K, V)>,
}

impl<K: Ord + Copy, V: Copy> MinWindow<K, V> {
    pub(crate) fn new() -> Self {
        Self {
            samples: VecDeque::new(),
        }
    }

    /// Adds a sample taken at `at_ns`, a time that never decreases.
    pub(crate) fn push(&mut self, at_ns: u64, key: K, value: V) {
        let oldest = at_ns.saturating_sub(WINDOW_NS);
        while self.samples.front().is_some_and(|(at, ..)| *at < oldest) {
            self.samples.pop_front();
        }
        self.samples.push_back((at_ns, key, value));
    }

    pub(crate) fn best(&self) -> Option<V> {
        self.samples
            .iter()
            .min_by_key(|(_, key, _)| *key)
            .map(|(.., value)| *value)
    }

    pub(crate) fn clear(&mut self) {
        self.samples.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_with_symmetric_delay_gives_the_exact_offset() {
        // XrTime runs 5 s ahead; 3 ms each way and 1 ms in the client.
        let offset = 5_000_000_000;
        let t0 = 1_000_000_000u64;
        let t1 = 1_003_000_000 + offset;
        let t2 = t1 + 1_000_000;
        let t3 = 1_007_000_000u64;
        let estimate = ClockOffset::from_exchange(t0, t1, t2, t3).expect("valid exchange");
        assert_eq!(estimate.offset_ns, offset);
        assert_eq!(estimate.round_trip_ns, 6_000_000);
        assert_eq!(estimate.to_xr_time(t0), 1_000_000_000 + offset);
        assert_eq!(estimate.to_server_ns(t1), 1_003_000_000);
    }

    #[test]
    fn impossible_exchanges_are_rejected() {
        assert_eq!(ClockOffset::from_exchange(10, 0, 0, 5), None);
        assert_eq!(ClockOffset::from_exchange(0, 10, 5, 20), None);
        assert_eq!(ClockOffset::from_exchange(0, 0, 30, 20), None);
    }

    #[test]
    fn window_keeps_the_smallest_recent_key() {
        let mut window = MinWindow::new();
        window.push(0, 1, 'a');
        window.push(1_000_000_000, 5, 'b');
        assert_eq!(window.best(), Some('a'));
        window.push(WINDOW_NS + 1, 3, 'c');
        assert_eq!(window.best(), Some('c'));
        window.clear();
        assert_eq!(window.best(), None);
    }
}
