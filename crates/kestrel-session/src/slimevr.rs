//! The session's SlimeVR client (docs/slimevr.md): tracker poses for
//! Monado's tracker devices, and the head and controller poses SlimeVR
//! places its skeleton from.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use kestrel_proto::{Hand, PoseFlags};
use kestrel_session_link::{FromSession, SlimeVrState};
use kestrel_solarxr::socket::SocketDirs;
use kestrel_solarxr::{Client, Config, FedDevice, Pose, Quat, Status, TrackerRole, Vec3};
use tracing::info;

/// How often the event thread checks whether the client's state changed.
const STATE_POLL: Duration = Duration::from_millis(500);

/// How long a fed device may go without a new pose before SlimeVR hears that
/// it is not tracked. The headset stops sending a controller's poses when the
/// controller turns off or the user puts it down to track hands.
const STALE_AFTER: Duration = Duration::from_millis(250);

/// The client while `--slimevr` is on. Monado's threads read tracker poses
/// from it and the event thread feeds it.
static CLIENT: Mutex<Option<Feeding>> = Mutex::new(None);

/// Fast-path flag so pose ingestion and queries skip locking `CLIENT` while
/// `--slimevr` is off.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// The client, and when it was last given a tracked pose of each device.
#[derive(Debug)]
struct Feeding {
    client: Client,
    fed_at: [Option<Instant>; 3],
}

impl Feeding {
    fn new(client: Client) -> Self {
        Self {
            client,
            fed_at: [None; 3],
        }
    }

    fn feed(&mut self, device: FedDevice, pose: Option<Pose>, now: Instant) {
        self.fed_at[device as usize] = pose.map(|_| now);
        self.client.feed(device, pose);
    }

    /// Tells SlimeVR once that each device without a new pose for
    /// [`STALE_AFTER`] is not tracked.
    fn expire(&mut self, now: Instant) {
        for device in FedDevice::ALL {
            if self.fed_at[device as usize]
                .is_some_and(|fed_at| now.duration_since(fed_at) >= STALE_AFTER)
            {
                self.feed(device, None, now);
            }
        }
    }
}

/// The running client. Dropping it stops the client's thread.
#[derive(Debug)]
pub struct Running(());

