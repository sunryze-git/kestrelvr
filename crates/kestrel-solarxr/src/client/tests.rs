use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::{Duration, Instant};

use tempfile::TempDir;

use super::{Client, Config, Server, Snapshot, Status, Tracking};
use crate::feeder::server::Received;
use crate::frame::{FrameReader, RECEIVE_LIMIT, write_frame};
use crate::socket::{INPUT_SOCKET, RPC_SOCKET, SocketDirs};
use crate::v21::server::{Requests, data_feed_update, decode_requests, settings_response};
use crate::v21::{TrackerInfo, TrackerUpdate};
use crate::{BodyPart, FedDevice, Pose, Quat, SteamVrTrackers, Tracker, TrackerRole, Vec3};

mod rewrite;

const PATIENCE: Duration = Duration::from_secs(5);

/// A stand-in for server 21 in a temporary socket directory.
struct FakeServer21 {
    rpc: UnixListener,
    input: Option<UnixListener>,
}

impl FakeServer21 {
    fn listen(dir: &Path) -> Self {
        Self {
            rpc: UnixListener::bind(dir.join(RPC_SOCKET)).expect("bind SlimeVRRpc"),
            input: Some(UnixListener::bind(dir.join(INPUT_SOCKET)).expect("bind SlimeVRInput")),
        }
    }

    fn accept(&self) -> Connection {
        let rpc = accept(&self.rpc);
        let input = accept(self.input.as_ref().expect("server 21 has SlimeVRInput"));
        Connection {
            rpc: FrameReader::new(rpc, RECEIVE_LIMIT),
            input: FrameReader::new(input, RECEIVE_LIMIT),
        }
    }
}

fn accept(listener: &UnixListener) -> UnixStream {
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let deadline = Instant::now() + PATIENCE;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).expect("blocking stream");
                stream
                    .set_read_timeout(Some(PATIENCE))
                    .expect("read timeout");
                return stream;
            }
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            Err(error) => panic!("no client connected: {error}"),
        }
    }
}

struct Connection {
    rpc: FrameReader<UnixStream>,
    input: FrameReader<UnixStream>,
}

impl Connection {
    fn requests(&mut self) -> Requests {
        let frame = self
            .rpc
            .read_frame()
            .expect("read request")
            .expect("a request");
        decode_requests(frame).expect("valid request")
    }

    fn send(&mut self, bundle: &[u8]) {
        let mut stream = self.rpc.get_ref();
        write_frame(&mut stream, bundle, RECEIVE_LIMIT).expect("send bundle");
    }

    fn received(&mut self) -> Received {
        let frame = self
            .input
            .read_frame()
            .expect("read input")
            .expect("an input message");
        crate::feeder::server::decode(frame)
    }

    /// Reads the requests and announcements a client sends on connecting.
    fn handshake(&mut self) {
        assert_eq!(
            self.requests(),
            Requests {
                started: vec![(1, true)],
                ..Requests::default()
            }
        );
        assert_eq!(
            self.requests(),
            Requests {
                polled_info: true,
                settings: true,
                ..Requests::default()
            }
        );
        for (id, role) in [(0, 19), (1, 13), (2, 14)] {
            assert!(matches!(
                self.received(),
                Received::TrackerAdded { id: got, role: got_role, .. } if got == id && got_role == role
            ));
        }
    }
}

fn config(dirs: SocketDirs) -> Config {
    Config {
        retry_interval: Duration::from_millis(10),
        info_interval: Duration::from_secs(3600),
        ..Config::new(dirs)
    }
}

fn override_dir(dir: &Path) -> SocketDirs {
    SocketDirs {
        slimevr_socket_dir: Some(dir.to_owned()),
        ..SocketDirs::default()
    }
}

