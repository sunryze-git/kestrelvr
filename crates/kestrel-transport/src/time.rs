use std::fmt;
use std::sync::Arc;

use nix::time::{ClockId, clock_gettime};

/// `CLOCK_MONOTONIC` in nanoseconds: the server time of protocol.md, and the
/// clock Monado uses.
///
/// # Panics
///
/// Panics if the kernel does not provide `CLOCK_MONOTONIC`, which Linux and
/// Android always do.
#[must_use]
pub fn monotonic_ns() -> u64 {
    let now = clock_gettime(ClockId::CLOCK_MONOTONIC).expect("CLOCK_MONOTONIC is always available");
    let seconds = u64::try_from(now.tv_sec()).expect("monotonic time is positive");
    let nanos = u64::try_from(now.tv_nsec()).expect("nanoseconds are below one second");
    seconds * 1_000_000_000 + nanos
}

/// Converts a `CLOCK_MONOTONIC` nanosecond timestamp to wrapping microseconds,
/// for the `_us` timestamps of protocol.md section 1.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn monotonic_us_from_ns(ns: u64) -> u32 {
    (ns / 1000) as u32
}

/// Sleeps until `CLOCK_MONOTONIC` reaches `target_ns` and returns the
/// monotonic timestamp on return. Wakes `SPIN_MARGIN_NS` early via
/// `clock_nanosleep(TIMER_ABSTIME)` and spins the final microseconds so
/// Linux's default 50 us timer slack does not introduce pacing bursts.
pub(crate) fn sleep_until_ns(target_ns: u64) -> u64 {
    const SPIN_MARGIN_NS: u64 = 75_000;
    loop {
        let now = monotonic_ns();
        if now >= target_ns {
            return now;
        }
        let remaining = target_ns - now;
        if remaining <= SPIN_MARGIN_NS {
            std::hint::spin_loop();
            continue;
        }
        sleep_monotonic_abs(target_ns - SPIN_MARGIN_NS);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn sleep_monotonic_abs(wake_ns: u64) {
    use nix::libc;

    let req = libc::timespec {
        tv_sec: libc::time_t::try_from(wake_ns / 1_000_000_000).unwrap_or(libc::time_t::MAX),
        tv_nsec: libc::c_long::try_from(wake_ns % 1_000_000_000)
            .expect("nanoseconds below 1e9 fit c_long"),
    };
    // SAFETY: `CLOCK_MONOTONIC` and `TIMER_ABSTIME` are valid constants, `req`
    // points to an initialized `timespec`, and `rem` is null (ignored with `TIMER_ABSTIME`).
    unsafe {
        libc::clock_nanosleep(
            libc::CLOCK_MONOTONIC,
            libc::TIMER_ABSTIME,
            &raw const req,
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn sleep_monotonic_abs(wake_ns: u64) {
    let remaining = wake_ns.saturating_sub(monotonic_ns());
    if remaining > 0 {
        std::thread::sleep(std::time::Duration::from_nanos(remaining));
    }
}

/// The headset's OpenXR clock, `XrTime` in nanoseconds.
///
/// Frame receive times, feedback and clock sync answers use it, so it must be
/// the clock the headset app passes to OpenXR, usually through
/// `xrConvertTimespecTimeToTimeKHR`.
#[derive(Clone)]
pub struct XrClock(Arc<dyn Fn() -> i64 + Send + Sync>);

impl XrClock {
    /// A clock that calls `now` for the current `XrTime`.
    pub fn new(now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    /// `CLOCK_MONOTONIC` as `XrTime`. Monado's `XrTime` is this clock;
    /// whether other runtimes match it is unverified.
    #[must_use]
    pub fn monotonic() -> Self {
        Self::new(|| monotonic_ns().cast_signed())
    }

    #[must_use]
    pub fn now(&self) -> i64 {
        (self.0)()
    }
}

impl fmt::Debug for XrClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("XrClock").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_until_ns_reaches_target_and_returns_now() {
        let now = monotonic_ns();
        assert!(sleep_until_ns(now) >= now);

        let target = monotonic_ns() + 300_000;
        let woke = sleep_until_ns(target);
        assert!(woke >= target, "woke early: woke={woke}, target={target}");
    }
}
