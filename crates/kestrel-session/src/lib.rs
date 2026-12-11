//! Rust core of the `kestrel-session` process, the OpenXR runtime that
//! streams to one headset after another.
//!
//! The C++ Monado layer in `server/monado/` links this crate as a static
//! library and calls it through the `cxx` bridge below. Every bridge function
//! catches panics, so none unwinds into Monado.

use std::any::Any;
use std::io::{self, IsTerminal};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak,
};

use anyhow::{Context, Result, anyhow};
use ash::vk;
use kestrel_proto::input::{Buttons, Haptics};
use kestrel_proto::{Hand, PoseFlags};
use kestrel_solarxr::TrackerRole;
use kestrel_transport::monotonic_ns;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tracing::level_filters::LevelFilter;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

mod audio;
pub mod controller;
mod display;
mod encode;
mod foveation;
mod gaze;
mod microphone;
pub mod pacing;
pub mod pose;
mod recovery;
mod slimevr;
mod stream;
pub mod telemetry;
mod view;
pub mod vulkan;

use audio::AudioOutput;
use controller::Controllers;
use display::{Display, DisplayFile};
use encode::EyeEncoders;
use microphone::MicrophoneSource;
use pacing::FramePacer;
use pose::{Motion, PoseHistory};
use stream::Stream;
use view::VrView;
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

    /// A pose with its velocities, for Monado's `xrt_space_relation`. A
    /// velocity whose valid flag is false is zero.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Motion {
        pose: Pose,
        /// In m/s.
        linear_velocity: [f32; 3],
        /// The rotation axis scaled by the rate in rad/s.
        angular_velocity: [f32; 3],
        linear_velocity_valid: bool,
        angular_velocity_valid: bool,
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

    /// Which hand a controller is held in.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ControllerHand {
        Left,
        Right,
    }

    /// Grip and aim of a controller, with which parts are known. Before the
    /// headset reports the controller, nothing is.
    #[derive(Debug, Clone, Copy, PartialEq)]
    #[allow(clippy::struct_excessive_bools)]
    struct ControllerPoses {
        grip: Motion,
        aim: Motion,
        orientation_valid: bool,
        position_valid: bool,
        orientation_tracked: bool,
        position_tracked: bool,
    }

    /// The buttons of the Oculus Touch profile. Primary is A or X, secondary
    /// is B or Y.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[allow(clippy::struct_excessive_bools)]
    struct ControllerButtons {
        primary_click: bool,
        primary_touch: bool,
        secondary_click: bool,
        secondary_touch: bool,
        menu_click: bool,
        thumbstick_click: bool,
        thumbstick_touch: bool,
        trigger_touch: bool,
        thumbrest_touch: bool,
    }

    /// Buttons and axes of a controller. `active` is false until the
    /// headset has reported them.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct ControllerInput {
        active: bool,
        /// When they were sampled, on Monado's monotonic clock.
        timestamp_ns: i64,
        buttons: ControllerButtons,
        trigger: f32,
        squeeze: f32,
        thumbstick: [f32; 2],
    }

    /// One joint of a hand, in its controller's grip space.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct HandJoint {
        pose: Pose,
        radius_m: f32,
    }

    /// The joints of the hand holding a controller, in `XrHandJointEXT`
    /// order. `active` is false while finger tracking is off and while the
    /// headset sends no current joints; every joint is then the identity
    /// pose with radius 0.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct HandJoints {
        active: bool,
        joints: [HandJoint; 26],
    }

    /// A SlimeVR tracker apps get as a Monado device, one per SteamVR
    /// tracker toggle in SlimeVR.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TrackerRole {
        Waist,
        Chest,
        LeftKnee,
        RightKnee,
        LeftFoot,
        RightFoot,
        LeftElbow,
        RightElbow,
        LeftHand,
        RightHand,
    }

    /// A tracker's latest pose from SlimeVR, in the head pose's space.
    /// SlimeVR sends no velocities, and the pose is not predicted. Without
    /// a pose, `valid` is false and `pose` is the stage origin.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct TrackerPose {
        pose: Pose,
        valid: bool,
    }

    /// What the headset streams. Monado's HMD and compositor are set up
    /// from it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct StreamConfig {
        eye_width: u32,
        eye_height: u32,
        refresh_millihertz: u32,
        /// The headset shows the room behind alpha-blended frames, so apps
        /// are offered `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND`.
        alpha_blend: bool,
    }

    /// What the headset's own runtime calls it, from `Hello`, so that apps
    /// see the same name and vendor id (protocol.md section 4.5).
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct HeadsetIdentity {
        /// The device name, at most 255 bytes. Empty if the headset sent
        /// none.
        name: String,
        vendor_id: u32,
        has_vendor_id: bool,
    }

    /// The headset's eyes, from `Hello` (protocol.md section 4.5), for
    /// Monado's HMD.
    #[derive(Debug, Clone, Copy, PartialEq)]
    struct HeadsetViews {
        /// Each eye's field of view, left first. Valid if `has_fovs`.
        fovs: [Fov; 2],
        has_fovs: bool,
        /// The distance between the eyes in meters: the headset's, or else
        /// Monado's default.
        ipd_m: f32,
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

    /// One eye of a committed frame: a layer of an app's swapchain image or
    /// of the compositor's own image, on the session's device.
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
        /// The app ended the frame with `ALPHA_BLEND`, and the images'
        /// alpha is the frame's.
        alpha_blend: bool,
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
        /// The rate the headset's display refreshes at, which the stream
        /// follows.
        refresh_millihertz: u32,
    }

    unsafe extern "C++" {
        include!(<pthread.h>);

        #[namespace = ""]
        type pthread_mutex_t;
    }

    extern "Rust" {
        /// Sets up logging, starts listening for headsets and returns the
        /// display Monado's system is created for, the last headset's.
        /// Monado calls this once, when it creates the instance.
        fn start_session() -> Result<StreamConfig>;

        /// The name and vendor id of Monado's system, the last headset's.
        /// Valid after `start_session` returned.
        fn headset_identity() -> Result<HeadsetIdentity>;

        /// The fields of view and IPD of Monado's system, the last
        /// headset's. Valid after `start_session` returned.
        fn headset_views() -> Result<HeadsetViews>;

        /// Whether a headset is connected and reachable, so that its head
        /// pose is tracked. Safe to call from any thread.
        fn is_head_tracked() -> bool;

        /// Counts an app that connected to Monado, for kestrel-server.
        fn app_connected();

        /// Counts an app that disconnected from Monado.
        fn app_disconnected();

        /// The Vulkan instance and device that Monado's compositor and the
        /// encoders share, which `start_session` created.
        fn vulkan_device() -> Result<VulkanDevice>;

        /// Creates one encoder per eye on the shared device, with the mutex
        /// Monado guards its main queue with.
        ///
        /// # Safety
        ///
        /// `main_queue_mutex` must be initialized and outlive the session.
        unsafe fn start_encoders(main_queue_mutex: *mut pthread_mutex_t) -> Result<()>;

        /// Encodes both eyes of `frame` and returns once the GPU has read
        /// the images; sending happens afterwards. The images must stay
        /// unmodified until this returns. Encodes nothing while no headset
        /// is reachable. While a consumer streams from the VR View's node,
        /// it also scales the eye the `view-eye` setting picks into the node.
        fn submit_frame(frame: &Frame) -> Result<()>;

        /// The compositor's next frame after `now_ns`, placed so that both
        /// eyes reach the headset just before it takes them for display.
        fn predict_frame(now_ns: i64) -> FramePrediction;

        /// Head pose and velocities predicted for `at_timestamp_ns` on
        /// Monado's monotonic clock. Monado calls this concurrently from its
        /// IPC client threads and the compositor thread.
        fn predicted_head_motion(at_timestamp_ns: i64) -> Motion;

        /// Grip and aim of `hand`'s controller predicted for
        /// `at_timestamp_ns`, like [`predicted_head_motion`]. Safe to call
        /// from any thread.
        fn predicted_controller_poses(
            hand: ControllerHand,
            at_timestamp_ns: i64,
        ) -> ControllerPoses;

        /// The newest buttons and axes of `hand`'s controller. Safe to call
        /// from any thread.
        fn controller_input(hand: ControllerHand) -> ControllerInput;

        /// The current joints of the hand holding `hand`'s controller. Safe
        /// to call from any thread.
        fn hand_joints(hand: ControllerHand) -> HandJoints;

        /// Sends a vibration an app started on `hand`'s controller to the
        /// headset, after `XrHapticVibration`. Monado stops one with every
        /// value 0. Safe to call from any thread; does not wait for an
        /// encode.
        fn send_haptics(hand: ControllerHand, duration_ns: i64, frequency_hz: f32, amplitude: f32);

        /// The SlimeVR trackers Monado creates a device for, one per entry:
        /// every role with `--slimevr`, else none. Monado lists its devices
        /// to apps once, so this does not change while the session runs.
        fn tracker_roles() -> Vec<TrackerRole>;

        /// The name of `role`'s tracker device, which is also its serial.
        /// It contains "Tracker", is the same in every session and fits
        /// `XRT_DEVICE_NAME_LEN`.
        fn tracker_name(role: TrackerRole) -> String;

        /// The latest pose of `role`'s tracker, while SlimeVR gives apps
        /// one. Safe to call from any thread.
        fn tracker_pose(role: TrackerRole) -> TrackerPose;

        /// Stops the encoders, destroys the Vulkan device and closes the
        /// stream. Monado must no longer use the device.
        fn end_session();
    }
}

