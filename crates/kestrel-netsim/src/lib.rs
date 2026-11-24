//! Userspace network impairment for transport tests on loopback, where
//! `tc netem` would need root.
//!
//! [`UdpProxy`] relays datagrams between a client and a server with random
//! loss, burst loss, delay, jitter and stalls per direction. [`TcpProxy`]
//! relays a TCP connection and can stall it, as a dead link does, or cut it.

mod tcp;
mod udp;

use std::time::Duration;

pub use tcp::TcpProxy;
pub use udp::{Stats, UdpProxy};

/// What happens to datagrams in one direction.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Impairment {
    /// Probability that a datagram outside a burst is dropped.
    pub loss: f64,
    pub burst: Option<BurstLoss>,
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
