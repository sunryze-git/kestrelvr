//! The client against a stand-in for the server rewrite.

use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

use tempfile::TempDir;

use super::{accept, config, override_dir, wait_for};
use crate::client::{Client, Config, Server, Status, Tracking};
use crate::frame::{FrameReader, RECEIVE_LIMIT, write_frame};
use crate::rewrite::server::{self, Request};
use crate::socket::RPC_SOCKET;
use crate::{BodyPart, FedDevice, Pose, Quat, TrackerRole, Vec3};

/// `BodyPart` values in the rewrite's schema.
const HIP: u8 = 7;
const LEFT_UPPER_LEG: u8 = 8;
const RIGHT_FOOT: u8 = 13;
const LEFT_HAND: u8 = 18;
const LEFT_BIG_TOE: u8 = 52;

/// The tracker ids the fake server gives the head and both controllers.
const TRACKER_IDS: [u16; 3] = [5, 9, 12];

/// A stand-in for the rewrite in a temporary socket directory, which serves
/// `SlimeVRRpc` alone.
struct FakeRewrite {
    rpc: UnixListener,
}

impl FakeRewrite {
    fn listen(dir: &Path) -> Self {
        Self {
            rpc: UnixListener::bind(dir.join(RPC_SOCKET)).expect("bind SlimeVRRpc"),
        }
    }

    /// Accepts a connection and sends what the rewrite sends every new one
    /// before the handshake offer.
    fn accept(&self) -> Connection {
        let mut connection = Connection {
            frames: FrameReader::new(accept(&self.rpc), RECEIVE_LIMIT),
        };
        connection.send(&server::rpc(
            None,
            server::RESETS_SETTINGS_RESPONSE,
            crate::flatbuf::TableValue::new(),
        ));
        connection
    }
}

struct Connection {
    frames: FrameReader<UnixStream>,
}

impl Connection {
    fn send(&mut self, bundle: &[u8]) {
        let mut stream = self.frames.get_ref();
        write_frame(&mut stream, bundle, RECEIVE_LIMIT).expect("send bundle");
    }

    fn request(&mut self) -> Request {
        let frame = self
            .frames
            .read_frame()
            .expect("read request")
            .expect("a request");
        let mut requests = server::decode_requests(frame).expect("valid request");
        assert_eq!(requests.len(), 1, "one request per bundle: {requests:?}");
        requests.remove(0)
    }

    /// Reads the handshake that answers an offer, and the bone routing
    /// request that comes with it, and returns their `tx_id`s. A client that
    /// asked for the driver setting before the offer arrived does not wait
    /// for the answer.
    fn handshake_request(&mut self) -> (u32, u32) {
        let mut request = self.request();
        if matches!(request, Request::DriverSettings { .. }) {
            request = self.request();
        }
        let Request::Handshake {
            tx_id: Some(handshake),
            driver_name,
            bone_mask,
        } = request
        else {
            panic!("a handshake with a tx_id: {request:?}");
        };
        assert_eq!(driver_name, "KestrelVR");
        assert_eq!(
            bone_mask,
            [0, 3, 5],
            "body_part, orientation, tail_position"
        );
        let Request::BoneRoutingSettings {
            tx_id: Some(routing),
        } = self.request()
        else {
            panic!("a bone routing request with a tx_id");
        };
        (handshake, routing)
    }

    /// Offers a handshake, routes `to_driver` to the driver and accepts.
    fn handshake(&mut self, to_driver: &[u8]) {
        self.send(&server::handshake_available());
        let (handshake, routing) = self.handshake_request();
        self.route(Some(routing), to_driver);
        self.send(&server::handshake_response(
            Some(handshake),
            server::ACCEPTED,
        ));
    }

    /// Sends routes with `to_driver` going to the driver and `VRC_OSC`, and
    /// every other bone the driver takes going to `VRC_OSC` alone.
    fn route(&mut self, reply_to: Option<u32>, to_driver: &[u8]) {
        let both: &[u8] = &[server::DRIVER, server::VRC_OSC];
        let osc: &[u8] = &[server::VRC_OSC];
        let routes: Vec<(u8, &[u8])> = [HIP, LEFT_UPPER_LEG, RIGHT_FOOT, LEFT_HAND, LEFT_BIG_TOE]
            .into_iter()
            .map(|bone| (bone, if to_driver.contains(&bone) { both } else { osc }))
            .collect();
        self.send(&server::bone_routing_settings_response(reply_to, &routes));
    }