impl Running {
    /// Starts the client, which looks for a SlimeVR server until it is
    /// dropped.
    ///
    /// # Errors
    ///
    /// Fails if the client's thread cannot start.
    pub fn start() -> Result<Self> {
        let started = Client::start(Config::new(SocketDirs::from_env()))
            .context("cannot start the SlimeVR client thread")?;
        *client() = Some(Feeding::new(started));
        ENABLED.store(true, Ordering::Release);
        info!("SlimeVR trackers are on; looking for the SlimeVR server");
        Ok(Self(()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Taken out of the lock first, so that Monado's threads do not wait
        // while the client's thread stops.
        ENABLED.store(false, Ordering::Release);
        let client = client().take();
        drop(client);
    }
}

/// Whether the client runs, so that the session has tracker devices.
pub fn is_on() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// The name of the tracker device for `role`, which is also its serial.
/// OpenVR apps tell trackers apart by serial, so each role keeps its own,
/// and xrizer makes a generic tracker only of a device whose name contains
/// "tracker".
pub fn tracker_name(role: TrackerRole) -> &'static str {
    match role {
        TrackerRole::Waist => "KestrelVR Tracker Waist",
        TrackerRole::Chest => "KestrelVR Tracker Chest",
        TrackerRole::LeftKnee => "KestrelVR Tracker Left Knee",
        TrackerRole::RightKnee => "KestrelVR Tracker Right Knee",
        TrackerRole::LeftFoot => "KestrelVR Tracker Left Foot",
        TrackerRole::RightFoot => "KestrelVR Tracker Right Foot",
        TrackerRole::LeftElbow => "KestrelVR Tracker Left Elbow",
        TrackerRole::RightElbow => "KestrelVR Tracker Right Elbow",
        TrackerRole::LeftHand => "KestrelVR Tracker Left Hand",
        TrackerRole::RightHand => "KestrelVR Tracker Right Hand",
    }
}

/// The latest pose of the tracker with `role`, if SlimeVR gives apps one.
pub fn pose(role: TrackerRole) -> Option<Pose> {
    if !ENABLED.load(Ordering::Acquire) {
        return None;
    }
    client()
        .as_ref()
        .and_then(|feeding| feeding.client.pose(role))
}

/// Gives SlimeVR a pose the headset reported for `device`, or tells it the
/// device is not tracked unless `flags` say the pose is valid and its
/// orientation tracked, as Monado's SolarXR feeder does. Does nothing while
/// the client is off.
pub fn feed(device: FedDevice, pose: kestrel_proto::Pose, flags: PoseFlags) {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    if let Some(feeding) = client().as_mut() {
        let tracked = flags.contains(
            PoseFlags::ORIENTATION_VALID
                | PoseFlags::POSITION_VALID
                | PoseFlags::ORIENTATION_TRACKED,
        );
        feeding.feed(device, tracked.then(|| solarxr_pose(pose)), Instant::now());
    }
}

/// Tells SlimeVR that each device the headset stopped reporting is not
/// tracked.
pub fn expire_stale_poses() {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    if let Some(feeding) = client().as_mut() {
        feeding.expire(Instant::now());
    }
}

/// Tells SlimeVR that the head and controllers are not tracked, while no
/// headset is reachable.
pub fn feed_untracked() {
    if !ENABLED.load(Ordering::Acquire) {
        return;
    }
    if let Some(feeding) = client().as_mut() {
        let now = Instant::now();
        for device in FedDevice::ALL {
            feeding.feed(device, None, now);
        }
    }
}

/// What SlimeVR calls `hand`'s controller.
pub fn controller(hand: Hand) -> FedDevice {
    match hand {
        Hand::Left => FedDevice::LeftController,
        Hand::Right => FedDevice::RightController,
    }
}

fn solarxr_pose(pose: kestrel_proto::Pose) -> Pose {
    let [x, y, z, w] = pose.orientation;
    let [px, py, pz] = pose.position;
    Pose {
        orientation: Quat { x, y, z, w },
        position: Vec3 {
            x: px,
            y: py,
            z: pz,
        },
    }
}

/// The client's state as kestrel-server last heard it.
#[derive(Debug, Default)]
pub struct StateReport {
    reported: Option<(SlimeVrState, u32)>,
    polled_at: Option<Instant>,
}

impl StateReport {
    /// The message for kestrel-server if the client's state changed since
    /// the last one, or if there was none. Checks at most every
    /// [`STATE_POLL`].
    pub fn due(&mut self, now: Instant) -> Option<FromSession> {
        if self
            .polled_at
            .is_some_and(|polled_at| now.duration_since(polled_at) < STATE_POLL)
        {
            return None;
        }
        self.polled_at = Some(now);
        self.changed(current_state())
    }

    fn changed(&mut self, current: (SlimeVrState, u32)) -> Option<FromSession> {
        if self.reported == Some(current) {
            return None;
        }
        self.reported = Some(current);
        let (state, trackers) = current;
        Some(FromSession::SlimeVr { state, trackers })
    }
}

/// The client's state and how many trackers apps get a pose for.
fn current_state() -> (SlimeVrState, u32) {
    if !ENABLED.load(Ordering::Acquire) {
        return (SlimeVrState::Off, 0);
    }
    let feeding = client();
    let Some(Feeding { client, .. }) = feeding.as_ref() else {
        return (SlimeVrState::Off, 0);
    };
    let trackers = TrackerRole::ALL
        .into_iter()
        .filter(|&role| client.pose(role).is_some())
        .map(|_| 1)
        .sum();
    (link_state(Some(&client.snapshot().status)), trackers)
}

/// The state kestrel-server shows for a client with `status`, or for no
/// client.
fn link_state(status: Option<&Status>) -> SlimeVrState {
    match status {
        None => SlimeVrState::Off,
        Some(Status::NoServer) => SlimeVrState::NoServer,
        Some(Status::UnsupportedServer { .. }) => SlimeVrState::UnsupportedServer,
        Some(Status::DriverOff { .. }) => SlimeVrState::DriverOff,
        Some(Status::DriverTaken { .. }) => SlimeVrState::DriverTaken,
        Some(Status::Connected { .. }) => SlimeVrState::Connected,
    }
}

fn client() -> MutexGuard<'static, Option<Feeding>> {
    CLIENT.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::PathBuf;

    use kestrel_solarxr::Server;

    use super::*;

    /// `XRT_DEVICE_NAME_LEN`, with the terminating NUL.
    const XRT_DEVICE_NAME_LEN: usize = 256;