/// Head poses the headset reported, behind the lock Monado's threads share.
static HEAD_POSES: RwLock<PoseHistory> = RwLock::new(PoseHistory::new());

/// Controller poses and buttons the headset reported.
static CONTROLLERS: RwLock<Controllers> = RwLock::new(Controllers::new());

/// The session's stream, for haptics from Monado's IPC threads, which must
/// not wait behind an encode holding the session lock.
static STREAM: RwLock<Weak<Stream>> = RwLock::new(Weak::new());

/// Mirrors the active session stream's link state so `is_head_tracked` is a
/// single atomic load without locking `STREAM` or cloning `Arc<Connection>`.
static HEAD_TRACKED: AtomicBool = AtomicBool::new(false);

/// Places the compositor's frames on the headset's display timing. The event
/// thread feeds it and Monado's compositor thread asks it.
static FRAME_PACER: Mutex<FramePacer> = Mutex::new(FramePacer::new());

/// Apps connected to Monado.
static APPS: AtomicU32 = AtomicU32::new(0);

/// The process runs one Monado instance, so the bridge functions share one
/// session.
static SESSION: Mutex<Option<Session>> = Mutex::new(None);

/// Everything the session owns. Fields drop in order: the encoders and the
/// VR View before the device they run on.
#[derive(Debug)]
struct Session {
    encoders: Option<EyeEncoders>,
    /// The VR View's node, while PipeWire runs.
    view: Option<VrView>,
    vulkan: Option<Vulkan>,
    stream: Arc<Stream>,
    /// The PipeWire sink, removed when the session ends. It stays while
    /// headsets connect and disconnect.
    _audio: Option<AudioOutput>,
    /// The PipeWire source, removed when the session ends.
    _microphone: Option<MicrophoneSource>,
    /// The SlimeVR client with `--slimevr`, stopped when the session ends.
    _slimevr: Option<slimevr::Running>,
}

