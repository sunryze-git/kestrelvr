//! Parity shards per FEC block from the measured loss (architecture.md
//! section 5).

/// Adaptive parity aims to lose fewer than this share of blocks when
/// datagrams are lost independently at the measured rate.
const TARGET_BLOCK_LOSS: f64 = 1e-4;

/// Loss rates above this are treated as this, which already asks for the
/// most parity a block may have.
const MAX_LOSS: f64 = 0.5;

/// Least and most parity shards per data shard, each from 0.0 to 1.0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParityBounds {
    pub(crate) least: f32,
    pub(crate) most: f32,
}

impl ParityBounds {
    /// Parity shards for a block of `data` data shards: the fewest that keep
    /// the chance of losing more shards than that below [`TARGET_BLOCK_LOSS`]
    /// when each is lost with probability `loss`, but at least `least` and at
    /// most `most` of `data`, rounded up.
    pub(crate) fn parity_count(self, data: u16, loss: f64) -> u16 {
        let least = ratio_of(data, self.least);
        let most = ratio_of(data, self.most).max(least);
        let loss = loss.clamp(0.0, MAX_LOSS);
        (least..most)
            .find(|&parity| more_lost_than(data + parity, parity, loss) <= TARGET_BLOCK_LOSS)
            .unwrap_or(most)
    }
}

/// `ceil(data * ratio)`, at most `data`.
fn ratio_of(data: u16, ratio: f32) -> u16 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let count = (f32::from(data) * ratio).ceil() as u16;
    count.min(data)
}

/// The chance that more than `allowed` of `shards` are lost when each is
/// lost with probability `loss`: the upper tail of the binomial
/// distribution.
fn more_lost_than(shards: u16, allowed: u16, loss: f64) -> f64 {
    if loss <= 0.0 {
        return 0.0;
    }
    let n = f64::from(shards);
    let odds = loss / (1.0 - loss);
    let mut probability = (1.0 - loss).powf(n);
    let mut tail = 0.0;
    for lost in 0..shards {
        let k = f64::from(lost);
        probability *= (n - k) / (k + 1.0) * odds;
        if lost + 1 > allowed {
            tail += probability;
        }
    }
    tail
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS: ParityBounds = ParityBounds {
        least: 0.05,
        most: 0.5,
    };

    #[test]
    fn binomial_tail_matches_direct_sums() {
        // 1 - 0.99^6 - 6 * 0.01 * 0.99^5
        assert!((more_lost_than(6, 1, 0.01) - 0.001_460).abs() < 1e-6);
        assert!((more_lost_than(10, 0, 0.5) - (1.0 - 0.5_f64.powi(10))).abs() < 1e-12);
        assert_eq!(more_lost_than(64, 0, 0.0), 0.0);
        assert!(more_lost_than(64, 64, 0.3) < 1e-12);
    }

    #[test]
    fn no_loss_gets_the_least_parity() {
        assert_eq!(BOUNDS.parity_count(58, 0.0), 3);
        assert_eq!(BOUNDS.parity_count(5, 0.0), 1);
    }

    #[test]
    fn parity_grows_with_loss_up_to_the_most() {
        // At 1% loss, more than 4 of 62 shards are lost with probability
        // 4.0e-4 and more than 5 of 63 with 4.2e-5.
        assert_eq!(BOUNDS.parity_count(58, 0.01), 5);
        assert_eq!(BOUNDS.parity_count(5, 0.01), 2);
        assert_eq!(BOUNDS.parity_count(58, 0.02), 7);
        assert_eq!(BOUNDS.parity_count(84, 0.05), 15);
        assert_eq!(BOUNDS.parity_count(58, 0.3), 29);
        assert_eq!(BOUNDS.parity_count(58, 1.0), 29);
    }

    #[test]
    fn equal_bounds_fix_the_ratio() {
        let fixed = ParityBounds {
            least: 0.1,
            most: 0.1,
        };
        assert_eq!(fixed.parity_count(58, 0.0), 6);
        assert_eq!(fixed.parity_count(58, 0.2), 6);
        assert_eq!(fixed.parity_count(5, 0.01), 1);
    }
}
