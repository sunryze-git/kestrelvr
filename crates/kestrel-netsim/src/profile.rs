use std::time::Duration;

use crate::{BurstLoss, Impairment, RateLimit};

/// A named impairment of both directions, for measurements that later runs
/// repeat. With the same seed, the nth datagram of a direction meets the
/// same random draws in every run; how many datagrams a run sends still
/// depends on the stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Profile {
    pub name: &'static str,
    pub description: &'static str,
    /// From the server to the client.
    pub downstream: Impairment,
    /// From the client to the server.
    pub upstream: Impairment,
}

const NONE: Impairment = Impairment {
    loss: 0.0,
    burst: None,
    rate_limit: None,
    delay: Duration::ZERO,
    jitter: Duration::ZERO,
    stall: None,
};

const RANDOM_LOSS: Impairment = Impairment { loss: 0.01, ..NONE };

const BURSTS: Impairment = Impairment {
    burst: Some(BurstLoss::with_share(0.01, 8.0)),
    ..RANDOM_LOSS
};

const BOTTLENECK_DELAY: Duration = Duration::from_millis(2);

impl Profile {
    pub const CLEAN: Self = Self {
        name: "clean",
        description: "no impairment",
        downstream: NONE,
        upstream: NONE,
    };

    pub const LOSS: Self = Self {
        name: "loss-1",
        description: "1% random loss in both directions",
        downstream: RANDOM_LOSS,
        upstream: RANDOM_LOSS,
    };

    pub const LOSS_AND_BURSTS: Self = Self {
        name: "loss-1-bursts",
        description: "1% random loss plus bursts that drop another 1%, 8 datagrams long on \
                      average, in both directions",
        downstream: BURSTS,
        upstream: BURSTS,
    };

    pub const BOTTLENECK: Self = Self {
        name: "bottleneck",
        description: "100 Mbit/s from server to client with a 20 ms drop-tail queue, 2 ms \
                      delay in both directions",
        downstream: Impairment {
            rate_limit: Some(RateLimit {
                bits_per_second: 100_000_000,
                queue: Duration::from_millis(20),
            }),
            delay: BOTTLENECK_DELAY,
            ..NONE
        },
        upstream: Impairment {
            delay: BOTTLENECK_DELAY,
            ..NONE
        },
    };

    /// A link fast enough for the stream whose queue is shorter than one
    /// padded frame of both eyes sent at once, about 150 KB. It drops what a
    /// burst puts above 50 KB and passes a frame spread over a few
    /// milliseconds.
    pub const SHALLOW_QUEUE: Self = Self {
        name: "shallow-queue",
        description: "200 Mbit/s from server to client with a 2 ms drop-tail queue, 2 ms \
                      delay in both directions",
        downstream: Impairment {
            rate_limit: Some(RateLimit {
                bits_per_second: 200_000_000,
                queue: Duration::from_millis(2),
            }),
            delay: BOTTLENECK_DELAY,
            ..NONE
        },
        upstream: Impairment {
            delay: BOTTLENECK_DELAY,
            ..NONE
        },
    };

    pub const ALL: [Self; 5] = [
        Self::CLEAN,
        Self::LOSS,
        Self::LOSS_AND_BURSTS,
        Self::BOTTLENECK,
        Self::SHALLOW_QUEUE,
    ];

    /// The profile called `name`.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|profile| profile.name == name)
    }
}