fn start_session() -> Result<ffi::StreamConfig> {
    init_logging();
    guarded(|| {
        let audio = AudioOutput::start()
            .inspect_err(|error| warn!("audio output is off: {error:#}"))
            .ok();
        let microphone = MicrophoneSource::start()
            .inspect_err(|error| warn!("the microphone is off: {error:#}"))
            .ok();
        let vulkan = Vulkan::new()?;
        let (listening, options) = stream::bind(
            AudioOutput::capabilities(audio.as_ref())
                | MicrophoneSource::capabilities(microphone.as_ref()),
            vulkan.encode_limits()?,
        )?;
        let slimevr = options.slimevr.then(slimevr::Running::start).transpose()?;
        let display_file = kestrel_transport::keys::default_dir()
            .map(|dir| DisplayFile::in_dir(&dir))
            .ok();
        let saved = display_file.as_ref().and_then(|file| {
            file.load()
                .inspect_err(|error| warn!("{error:#}"))
                .ok()
                .flatten()
        });
        let display = saved.unwrap_or_else(|| {
            info!("no headset's display is saved; apps see the default one");
            Display::default()
        });
        let stream = Stream::start_mirrored(
            listening,
            options,
            &display,
            display_file,
            stop_monado,
            &HEAD_TRACKED,
        )?;
        let config = stream.config();
        let stream = Arc::new(stream);
        *STREAM.write().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&stream);
        *session() = Some(Session {
            encoders: None,
            view: None,
            vulkan: Some(vulkan),
            stream,
            _audio: audio,
            _microphone: microphone,
            _slimevr: slimevr,
        });
        Ok(config)
    })
}