    #[test]
    fn tracker_names_are_unique_trackers_that_fit_monado() {
        let names: HashSet<_> = TrackerRole::ALL.into_iter().map(tracker_name).collect();
        assert_eq!(names.len(), TrackerRole::ALL.len());
        for name in names {
            assert!(name.contains("Tracker"), "{name}");
            assert!(name.len() < XRT_DEVICE_NAME_LEN, "{name}");
        }
    }

    #[test]
    fn each_status_has_its_state() {
        let socket = PathBuf::from("/run/user/1000/SlimeVRRpc");
        assert_eq!(link_state(None), SlimeVrState::Off);
        assert_eq!(link_state(Some(&Status::NoServer)), SlimeVrState::NoServer);
        assert_eq!(
            link_state(Some(&Status::UnsupportedServer {
                socket: socket.clone()
            })),
            SlimeVrState::UnsupportedServer
        );
        assert_eq!(
            link_state(Some(&Status::DriverOff {
                socket: socket.clone()
            })),
            SlimeVrState::DriverOff
        );
        assert_eq!(
            link_state(Some(&Status::DriverTaken {
                socket: socket.clone()
            })),
            SlimeVrState::DriverTaken
        );
        for server in [Server::V21, Server::Rewrite] {
            assert_eq!(
                link_state(Some(&Status::Connected {
                    socket: socket.clone(),
                    server
                })),
                SlimeVrState::Connected
            );
        }
    }

    #[test]
    fn the_state_is_reported_first_and_then_on_change() {
        let mut report = StateReport::default();
        let message = |state, trackers| Some(FromSession::SlimeVr { state, trackers });
        assert_eq!(
            report.changed((SlimeVrState::NoServer, 0)),
            message(SlimeVrState::NoServer, 0)
        );
        assert_eq!(report.changed((SlimeVrState::NoServer, 0)), None);
        assert_eq!(
            report.changed((SlimeVrState::Connected, 0)),
            message(SlimeVrState::Connected, 0)
        );
        assert_eq!(
            report.changed((SlimeVrState::Connected, 5)),
            message(SlimeVrState::Connected, 5)
        );
    }

    #[test]
    fn the_state_is_checked_at_most_every_poll_interval() {
        let mut report = StateReport::default();
        let start = Instant::now();
        assert_eq!(
            report.due(start),
            Some(FromSession::SlimeVr {
                state: SlimeVrState::Off,
                trackers: 0
            })
        );
        report.reported = None;
        assert_eq!(report.due(start + STATE_POLL / 2), None);
        assert!(report.due(start + STATE_POLL).is_some());
    }

    #[test]
    fn a_device_without_new_poses_is_reported_untracked_once() {
        let sockets = tempfile::tempdir().expect("temp dir");
        let client = Client::start(Config::new(SocketDirs {
            slimevr_socket_dir: Some(sockets.path().to_owned()),
            ..SocketDirs::default()
        }))
        .expect("start");
        let mut feeding = Feeding::new(client);
        let start = Instant::now();
        let pose = solarxr_pose(kestrel_proto::Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.0, 1.6, 0.0],
        });
        feeding.feed(FedDevice::LeftController, Some(pose), start);
        feeding.feed(FedDevice::Head, Some(pose), start + STALE_AFTER / 2);

        feeding.expire(start + STALE_AFTER / 2);
        assert_eq!(
            feeding.fed_at,
            [Some(start + STALE_AFTER / 2), Some(start), None]
        );
        feeding.expire(start + STALE_AFTER);
        assert_eq!(feeding.fed_at, [Some(start + STALE_AFTER / 2), None, None]);
        feeding.expire(start + STALE_AFTER * 2);
        assert_eq!(feeding.fed_at, [None; 3]);
    }

    #[test]
    fn poses_keep_their_axes() {
        let pose = solarxr_pose(kestrel_proto::Pose {
            orientation: [0.1, 0.2, 0.3, 0.9],
            position: [1.0, 2.0, 3.0],
        });
        assert_eq!(
            pose.orientation,
            Quat {
                x: 0.1,
                y: 0.2,
                z: 0.3,
                w: 0.9
            }
        );
        assert_eq!(
            pose.position,
            Vec3 {
                x: 1.0,
                y: 2.0,
                z: 3.0
            }
        );
    }
}