    /// Reads the three `AddTrackerRequest`s and returns their `tx_id`s.
    fn add_tracker_requests(&mut self) -> [u32; 3] {
        let mut requests = [0; 3];
        for ((device, body_part), request) in FedDevice::ALL
            .into_iter()
            .zip([1, 18, 19])
            .zip(&mut requests)
        {
            let Request::AddTracker {
                tx_id: Some(tx_id),
                hardware_identifier,
                display_name,
                manufacturer,
                body_part: got,
            } = self.request()
            else {
                panic!("an AddTrackerRequest with a tx_id");
            };
            assert_eq!(hardware_identifier, device.serial());
            assert_eq!(display_name.as_deref(), Some(device.serial()));
            assert_eq!(manufacturer.as_deref(), Some("KestrelVR"));
            assert_eq!(got, body_part);
            *request = tx_id;
        }
        requests
    }

    /// Answers the three `AddTrackerRequest`s, the first controller's as a
    /// tracker the server already has, and reads the status the client
    /// then sends for each.
    fn add_trackers(&mut self) {
        let requests = self.add_tracker_requests();
        for (i, tx_id) in requests.into_iter().enumerate() {
            let status = if i == 1 {
                server::ADD_TRACKER_ALREADY_EXISTS
            } else {
                server::ADD_TRACKER_CREATED
            };
            self.send(&server::add_tracker_response(
                Some(tx_id),
                status,
                TRACKER_IDS[i],
            ));
        }
        for tracker_id in TRACKER_IDS {
            assert_eq!(
                self.request(),
                Request::TrackerStatus {
                    tracker_id,
                    status: 1
                },
                "an untracked device is DISCONNECTED"
            );
        }
    }

    /// Returns once the client has acted on every pose fed before the call.
    /// The client reads at most one frame per pass of its loop and sends
    /// what was fed at the end of each pass, so a second frame it has read
    /// means the pass that read the first one has ended.
    fn settle(&mut self, client: &Client) {
        for _ in 0..2 {
            let before = client.snapshot().updated_at;
            self.send(&server::skeleton_update(&[]));
            wait_for(client, "a skeleton update", |s| s.updated_at != before);
        }
    }
}

fn rewrite_config(dir: &Path) -> Config {
    Config {
        handshake_wait: Duration::from_millis(100),
        reply_wait: Duration::from_millis(200),
        ..config(override_dir(dir))
    }
}

fn pose(y: f32) -> Pose {
    Pose {
        orientation: Quat {
            x: 0.0,
            y: 0.5,
            z: 0.0,
            w: 0.75,
        },
        position: Vec3 { x: 0.25, y, z: 0.0 },
    }
}

fn connected(dir: &Path) -> Status {
    Status::Connected {
        socket: dir.join(RPC_SOCKET),
        server: Server::Rewrite,
    }
}

#[test]
fn gives_poses_of_the_bones_routed_to_the_driver() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake(&[HIP, LEFT_UPPER_LEG, LEFT_BIG_TOE]);
    connection.add_trackers();
    assert_eq!(client.snapshot().status, connected(dir.path()));

    connection.send(&server::skeleton_update(&[
        (HIP, pose(0.9)),
        (LEFT_UPPER_LEG, pose(0.5)),
        (LEFT_HAND, pose(0.8)),
        (RIGHT_FOOT, pose(0.1)),
        (LEFT_BIG_TOE, pose(0.0)),
    ]));
    let snapshot = wait_for(&client, "the skeleton", |s| s.updated_at.is_some());
    let Tracking::Rewrite { skeleton, routed } = snapshot.tracking else {
        panic!("the rewrite's tracking: {snapshot:?}");
    };
    assert_eq!(
        skeleton.iter().map(|(part, _)| part).collect::<Vec<_>>(),
        [
            BodyPart::Hip,
            BodyPart::LeftUpperLeg,
            BodyPart::RightFoot,
            BodyPart::LeftHand,
        ]
    );
    assert_eq!(
        routed.expect("routes").into_iter().collect::<Vec<_>>(),
        [BodyPart::Hip, BodyPart::LeftUpperLeg]
    );
    assert_eq!(client.pose(TrackerRole::Waist), Some(pose(0.9)));
    assert_eq!(client.pose(TrackerRole::LeftKnee), Some(pose(0.5)));
    assert_eq!(client.pose(TrackerRole::LeftHand), None, "not routed");
    assert_eq!(client.pose(TrackerRole::RightFoot), None, "not routed");
    assert_eq!(client.pose(TrackerRole::Chest), None, "no bone");

    connection.route(None, &[LEFT_UPPER_LEG]);
    wait_for(&client, "the waist routed away", |_| {
        client.pose(TrackerRole::Waist).is_none()
    });
    assert_eq!(client.pose(TrackerRole::LeftKnee), Some(pose(0.5)));
}