fn headset_identity() -> Result<ffi::HeadsetIdentity> {
    guarded(|| {
        let session = session();
        let session = session.as_ref().context("the session has not started")?;
        Ok(session.stream.identity())
    })
}

fn headset_views() -> Result<ffi::HeadsetViews> {
    guarded(|| {
        let session = session();
        let session = session.as_ref().context("the session has not started")?;
        Ok(session.stream.views())
    })
}

fn is_head_tracked() -> bool {
    HEAD_TRACKED.load(Ordering::Relaxed)
}

fn app_connected() {
    report_apps(APPS.fetch_add(1, Ordering::Relaxed) + 1);
}

fn app_disconnected() {
    report_apps(APPS.fetch_sub(1, Ordering::Relaxed).saturating_sub(1));
}

fn report_apps(count: u32) {
    let reported = guarded(|| {
        if let Some(stream) = stream() {
            stream.report_apps(count);
        }
        Ok(())
    });
    if let Err(error) = reported {
        error!("{error:#}");
    }
}

/// The session's stream, once `start_session` has returned.
pub(crate) fn stream() -> Option<Arc<Stream>> {
    STREAM
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

fn vulkan_device() -> Result<ffi::VulkanDevice> {
    guarded(|| {
        let session = session();
        let session = session.as_ref().context("the session has not started")?;
        let vulkan = session
            .vulkan
            .as_ref()
            .context("the Vulkan device has been destroyed")?;
        Ok(vulkan.handles())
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
        let config = session.stream.config();
        let eye_extent = vk::Extent2D {
            width: config.eye_width,
            height: config.eye_height,
        };
        session.view = VrView::start(&device, eye_extent)
            .inspect_err(|error| warn!("the VR View is off: {error:#}"))
            .ok();
        Ok(())
    })
}

fn submit_frame(frame: &ffi::Frame) -> Result<()> {
    guarded(|| {
        let mut session = session();
        let session = session.as_mut().context("the session has ended")?;
        let encoders = session
            .encoders
            .as_ref()
            .context("the encoders have not started")?;
        // Captured before the encode and finished after it, so that the view
        // also gets frames the encode skips while no headset is connected.
        let mut view_failed = false;
        let encoded = {
            let stream = &session.stream;
            let pending = match session
                .view
                .as_mut()
                .map(|view| view.capture(frame, || stream.view_eye()))
            {
                Some(Ok(pending)) => pending,
                Some(Err(error)) => {
                    warn!("the VR View is off: {error:#}");
                    view_failed = true;
                    None
                }
                None => None,
            };
            let encoded = encoders.encode(frame);
            if let Some(pending) = pending {
                pending.finish();
            }
            encoded
        };
        if view_failed {
            session.view = None;
        }
        encoded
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
        refresh_millihertz: prediction.refresh_millihertz,
    }
}

fn predicted_head_motion(at_timestamp_ns: i64) -> ffi::Motion {
    let predicted = guarded(|| {
        Ok(HEAD_POSES
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .predict(at_timestamp_ns))
    });
    bridge_motion(&predicted.unwrap_or_else(|error| {
        error!("{error:#}");
        Motion::still(pose::STATIONARY)
    }))
}

fn predicted_controller_poses(
    hand: ffi::ControllerHand,
    at_timestamp_ns: i64,
) -> ffi::ControllerPoses {
    let predicted = guarded(|| {
        let hand = controller_hand(hand)?;
        Ok(controllers_read().predict(hand, at_timestamp_ns))
    });
    let poses = predicted.unwrap_or_else(|error| {
        error!("{error:#}");
        controller::PredictedPoses {
            grip: Motion::still(pose::STATIONARY),
            aim: Motion::still(pose::STATIONARY),
            flags: PoseFlags::empty(),
        }
    });
    ffi::ControllerPoses {
        grip: bridge_motion(&poses.grip),
        aim: bridge_motion(&poses.aim),
        orientation_valid: poses.flags.contains(PoseFlags::ORIENTATION_VALID),
        position_valid: poses.flags.contains(PoseFlags::POSITION_VALID),
        orientation_tracked: poses.flags.contains(PoseFlags::ORIENTATION_TRACKED),
        position_tracked: poses.flags.contains(PoseFlags::POSITION_TRACKED),
    }
}

fn controller_input(hand: ffi::ControllerHand) -> ffi::ControllerInput {
    let input = guarded(|| Ok(controllers_read().input(controller_hand(hand)?)));
    let input = input.unwrap_or_else(|error| {
        error!("{error:#}");
        None
    });
    let Some(input) = input else {
        return ffi::ControllerInput {
            active: false,
            timestamp_ns: 0,
            buttons: controller_buttons(Buttons::empty()),
            trigger: 0.0,
            squeeze: 0.0,
            thumbstick: [0.0; 2],
        };
    };
    ffi::ControllerInput {
        active: true,
        timestamp_ns: input.time_ns,
        buttons: controller_buttons(input.buttons),
        trigger: input.trigger,
        squeeze: input.squeeze,
        thumbstick: input.thumbstick,
    }
}

fn hand_joints(hand: ffi::ControllerHand) -> ffi::HandJoints {
    let joints = guarded(|| {
        let hand = controller_hand(hand)?;
        Ok(controllers().joints(hand, monotonic_ns().cast_signed()))
    });
    let joints = joints.unwrap_or_else(|error| {
        error!("{error:#}");
        None
    });
    match joints {
        Some(joints) => ffi::HandJoints {
            active: true,
            joints: joints.map(|joint| {
                let pose = joint.pose();
                ffi::HandJoint {
                    pose: ffi::Pose {
                        orientation: pose.orientation,
                        position: pose.position,
                    },
                    radius_m: joint.radius_m(),
                }
            }),
        },
        None => ffi::HandJoints {
            active: false,
            joints: [ffi::HandJoint {
                pose: ffi::Pose {
                    orientation: [0.0, 0.0, 0.0, 1.0],
                    position: [0.0; 3],
                },
                radius_m: 0.0,
            }; kestrel_proto::input::HAND_JOINT_COUNT],
        },
    }
}

fn send_haptics(hand: ffi::ControllerHand, duration_ns: i64, frequency_hz: f32, amplitude: f32) {
    let sent = guarded(|| {
        if let Some(stream) = stream() {
            stream.send_haptics(&haptics(
                controller_hand(hand)?,
                duration_ns,
                frequency_hz,
                amplitude,
            ));
        }
        Ok(())
    });
    if let Err(error) = sent {
        error!("{error:#}");
    }
}

/// A haptics record for a vibration Monado passes on. A vibration without
/// amplitude stops the running one, which is how Monado stops vibrations,
/// and a duration of 0 or less asks for the shortest one, as Monado's state
/// tracker reads it.
fn haptics(hand: Hand, duration_ns: i64, frequency_hz: f32, amplitude: f32) -> Haptics {
    let duration_ns = if amplitude <= 0.0 {
        0
    } else if duration_ns <= 0 {
        -1
    } else {
        duration_ns
    };
    Haptics {
        hand,
        duration_ns,
        frequency_hz,
        amplitude: amplitude.clamp(0.0, 1.0),
    }
}

fn controller_hand(hand: ffi::ControllerHand) -> Result<Hand> {
    match hand {
        ffi::ControllerHand::Left => Ok(Hand::Left),
        ffi::ControllerHand::Right => Ok(Hand::Right),
        _ => Err(anyhow!("Monado named controller hand {}", hand.repr)),
    }
}

fn tracker_roles() -> Vec<ffi::TrackerRole> {
    let roles = guarded(|| {
        Ok(if slimevr::is_on() {
            TrackerRole::ALL.map(bridge_tracker_role).to_vec()
        } else {
            Vec::new()
        })
    });
    roles.unwrap_or_else(|error| {
        error!("{error:#}");
        Vec::new()
    })
}

fn tracker_name(role: ffi::TrackerRole) -> String {
    let name = guarded(|| Ok(slimevr::tracker_name(tracker_role(role)?).to_owned()));
    name.unwrap_or_else(|error| {
        error!("{error:#}");
        format!("KestrelVR Tracker {}", role.repr)
    })
}

fn tracker_pose(role: ffi::TrackerRole) -> ffi::TrackerPose {
    let pose = guarded(|| Ok(slimevr::pose(tracker_role(role)?)));
    let pose = pose.unwrap_or_else(|error| {
        error!("{error:#}");
        None
    });
    match pose {
        Some(pose) => ffi::TrackerPose {
            pose: ffi::Pose {
                orientation: [
                    pose.orientation.x,
                    pose.orientation.y,
                    pose.orientation.z,
                    pose.orientation.w,
                ],
                position: [pose.position.x, pose.position.y, pose.position.z],
            },
            valid: true,
        },
        None => ffi::TrackerPose {
            pose: ffi::Pose {
                orientation: [0.0, 0.0, 0.0, 1.0],
                position: [0.0; 3],
            },
            valid: false,
        },
    }
}

fn tracker_role(role: ffi::TrackerRole) -> Result<TrackerRole> {
    match role {
        ffi::TrackerRole::Waist => Ok(TrackerRole::Waist),
        ffi::TrackerRole::Chest => Ok(TrackerRole::Chest),
        ffi::TrackerRole::LeftKnee => Ok(TrackerRole::LeftKnee),
        ffi::TrackerRole::RightKnee => Ok(TrackerRole::RightKnee),
        ffi::TrackerRole::LeftFoot => Ok(TrackerRole::LeftFoot),
        ffi::TrackerRole::RightFoot => Ok(TrackerRole::RightFoot),
        ffi::TrackerRole::LeftElbow => Ok(TrackerRole::LeftElbow),
        ffi::TrackerRole::RightElbow => Ok(TrackerRole::RightElbow),
        ffi::TrackerRole::LeftHand => Ok(TrackerRole::LeftHand),
        ffi::TrackerRole::RightHand => Ok(TrackerRole::RightHand),
        _ => Err(anyhow!("Monado named tracker role {}", role.repr)),
    }
}

fn bridge_tracker_role(role: TrackerRole) -> ffi::TrackerRole {
    match role {
        TrackerRole::Waist => ffi::TrackerRole::Waist,
        TrackerRole::Chest => ffi::TrackerRole::Chest,
        TrackerRole::LeftKnee => ffi::TrackerRole::LeftKnee,
        TrackerRole::RightKnee => ffi::TrackerRole::RightKnee,
        TrackerRole::LeftFoot => ffi::TrackerRole::LeftFoot,
        TrackerRole::RightFoot => ffi::TrackerRole::RightFoot,
        TrackerRole::LeftElbow => ffi::TrackerRole::LeftElbow,
        TrackerRole::RightElbow => ffi::TrackerRole::RightElbow,
        TrackerRole::LeftHand => ffi::TrackerRole::LeftHand,
        TrackerRole::RightHand => ffi::TrackerRole::RightHand,
    }
}

fn controller_buttons(buttons: Buttons) -> ffi::ControllerButtons {
    ffi::ControllerButtons {
        primary_click: buttons.contains(Buttons::PRIMARY_CLICK),
        primary_touch: buttons.contains(Buttons::PRIMARY_TOUCH),
        secondary_click: buttons.contains(Buttons::SECONDARY_CLICK),
        secondary_touch: buttons.contains(Buttons::SECONDARY_TOUCH),
        menu_click: buttons.contains(Buttons::MENU_CLICK),
        thumbstick_click: buttons.contains(Buttons::THUMBSTICK_CLICK),
        thumbstick_touch: buttons.contains(Buttons::THUMBSTICK_TOUCH),
        trigger_touch: buttons.contains(Buttons::TRIGGER_TOUCH),
        thumbrest_touch: buttons.contains(Buttons::THUMBREST_TOUCH),
    }
}

fn bridge_motion(motion: &Motion) -> ffi::Motion {
    ffi::Motion {
        pose: ffi::Pose {
            orientation: motion.pose.orientation,
            position: motion.pose.position,
        },
        linear_velocity: motion.linear_velocity.unwrap_or_default(),
        angular_velocity: motion.angular_velocity.unwrap_or_default(),
        linear_velocity_valid: motion.linear_velocity.is_some(),
        angular_velocity_valid: motion.angular_velocity.is_some(),
    }
}

fn controllers_read() -> RwLockReadGuard<'static, Controllers> {
    CONTROLLERS.read().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn controllers() -> RwLockWriteGuard<'static, Controllers> {
    CONTROLLERS.write().unwrap_or_else(PoisonError::into_inner)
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
    fn haptics_follow_openxr_and_monado_stops() {
        let record = |duration_ns, amplitude| {
            let haptics = haptics(Hand::Right, duration_ns, 160.0, amplitude);
            (haptics.duration_ns, haptics.amplitude)
        };
        assert_eq!(record(20_000_000, 0.5), (20_000_000, 0.5));
        // XR_MIN_HAPTIC_DURATION.
        assert_eq!(record(-1, 0.5), (-1, 0.5));
        assert_eq!(record(0, 0.5), (-1, 0.5));
        // Monado stops a vibration with every value 0.
        assert_eq!(record(0, 0.0), (0, 0.0));
        assert_eq!(record(20_000_000, 0.0), (0, 0.0));
        assert_eq!(record(20_000_000, 1.5), (20_000_000, 1.0));
    }

    #[test]
    fn tracker_roles_cross_the_bridge_in_order() {
        for (repr, role) in (0..).zip(TrackerRole::ALL) {
            let bridged = bridge_tracker_role(role);
            assert_eq!(bridged.repr, repr);
            assert_eq!(tracker_role(bridged).expect("a known role"), role);
        }
        let unknown = ffi::TrackerRole { repr: 10 };
        assert!(tracker_role(unknown).is_err());
        assert_eq!(tracker_name(unknown), "KestrelVR Tracker 10");
        assert!(!tracker_pose(unknown).valid);
    }

    #[test]
    fn without_slimevr_there_are_no_trackers() {
        assert_eq!(tracker_roles(), []);
        assert!(!tracker_pose(ffi::TrackerRole::Waist).valid);
    }

    #[test]
    fn hands_are_inactive_before_the_headset_sends_joints() {
        let hand = hand_joints(ffi::ControllerHand::Left);
        assert!(!hand.active);
        assert_eq!(hand.joints[0].pose.orientation, [0.0, 0.0, 0.0, 1.0]);
        assert!(!hand_joints(ffi::ControllerHand { repr: 2 }).active);
    }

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
