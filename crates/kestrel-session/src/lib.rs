//! Rust core of the per-connection `kestrel-session` process.
//!
//! The C++ Monado layer in `server/monado/` links this crate as a static
//! library and calls it through the `cxx` bridge below. Every bridge function
//! catches panics, so none unwinds into Monado.

use std::any::Any;
use std::io::{self, IsTerminal};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, anyhow};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tracing::level_filters::LevelFilter;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

mod encode;
mod pacing;
pub mod pose;
mod stream;
pub mod telemetry;
pub mod vulkan;

use encode::EyeEncoders;
use pacing::FramePacer;
use pose::PoseHistory;
use stream::Stream;
use vulkan::{MonadoQueueLock, Vulkan};

#[cxx::bridge(namespace = "kestrel")]
mod ffi {
    /// A pose in Monado's tracking space: Y up, -Z forward, meters.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Pose {
        /// Unit quaternion as `[x, y, z, w]`.
        orientation: [f32; 4],
        position: [f32; 3],
    }

    /// Angles of a view's edges in radians, as `XrFovf`.
    #[derive(Debug, Clone, Copy, PartialEq)]
    #[allow(clippy::struct_field_names)]
    struct Fov {
        angle_left: f32,
        angle_right: f32,
        angle_up: f32,
        angle_down: f32,
    }

    /// What the headset streams. Monado's HMD and compositor are set up
    /// from it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct StreamConfig {
        eye_width: u32,
        eye_height: u32,
        refresh_millihertz: u32,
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

    /// One eye of a committed projection layer: a layer of a swapchain image
    /// on the session's device.
    #[derive(Debug, Clone, Copy)]
    struct EyeImage {
        image: u64,
        /// `VkFormat`.
        format: i32,
        width: u32,
        height: u32,
        array_layer: u32,
        /// `VkImageLayout` the image is in.
        layout: i32,
        /// The view pose the app rendered with.
        pose: Pose,
        fov: Fov,
    }

    /// A frame Monado's compositor hands over, left eye first.
    #[derive(Debug, Clone, Copy)]
    struct Frame {
        eyes: [EyeImage; 2],
        /// Predicted display time on Monado's monotonic clock.
        display_time_ns: i64,
    }

    /// When Monado's compositor commits its next frame, on Monado's
    /// monotonic clock.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct FramePrediction {
        frame_id: i64,
        wake_up_time_ns: i64,
        /// When the headset shows the frame. Apps render for this time.
        display_time_ns: i64,
        display_period_ns: i64,
    }

    unsafe extern "C++" {
        include!(<pthread.h>);

        #[namespace = ""]
        type pthread_mutex_t;
    }

    extern "Rust" {
        /// Sets up logging, listens for a headset and waits until one starts
        /// a session. Monado calls this once, when it creates the instance.
        fn start_session() -> Result<StreamConfig>;

        /// Makes a running or later `start_session` fail instead of waiting
        /// for a headset. Safe to call from any thread.
        fn cancel_session_start();

        /// Creates the Vulkan instance and device that Monado's compositor
        /// and the encoders share.
        fn create_vulkan_device() -> Result<VulkanDevice>;

        /// Creates one encoder per eye on the shared device, with the mutex
        /// Monado guards its main queue with.
        ///
        /// # Safety
        ///
        /// `main_queue_mutex` must be initialized and outlive the session.
        unsafe fn start_encoders(main_queue_mutex: *mut pthread_mutex_t) -> Result<()>;

        /// Encodes both eyes of `frame` and returns once the GPU has read
        /// the images; sending happens afterwards. The images must stay
        /// unmodified until this returns. Does nothing while the headset is
        /// away.
        fn submit_frame(frame: &Frame) -> Result<()>;

        /// The compositor's next frame after `now_ns`, placed so that both
        /// eyes reach the headset just before it takes them for display.
        fn predict_frame(now_ns: i64) -> FramePrediction;

        /// Head pose predicted for `at_timestamp_ns` on Monado's monotonic
        /// clock. Monado calls this concurrently from its IPC client threads
        /// and the compositor thread.
        fn predicted_head_pose(at_timestamp_ns: i64) -> Pose;

        /// Stops the encoders, destroys the Vulkan device and closes the
        /// stream. Monado must no longer use the device.
        fn end_session();
    }
}

/// Head poses the headset reported, behind the lock Monado's threads share.
static HEAD_POSES: Mutex<PoseHistory> = Mutex::new(PoseHistory::new());

/// Places the compositor's frames on the headset's display timing. The event
/// thread feeds it and Monado's compositor thread asks it.
static FRAME_PACER: Mutex<FramePacer> = Mutex::new(FramePacer::new());

/// Set when the process is asked to stop before a headset has connected.
static START_CANCELLED: AtomicBool = AtomicBool::new(false);