#[test]
fn feeds_poses_to_the_trackers_it_added() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake(&[]);
    connection.add_trackers();

    let [head, _, right] = TRACKER_IDS;
    client.feed(FedDevice::Head, Some(pose(1.7)));
    assert_eq!(
        connection.request(),
        Request::TrackerPosition {
            tracker_id: head,
            rotation: Some(pose(1.7).orientation),
            position: Some(pose(1.7).position),
            velocities: false,
        }
    );
    assert_eq!(
        connection.request(),
        Request::TrackerStatus {
            tracker_id: head,
            status: 2
        }
    );

    client.feed(FedDevice::RightController, Some(pose(1.0)));
    assert!(matches!(
        connection.request(),
        Request::TrackerPosition { tracker_id, .. } if tracker_id == right
    ));
    assert_eq!(
        connection.request(),
        Request::TrackerStatus {
            tracker_id: right,
            status: 2
        }
    );
    client.feed(FedDevice::RightController, None);
    assert_eq!(
        connection.request(),
        Request::TrackerStatus {
            tracker_id: right,
            status: 1
        }
    );
    client.feed(FedDevice::RightController, None);
    connection.settle(&client);
    client.feed(FedDevice::RightController, Some(pose(1.1)));
    assert!(
        matches!(
            connection.request(),
            Request::TrackerPosition { tracker_id, .. } if tracker_id == right
        ),
        "an untracked device's status goes once"
    );
}

#[test]
fn matches_tracker_ids_to_their_requests() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake(&[]);
    let [head, left, right] = connection.add_tracker_requests();
    connection.send(&server::add_tracker_response(
        Some(right),
        server::ADD_TRACKER_CREATED,
        21,
    ));
    connection.send(&server::add_tracker_response(
        Some(left),
        server::ADD_TRACKER_ERROR,
        0,
    ));
    connection.send(&server::add_tracker_response(
        Some(head),
        server::ADD_TRACKER_CREATED,
        20,
    ));
    for tracker_id in [21, 20] {
        assert_eq!(
            connection.request(),
            Request::TrackerStatus {
                tracker_id,
                status: 1
            }
        );
    }

    client.feed(FedDevice::LeftController, Some(pose(1.0)));
    client.feed(FedDevice::Head, Some(pose(1.7)));
    assert!(
        matches!(
            connection.request(),
            Request::TrackerPosition { tracker_id: 20, .. }
        ),
        "the head's tracker, and nothing for the refused controller"
    );
    assert_eq!(
        connection.request(),
        Request::TrackerStatus {
            tracker_id: 20,
            status: 2
        }
    );
    client.feed(FedDevice::RightController, Some(pose(1.1)));
    assert!(matches!(
        connection.request(),
        Request::TrackerPosition { tracker_id: 21, .. }
    ));
}

#[test]
fn turning_the_driver_setting_off_and_on_shakes_hands_again() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake(&[HIP]);
    connection.add_trackers();
    connection.send(&server::skeleton_update(&[(HIP, pose(0.9))]));
    wait_for(&client, "the waist", |_| {
        client.pose(TrackerRole::Waist).is_some()
    });

    connection.send(&server::handshake_response(None, server::REJECTED_DISABLED));
    let snapshot = wait_for(&client, "the driver setting off", |s| {
        matches!(s.status, Status::DriverOff { .. })
    });
    assert!(
        matches!(snapshot.tracking, Tracking::Rewrite { skeleton, .. } if skeleton.iter().next().is_none())
    );
    assert_eq!(client.pose(TrackerRole::Waist), None);

    connection.handshake(&[HIP]);
    connection.add_trackers();
    assert_eq!(client.snapshot().status, connected(dir.path()));
}

