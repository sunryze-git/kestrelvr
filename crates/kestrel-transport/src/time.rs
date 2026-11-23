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

/// Monotonic clock in wrapping microseconds, for the `_us` timestamps of
/// protocol.md section 1.
pub(crate) fn monotonic_us() -> u32 {
    #[allow(clippy::cast_possible_truncation)]
    let wrapped = (monotonic_ns() / 1000) as u32;
    wrapped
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
