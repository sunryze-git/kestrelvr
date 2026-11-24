//! Userspace network impairment for transport tests on loopback, where
//! `tc netem` would need root.
//!
//! [`UdpProxy`] relays datagrams between a client and a server with random
//! loss, burst loss, a rate limit with a queue, delay, jitter and stalls per
//! direction. [`TcpProxy`] relays a TCP connection and can stall it, as a
//! dead link does, or cut it. [`Profile`] names the impairments that
//! transport changes are measured on.

mod profile;
mod tcp;
mod udp;

use std::time::Duration;

pub use profile::Profile;
pub use tcp::TcpProxy;
pub use udp::{Stats, UdpProxy};

/// What happens to datagrams in one direction.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Impairment {
    /// Probability that a datagram outside a burst is dropped.
    pub loss: f64,
    pub burst: Option<BurstLoss>,
    pub rate_limit: Option<RateLimit>,
    /// Delay added to every datagram.
    pub delay: Duration,
    /// Extra delay drawn uniformly from `0..=jitter` for each datagram.
    /// Datagrams can overtake each other, as with `netem`.
    pub jitter: Duration,
    /// Periodic stall of the whole link.
    pub stall: Option<Stall>,
}

/// A link that stops for `length` at the start of every `period`, counted
/// from when the impairment was set, then delivers what it held back at
/// once, as a Wi-Fi link that stops and catches up does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stall {
    pub period: Duration,
    pub length: Duration,
}

/// Gilbert-Elliott loss: before each datagram the link enters a burst with
/// probability `enter` or, inside one, leaves it with probability `exit`.
/// Datagrams inside a burst are dropped with probability `loss`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BurstLoss {
    pub enter: f64,
    pub exit: f64,
    pub loss: f64,
}

impl BurstLoss {
    /// Bursts that drop every datagram, `mean_length` datagrams long on
    /// average, and `share` of all datagrams in the long run.
    #[must_use]
    pub const fn with_share(share: f64, mean_length: f64) -> Self {
        let exit = 1.0 / mean_length;
        Self {
            enter: share * exit / (1.0 - share),
            exit,
            loss: 1.0,
        }
    }
}

/// A bottleneck: datagrams leave one after another at `bits_per_second`,
/// and one that would wait in the queue longer than `queue` is dropped, as
/// a full drop-tail router queue drops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub bits_per_second: u64,
    pub queue: Duration,
}