/// The process serves one headset, so the bridge functions share one session.
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Everything the session owns. Fields drop in order: the encoders before
/// the device they run on.
#[derive(Debug)]
struct Session {
    encoders: Option<EyeEncoders>,
    vulkan: Option<Vulkan>,
    stream: Arc<Stream>,
}

fn start_session() -> Result<ffi::StreamConfig> {
    init_logging();
    guarded(|| {
        let stream = Stream::start(stream::bind()?, &START_CANCELLED, stop_monado)?;
        let config = stream.config();
        frame_pacer().set_stream_rate(config.refresh_millihertz);
        *session() = Some(Session {
            encoders: None,
            vulkan: None,
            stream: Arc::new(stream),
        });
        Ok(config)
    })
}

fn cancel_session_start() {
    START_CANCELLED.store(true, Ordering::Relaxed);
}

fn create_vulkan_device() -> Result<ffi::VulkanDevice> {
    guarded(|| {
        let mut session = session();
        let session = session.as_mut().context("the session has not started")?;
        let vulkan = Vulkan::new()?;
        let handles = vulkan.handles();
        session.vulkan = Some(vulkan);
        Ok(handles)
    })
}

unsafe fn start_encoders(main_queue_mutex: *mut ffi::pthread_mutex_t) -> Result<()> {
    guarded(|| {
        let mut session = session();
        let session = session.as_mut().context("the session has not started")?;
        let vulkan = session
            .vulkan
            .as_ref()
            .context("the Vulkan device has not been created")?;
        // SAFETY: the caller guarantees the mutex is initialized and outlives
        // the session, which owns the encoders and the device.
        let lock = unsafe { MonadoQueueLock::new(main_queue_mutex.cast()) }?;
        let device = vulkan.encode_device(Arc::new(lock))?;
        session.encoders = Some(EyeEncoders::start(&device, &session.stream)?);
        Ok(())
    })
}

fn submit_frame(frame: &ffi::Frame) -> Result<()> {
    guarded(|| {
        let session = session();
        let session = session.as_ref().context("the session has ended")?;
        let encoders = session
            .encoders
            .as_ref()
            .context("the encoders have not started")?;
        encoders.encode(frame)
    })
}

fn predict_frame(now_ns: i64) -> ffi::FramePrediction {
    let predicted = guarded(|| Ok(frame_pacer().predict(now_ns)));
    let prediction = predicted.unwrap_or_else(|error| {
        error!("{error:#}");
        pacing::unpaced(now_ns)
    });
    ffi::FramePrediction {
        frame_id: prediction.frame_id,
        wake_up_time_ns: prediction.wake_up_ns,
        display_time_ns: prediction.display_ns,
        display_period_ns: prediction.period_ns,
    }
}

fn predicted_head_pose(at_timestamp_ns: i64) -> ffi::Pose {
    let predicted = guarded(|| {
        Ok(HEAD_POSES
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .predict(at_timestamp_ns))
    });
    let pose = predicted.unwrap_or_else(|error| {
        error!("{error:#}");
        pose::STATIONARY
    });
    ffi::Pose {
        orientation: pose.orientation,
        position: pose.position,
    }
}

fn end_session() {
    let ended = guarded(|| {
        let taken = session().take();
        if let Some(session) = taken {
            session.stream.end();
            drop(session);
            info!("session ended");
        }
        Ok(())
    });
    if let Err(error) = ended {
        error!("{error:#}");
    }
}

/// Asks Monado's IPC main loop to stop. `main.cpp` handles SIGTERM.
fn stop_monado() {
    if let Err(error) = kill(Pid::this(), Signal::SIGTERM) {
        warn!("cannot stop the session with SIGTERM: {error}");
    }
}

fn frame_pacer() -> MutexGuard<'static, FramePacer> {
    FRAME_PACER.lock().unwrap_or_else(PoisonError::into_inner)
}

fn session() -> MutexGuard<'static, Option<Session>> {
    SESSION.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `body`, turning a panic into an error.
fn guarded<T>(body: impl FnOnce() -> Result<T>) -> Result<T> {
    panic::catch_unwind(AssertUnwindSafe(body)).unwrap_or_else(|payload| {
        Err(anyhow!(
            "the Rust core panicked: {}",
            panic_message(&*payload)
        ))
    })
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown cause")
}

fn init_logging() {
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
    info!(version = env!("CARGO_PKG_VERSION"), "Rust core started");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panics_become_errors() {
        let error = guarded::<()>(|| panic!("boom")).expect_err("a panic is an error");
        assert_eq!(error.to_string(), "the Rust core panicked: boom");
        let index = 3;
        let error = guarded::<()>(|| panic!("index {index} out of range"))
            .expect_err("a panic is an error");
        assert_eq!(
            error.to_string(),
            "the Rust core panicked: index 3 out of range"
        );
    }
}
