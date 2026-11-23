use std::thread;
use std::time::Duration;

use kestrel_transport::XrClock;

/// Ticks at a fixed rate on `clock`, standing in for the display's vertical
/// blank.
#[derive(Debug)]
pub struct Pacer {
    clock: XrClock,
    interval_ns: i64,
    next: i64,
}

impl Pacer {
    pub fn new(clock: XrClock, millihertz: u32) -> Self {
        Self {
            next: clock.now(),
            clock,
            interval_ns: interval_ns(millihertz),
        }
    }

    pub fn set_rate(&mut self, millihertz: u32) {
        self.interval_ns = interval_ns(millihertz);
    }

    pub fn interval_ns(&self) -> i64 {
        self.interval_ns
    }

    /// Sleeps until the next tick and returns its time. A caller that fell
    /// behind gets the latest tick at once and skips the ticks it missed, so
    /// later ticks keep their phase, like a display's.
    pub fn wait(&mut self) -> i64 {
        let now = self.clock.now();
        if self.next > now {
            thread::sleep(Duration::from_nanos((self.next - now).unsigned_abs()));
        } else {
            self.next += (now - self.next) / self.interval_ns * self.interval_ns;
        }
        let tick = self.next;
        self.next += self.interval_ns;
        tick
    }
}

fn interval_ns(millihertz: u32) -> i64 {
    1_000_000_000_000 / i64::from(millihertz.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_at_the_rate() {
        let clock = XrClock::monotonic();
        let mut pacer = Pacer::new(clock.clone(), 500_000);
        let first = pacer.wait();
        for tick in 1..11 {
            assert_eq!(pacer.wait(), first + tick * 2_000_000);
            assert!(clock.now() >= first + tick * 2_000_000);
        }
    }

    #[test]
    fn a_late_caller_skips_missed_ticks_and_keeps_the_phase() {
        let clock = XrClock::monotonic();
        let mut pacer = Pacer::new(clock.clone(), 500_000);
        let first = pacer.wait();
        thread::sleep(Duration::from_millis(7));
        let late = pacer.wait();
        assert_eq!((late - first) % 2_000_000, 0);
        assert!(late >= first + 6_000_000);
        assert!(late <= clock.now());
    }
}