fn wait_for(client: &Client, what: &str, done: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let snapshot = client.snapshot();
        if done(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {snapshot:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Server 21's computed trackers, ordered by id.
fn trackers(snapshot: &Snapshot) -> Vec<Tracker> {
    match &snapshot.tracking {
        Tracking::Server21 { trackers, .. } => trackers.values().cloned().collect(),
        _ => Vec::new(),
    }
}

fn toggles(snapshot: &Snapshot) -> Option<SteamVrTrackers> {
    match &snapshot.tracking {
        Tracking::Server21 {
            steam_vr_trackers, ..
        } => *steam_vr_trackers,
        _ => None,
    }
}

fn knee(rotation_w: f32) -> TrackerUpdate {
    TrackerUpdate {
        id: 4,
        info: None,
        rotation: Some(Quat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: rotation_w,
        }),
        position: Some(Vec3 {
            x: 0.1,
            y: 0.5,
            z: 0.0,
        }),
        angular_velocity: None,
    }
}

fn info(tracker: u8, body_part: BodyPart, name: &str) -> TrackerUpdate {
    TrackerUpdate {
        id: tracker,
        info: Some(TrackerInfo {
            body_part: Some(body_part),
            name: name.into(),
        }),
        rotation: None,
        position: None,
        angular_velocity: None,
    }
}

#[test]
fn reports_no_server_without_sockets() {
    let dir = TempDir::new().expect("temp dir");
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(client.snapshot().status, Status::NoServer);
}

#[test]
fn ignores_socket_file_left_by_crashed_server() {
    let dir = TempDir::new().expect("temp dir");
    drop(FakeServer21::listen(dir.path()));
    assert!(dir.path().join(RPC_SOCKET).exists());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(client.snapshot().status, Status::NoServer);
}

#[test]
fn finds_server_in_later_directory() {
    let runtime = TempDir::new().expect("temp dir");
    let data_home = TempDir::new().expect("temp dir");
    let sockets = data_home.path().join("dev.slimevr.SlimeVR");
    std::fs::create_dir(&sockets).expect("socket dir");
    let server = FakeServer21::listen(&sockets);
    let dirs = SocketDirs {
        xdg_runtime_dir: Some(runtime.path().to_owned()),
        xdg_data_home: Some(data_home.path().to_owned()),
        ..SocketDirs::default()
    };
    let client = Client::start(config(dirs)).expect("start");
    server.accept().handshake();
    wait_for(&client, "the connection", |s| {
        s.status
            == Status::Connected {
                socket: sockets.join(RPC_SOCKET),
                server: Server::V21,
            }
    });
}

#[test]
fn reads_trackers_bones_and_toggles() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeServer21::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake();

    let toggles = SteamVrTrackers {
        waist: true,
        left_knee: true,
        ..SteamVrTrackers::default()
    };
    connection.send(&settings_response(toggles));
    connection.send(&data_feed_update(
        &[info(4, BodyPart::LeftUpperLeg, "Computed left knee")],
        &[],
    ));
    let bone = crate::Bone {
        body_part: BodyPart::Hip,
        rotation: Quat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        length: 0.2,
        head_position: Vec3 {
            x: 0.0,
            y: 1.0,
            z: 0.0,
        },
    };
    connection.send(&data_feed_update(&[knee(1.0)], &[bone]));

    let snapshot = wait_for(&client, "the knee's pose", |s| {
        trackers(s).first().is_some_and(|t| t.orientation.is_some())
    });
    let Tracking::Server21 {
        bones,
        steam_vr_trackers,
        ..
    } = &snapshot.tracking
    else {
        panic!("server 21's tracking: {snapshot:?}");
    };
    assert_eq!(*steam_vr_trackers, Some(toggles));
    assert_eq!(*bones, [bone]);
    assert!(snapshot.updated_at.is_some());
    let [tracker] = &trackers(&snapshot)[..] else {
        panic!("one tracker: {snapshot:?}");
    };
    assert_eq!(tracker.name, "Computed left knee");
    assert_eq!(tracker.body_part, Some(BodyPart::LeftUpperLeg));
    assert_eq!(tracker.orientation, knee(1.0).rotation);
    assert_eq!(tracker.position, knee(1.0).position);
}

#[test]
fn gives_poses_by_role_while_its_toggle_is_on() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeServer21::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake();

    let mut hip = knee(0.5);
    hip.id = 3;
    connection.send(&data_feed_update(
        &[
            info(3, BodyPart::Hip, "Computed hip"),
            info(4, BodyPart::LeftUpperLeg, "Computed left knee"),
        ],
        &[],
    ));
    connection.send(&data_feed_update(&[hip, knee(1.0)], &[]));
    wait_for(&client, "both poses", |s| {
        let trackers = trackers(s);
        trackers.len() == 2 && trackers.iter().all(|t| t.orientation.is_some())
    });
    assert_eq!(
        client.pose(TrackerRole::LeftKnee),
        None,
        "before the settings"
    );

    let knee_only = SteamVrTrackers {
        left_knee: true,
        ..SteamVrTrackers::default()
    };
    connection.send(&settings_response(knee_only));
    wait_for(&client, "the toggles", |s| toggles(s) == Some(knee_only));
    let expected = Pose {
        orientation: knee(1.0).rotation.expect("rotation"),
        position: knee(1.0).position.expect("position"),
    };
    assert_eq!(client.pose(TrackerRole::LeftKnee), Some(expected));
    assert_eq!(client.pose(TrackerRole::Waist), None, "toggle off");
    assert_eq!(client.pose(TrackerRole::RightKnee), None, "no tracker");

    connection.send(&settings_response(SteamVrTrackers::default()));
    wait_for(&client, "the knee turned off", |s| {
        toggles(s) == Some(SteamVrTrackers::default())
    });
    assert_eq!(client.pose(TrackerRole::LeftKnee), None);
}