#[test]
fn reports_the_driver_setting_off_and_stays_connected() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(rewrite_config(dir.path())).expect("start");
    let mut connection = server.accept();
    let Request::DriverSettings { tx_id: Some(tx_id) } = connection.request() else {
        panic!("a DriverSettingsRequest with a tx_id");
    };
    connection.send(&server::driver_settings_response(Some(tx_id), false));
    wait_for(&client, "the driver setting off", |s| {
        s.status
            == Status::DriverOff {
                socket: dir.path().join(RPC_SOCKET),
            }
    });

    connection.handshake(&[]);
    connection.add_trackers();
    assert_eq!(client.snapshot().status, connected(dir.path()));
}

#[test]
fn takes_an_offer_that_comes_after_the_setting_is_on() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(rewrite_config(dir.path())).expect("start");
    let mut connection = server.accept();
    let Request::DriverSettings { tx_id } = connection.request() else {
        panic!("a DriverSettingsRequest");
    };
    connection.send(&server::driver_settings_response(tx_id, true));
    connection.handshake(&[]);
    connection.add_trackers();
    assert_eq!(client.snapshot().status, connected(dir.path()));
}

#[test]
fn reports_a_server_it_cannot_read_as_unsupported() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(rewrite_config(dir.path())).expect("start");
    let unsupported = Status::UnsupportedServer {
        socket: dir.path().join(RPC_SOCKET),
    };

    let mut enabled = server.accept();
    let Request::DriverSettings { tx_id } = enabled.request() else {
        panic!("a DriverSettingsRequest");
    };
    enabled.send(&server::driver_settings_response(tx_id, true));
    wait_for(&client, "the setting on without an offer", |s| {
        s.status == unsupported
    });

    let mut connection = server.accept();
    connection.handshake(&[]);
    connection.add_trackers();
    assert_eq!(client.snapshot().status, connected(dir.path()));
    drop(connection);

    let mut silent = server.accept();
    assert!(matches!(silent.request(), Request::DriverSettings { .. }));
    wait_for(&client, "no answer", |s| s.status == unsupported);
}

#[test]
fn shakes_hands_again_while_another_driver_has_its_name() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.send(&server::handshake_available());
    let (handshake, routing) = connection.handshake_request();
    connection.route(Some(routing), &[]);
    connection.send(&server::handshake_response(
        Some(handshake),
        server::REJECTED_DUPLICATE,
    ));
    wait_for(&client, "the name taken", |s| {
        s.status
            == Status::DriverTaken {
                socket: dir.path().join(RPC_SOCKET),
            }
    });

    let Request::Handshake {
        tx_id: Some(again), ..
    } = connection.request()
    else {
        panic!("another handshake");
    };
    connection.send(&server::handshake_response(Some(again), server::ACCEPTED));
    connection.add_trackers();
    assert_eq!(client.snapshot().status, connected(dir.path()));
}

#[test]
fn reconnects_after_the_server_drops_the_connection() {
    let dir = TempDir::new().expect("temp dir");
    let server = FakeRewrite::listen(dir.path());
    let client = Client::start(config(override_dir(dir.path()))).expect("start");
    let mut connection = server.accept();
    connection.handshake(&[HIP]);
    connection.add_trackers();
    connection.send(&server::skeleton_update(&[(HIP, pose(0.9))]));
    wait_for(&client, "the waist", |_| {
        client.pose(TrackerRole::Waist).is_some()
    });

    drop(connection);
    let mut connection = server.accept();
    assert_eq!(client.pose(TrackerRole::Waist), None);
    connection.handshake(&[HIP]);
    connection.add_trackers();
    connection.send(&server::skeleton_update(&[(HIP, pose(1.0))]));
    wait_for(&client, "the waist after reconnecting", |_| {
        client.pose(TrackerRole::Waist) == Some(pose(1.0))
    });
}

#[test]
fn startup_waits_for_handshake_and_registers_only_routed_bones() {
    let dir = TempDir::new().unwrap();
    let server = FakeRewrite::listen(dir.path());
    let config = config(override_dir(dir.path()));
    let start =
        std::thread::spawn(move || Client::start_with_roles(config, super::PATIENCE).unwrap());
    let mut connection = server.accept();
    connection.handshake(&[HIP, LEFT_UPPER_LEG, LEFT_BIG_TOE]);
    connection.add_trackers();
    let (client, roles) = start.join().unwrap();
    assert_eq!(roles, [TrackerRole::Waist, TrackerRole::LeftKnee]);
    assert_eq!(client.pose(TrackerRole::Waist), None);
}
