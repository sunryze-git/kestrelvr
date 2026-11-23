//! Rust core of the per-connection `kestrel-session` process.
//!
//! The C++ Monado layer in `server/monado/` links this crate as a static
//! library and calls it through the `cxx` bridge below.

use std::io::{self, IsTerminal};
use std::sync::{Mutex, PoisonError};

use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

pub mod pose;
pub mod telemetry;
pub mod vulkan;

use pose::PoseHistory;

#[cxx::bridge(namespace = "kestrel")]
pub(crate) mod ffi {
    /// A pose in Monado's tracking space: Y up, -Z forward, meters.
    #[derive(Debug, PartialEq)]
    struct Pose {
        /// Unit quaternion as `[x, y, z, w]`.
        orientation: [f32; 4],
        position: [f32; 3],
    }

    /// The Vulkan handles Monado's `vk_init_from_given` takes. Handles are
    /// the raw 64-bit values.
    #[derive(Debug)]
    struct VulkanDevice {
        get_instance_proc_addr: usize,
        instance: u64,
        physical_device: u64,
        device: u64,
        api_version: u32,
        main_queue_family: u32,
        external_fence_fd: bool,
        external_semaphore_fd: bool,
        device_uuid: [u8; 16],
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

/// Head poses the headset reported, behind the lock Monado's threads share.
static HEAD_POSES: Mutex<PoseHistory> = Mutex::new(PoseHistory::new());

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
    let pose = HEAD_POSES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .predict(at_timestamp_ns);
    ffi::Pose {
        orientation: pose.orientation,
        position: pose.position,
    }
}