#[test]
fn picks_up_trackers_added_later() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeServer21::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake();

    connection.send(&data_feed_update(&[knee(1.0)], &[]));
    wait_for(&client, "one tracker", |s| trackers(s).len() == 1);
    let mut foot = knee(0.5);
    foot.id = 6;
    connection.send(&data_feed_update(&[knee(0.5), foot], &[]));
    let snapshot = wait_for(&client, "two trackers", |s| trackers(s).len() == 2);
    assert_eq!(trackers(&snapshot)[0].orientation, knee(0.5).rotation);
}

#[test]
fn asks_again_for_info_and_settings() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeServer21::listen(dir.path());
    let client = Client::start(Config {
        info_interval: Duration::from_millis(20),
        ..config(override_dir(dir.path()))
    })
    .expect("start");
    let mut connection = server.accept();
    connection.handshake();
    let requests = connection.requests();
    assert!(requests.polled_info && requests.settings);
    drop(client);
}

#[test]
fn feeds_new_poses_and_tracking_status() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeServer21::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake();

    let pose = Pose {
        orientation: Quat {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            w: 1.0,
        },
        position: Vec3 {
            x: 0.0,
            y: 1.7,
            z: 0.0,
        },
    };
    client.feed(FedDevice::Head, Some(pose));
    assert_eq!(
        connection.received(),
        Received::Position {
            id: 0,
            position: pose.position,
            orientation: pose.orientation,
        }
    );
    assert_eq!(connection.received(), Received::Status { id: 0, status: 1 });

    client.feed(FedDevice::RightController, None);
    assert_eq!(connection.received(), Received::Status { id: 2, status: 0 });

    client.feed(FedDevice::Head, Some(pose));
    assert!(matches!(
        connection.received(),
        Received::Position { id: 0, .. }
    ));
}

