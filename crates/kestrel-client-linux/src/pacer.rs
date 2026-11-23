use std::thread;
use std::time::{Duration, Instant};

/// Wakes at a fixed rate, standing in for the display's vertical blank.
#[derive(Debug)]
pub struct Pacer {
    interval: Duration,
    next: Instant,
}

impl Pacer {
    pub fn new(millihertz: u32) -> Self {
        Self {
            interval: interval(millihertz),
            next: Instant::now(),
        }
    }

    pub fn set_rate(&mut self, millihertz: u32) {
        self.interval = interval(millihertz);
    }

    /// Sleeps until the next tick. A caller that fell behind skips the
    /// ticks it missed instead of running them back to back.
    pub fn wait(&mut self) {
        let now = Instant::now();
        if self.next > now {
            thread::sleep(self.next - now);
        } else {
            self.next = now;
        }
        self.next += self.interval;
    }
}

fn interval(millihertz: u32) -> Duration {
    Duration::from_nanos(1_000_000_000_000 / u64::from(millihertz.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_at_the_rate() {
        let mut pacer = Pacer::new(500_000);
        let start = Instant::now();
        for _ in 0..11 {
            pacer.wait();
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(20), "{elapsed:?}");
    }
}
