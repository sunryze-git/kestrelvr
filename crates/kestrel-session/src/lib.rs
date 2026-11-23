//! Rust core of the per-connection `kestrel-session` process.
//!
//! The C++ Monado layer in `server/monado/` links this crate as a static
//! library and calls it through the `cxx` bridge below.

use std::io::{self, IsTerminal};

use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

#[cxx::bridge(namespace = "kestrel")]
mod ffi {
    /// A pose in Monado's tracking space: Y up, -Z forward, meters.
    #[derive(Debug, PartialEq)]
    struct Pose {
        /// Unit quaternion as `[x, y, z, w]`.
        orientation: [f32; 4],
        position: [f32; 3],
    }

    extern "Rust" {
        /// Sets up logging and starts the Rust core. Monado calls this once,
        /// when it creates the instance.
        fn start_session();

        /// Head pose predicted for `at_timestamp_ns` on Monado's monotonic
        /// clock. Monado calls this concurrently from its IPC client threads
        /// and the compositor thread.
        fn predicted_head_pose(at_timestamp_ns: i64) -> Pose;
    }
}

/// Eye height above the stage origin of the stationary head.
/// `server/monado/instance.cpp` uses the same value for the LOCAL space offset.
const STANDING_EYE_HEIGHT_M: f32 = 1.6;

fn start_session() {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    // Fails only if a subscriber is already installed, which is fine.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal())
        .try_init()
        .ok();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "Rust core started");
}

fn predicted_head_pose(at_timestamp_ns: i64) -> ffi::Pose {
    tracing::trace!(at_timestamp_ns, "head pose query");
    ffi::Pose {
        orientation: [0.0, 0.0, 0.0, 1.0],
        position: [0.0, STANDING_EYE_HEIGHT_M, 0.0],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_is_stationary_at_standing_height() {
        let first = predicted_head_pose(0);
        let later = predicted_head_pose(1_000_000_000);
        assert_eq!(first, later);
        assert!((first.position[1] - STANDING_EYE_HEIGHT_M).abs() < f32::EPSILON);
        let norm: f32 = first.orientation.iter().map(|c| c * c).sum();
        assert!((norm - 1.0).abs() < f32::EPSILON);
    }
}