#[test]
fn reconnects_after_server_restart() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeServer21::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake();
    connection.send(&data_feed_update(&[knee(1.0)], &[]));
    wait_for(&client, "the first tracker", |s| trackers(s).len() == 1);

    drop(connection);
    drop(server);
    for name in [RPC_SOCKET, INPUT_SOCKET] {
        std::fs::remove_file(dir.path().join(name)).expect("remove socket");
    }
    wait_for(&client, "the disconnect", |s| {
        s.status == Status::NoServer && s.tracking == Tracking::None
    });

    let server = FakeServer21::listen(dir.path());
    let mut connection = server.accept();
    connection.handshake();
    connection.send(&data_feed_update(&[knee(0.5)], &[]));
    let snapshot = wait_for(&client, "the tracker after reconnecting", |s| {
        trackers(s).len() == 1
    });
    assert_eq!(trackers(&snapshot)[0].orientation, knee(0.5).rotation);
}

#[test]
fn drop_stops_thread_while_connected() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeServer21::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake();
    let started = Instant::now();
    drop(client);
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn startup_uses_only_enabled_computed_trackers_without_waiting_for_poses() {
    let dir = TempDir::new().unwrap();
    let server = FakeServer21::listen(dir.path());
    let config = config(override_dir(dir.path()));
    let start = std::thread::spawn(move || {
        Client::start_with_roles(config, Duration::from_millis(500)).unwrap()
    });
    let mut connection = server.accept();
    connection.handshake();
    connection.send(&settings_response(SteamVrTrackers {
        waist: true,
        left_foot: true,
        ..SteamVrTrackers::default()
    }));
    connection.send(&data_feed_update(
        &[
            info(3, BodyPart::Hip, "Hip"),
            info(4, BodyPart::LeftUpperLeg, "Left knee"),
        ],
        &[],
    ));
    let (client, roles) = start.join().unwrap();
    assert_eq!(roles, [TrackerRole::Waist]);
    assert_eq!(client.pose(TrackerRole::Waist), None);
}

#[test]
fn empty_startup_search_keeps_watching_for_late_trackers() {
    let dir = TempDir::new().unwrap();
    let (client, roles) =
        Client::start_with_roles(config(override_dir(dir.path())), PATIENCE).unwrap();
    assert_eq!(roles, []);
    let server = FakeServer21::listen(dir.path());
    let mut connection = server.accept();
    connection.handshake();
    connection.send(&data_feed_update(&[info(3, BodyPart::Hip, "Hip")], &[]));
    connection.send(&settings_response(SteamVrTrackers {
        waist: true,
        ..Default::default()
    }));
    wait_for(&client, "late waist", |s| {
        s.tracking.roles() == Some(vec![TrackerRole::Waist])
    });
    assert_eq!(roles, []);
}

#[test]
fn a_silent_server_does_not_block_device_creation() {
    let dir = TempDir::new().unwrap();
    let _server = FakeServer21::listen(dir.path());
    let start = Instant::now();
    let (_client, roles) =
        Client::start_with_roles(config(override_dir(dir.path())), Duration::from_millis(50))
            .unwrap();
    assert_eq!(roles, []);
    assert!(start.elapsed() < PATIENCE);
}

#[test]
fn startup_collects_enabled_roles_across_separate_info_updates() {
    let dir = TempDir::new().unwrap();
    let server = FakeServer21::listen(dir.path());
    let config = config(override_dir(dir.path()));
    let start = std::thread::spawn(move || Client::start_with_roles(config, PATIENCE).unwrap());
    let mut connection = server.accept();
    connection.handshake();
    connection.send(&settings_response(SteamVrTrackers {
        waist: true,
        left_knee: true,
        ..SteamVrTrackers::default()
    }));
    connection.send(&data_feed_update(&[info(3, BodyPart::Hip, "Hip")], &[]));
    connection.send(&data_feed_update(
        &[info(4, BodyPart::LeftUpperLeg, "Knee")],
        &[],
    ));
    let (_client, roles) = start.join().unwrap();
    assert_eq!(roles, [TrackerRole::Waist, TrackerRole::LeftKnee]);
}
