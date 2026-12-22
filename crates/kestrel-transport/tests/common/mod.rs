//! A server and a client on loopback, joined through impairing relays.

#![allow(dead_code, reason = "each test binary uses a different part")]

use std::fmt::Debug;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use kestrel_netsim::{TcpProxy, UdpProxy};
use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_proto::frame::{FrameFlags, FrameMetadata};
use kestrel_proto::{Fov, Pose, ViewSize};
use kestrel_transport::{
    Client, ClientConfig, ClientEvent, ClientKeys, ClientReceivers, Eye, ReceivedFrame, Server,
    ServerConfig, ServerEvent, ServerKeys, ServerSession,
};
use tempfile::TempDir;

/// Longest wait for anything a test expects.
pub const TIMEOUT: Duration = Duration::from_secs(15);

pub fn loopback() -> SocketAddr {
    SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)
}

pub fn server_capabilities() -> Capabilities {
    Capabilities {
        codecs: CodecSet::H264 | CodecSet::H265,
        fec: FecSet::REED_SOLOMON_GF16,
        tracking: TrackingSet::all(),
        audio: AudioSet::all(),
    }
}

pub fn settings() -> Settings {
    Settings {
        codec: Some(Codec::H265),
        view_size: Some(ViewSize {
            width: 2160,
            height: 2160,
        }),
        refresh_millihertz: Some(90_000),
        bitrate_bps: Some(100_000_000),
        bitrate_mode: Some(BitrateMode::Fixed),
        microphone: None,
        ..Default::default()
    }
}

pub fn metadata(display_time: i64, keyframe: bool) -> FrameMetadata {
    FrameMetadata {
        display_time,
        view_pose: Pose {
            orientation: [0.0, 0.0, 0.0, 1.0],
            position: [0.1, 1.6, -0.2],
        },
        fov: Fov {
            angle_left: -0.9,
            angle_right: 0.8,
            angle_up: 0.85,
            angle_down: -0.95,
        },
        flags: if keyframe {
            FrameFlags::KEYFRAME
        } else {
            FrameFlags::empty()
        },
        reference: None,
        foveation: None,
    }
}

/// Bytes that differ between frames, so a mixed-up frame shows.
pub fn bitstream(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i % 251).expect("below 251") ^ seed)
        .collect()
}

/// Waits for the first event `pick` accepts, skipping the others.
pub fn wait_for<E: Debug, T>(
    events: &Receiver<E>,
    what: &str,
    mut pick: impl FnMut(E) -> Option<T>,
) -> T {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(event) => {
                if let Some(picked) = pick(event) {
                    return picked;
                }
            }
            Err(RecvTimeoutError::Timeout) => panic!("timed out waiting for {what}"),
            Err(RecvTimeoutError::Disconnected) => panic!("channel closed waiting for {what}"),
        }
    }
}

pub fn wait_for_frame(
    frames: &Receiver<ReceivedFrame>,
    timeout: Duration,
) -> Option<ReceivedFrame> {
    frames.recv_timeout(timeout).ok()
}

pub fn frames(receivers: &ClientReceivers, eye: Eye) -> &Receiver<ReceivedFrame> {
    match eye {
        Eye::Left => &receivers.left,
        Eye::Right => &receivers.right,
    }
}

/// Key stores of a server and a client in temporary directories.
pub struct Keys {
    pub server: ServerKeys,
    pub client: ClientKeys,
    _dirs: [TempDir; 2],
}

impl Keys {
    /// Stores with nothing paired.
    pub fn unpaired() -> Self {
        let dirs = [
            tempfile::tempdir().expect("temporary directory"),
            tempfile::tempdir().expect("temporary directory"),
        ];
        Self {
            server: ServerKeys::open(dirs[0].path()).expect("server keys"),
            client: ClientKeys::open(dirs[1].path()).expect("client keys"),
            _dirs: dirs,
        }
    }

    /// The stores with the client paired with the server at `address`.
    pub fn paired_at(self, address: SocketAddr) -> Self {
        self.server
            .add_headset(self.client.public_key(), Some("test headset"))
            .expect("headset stored");
        self.trust_server_at(address);
        self
    }

    /// Makes the client trust the server under `address`.
    pub fn trust_server_at(&self, address: SocketAddr) {
        self.client
            .add_server(&address.to_string(), None, self.server.public_key())
            .expect("server stored");
    }
}

pub fn server_config(keys: &Keys) -> ServerConfig {
    let mut config = ServerConfig::new(loopback(), server_capabilities(), keys.server.clone());
    config.name = Some("test server".into());
    config
}

pub fn client_config(server: SocketAddr, keys: &Keys) -> ClientConfig {
    let mut config = ClientConfig::new(
        server,
        Capabilities {
            codecs: CodecSet::H265 | CodecSet::AV1,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::CONTROLLER_POSE | TrackingSet::CONTROLLER_INPUT,
            audio: AudioSet::OUTPUT,
        },
        ViewSize {
            width: 2160,
            height: 2160,
        },
        vec![72_000, 90_000, 120_000],
        keys.client.clone(),
    );
    config.udp_bind = loopback();
    config.device_name = Some("test headset".into());
    config.frame_deadline = Duration::from_millis(50);
    config
}

/// Accepts the session of a connecting client with [`settings`].
pub fn start_session(server: &Server, (client, receivers): (Client, ClientReceivers)) -> Session {
    let (session, events) = server
        .accept_timeout(TIMEOUT)
        .expect("server runs")
        .expect("client arrives in time")
        .accept(settings())
        .expect("session starts");
    wait_for(&receivers.events, "the session", |event| {
        matches!(event, ClientEvent::Connected { .. }).then_some(())
    });
    Session {
        client,
        receivers,
        server: session,
        events,
    }
}

/// A session over plain loopback, without relays.
pub fn direct_session() -> (Server, Session, Keys) {
    let keys = Keys::unpaired();
    let server = Server::bind(server_config(&keys)).expect("server binds");
    let keys = keys.paired_at(server.local_addr());
    let client = Client::connect(client_config(server.local_addr(), &keys)).expect("client starts");
    let session = start_session(&server, client);
    (server, session, keys)
}

/// A server reached through a TCP and a UDP relay, so tests can impair or
/// cut the link.
pub struct Link {
    pub server: Server,
    pub tcp: TcpProxy,
    pub udp: UdpProxy,
    pub keys: Keys,
}

impl Link {
    pub fn new(seed: u64, configure: impl FnOnce(&mut ServerConfig)) -> Self {
        let udp = UdpProxy::new(seed).expect("UDP relay binds");
        let keys = Keys::unpaired();
        let mut config = server_config(&keys);
        config.advertised_udp_port = Some(udp.client_side().port());
        configure(&mut config);
        let server = Server::bind(config).expect("server binds");
        udp.set_server(server.udp_addr());
        let tcp = TcpProxy::new(server.local_addr()).expect("TCP relay binds");
        let keys = keys.paired_at(tcp.addr());
        Self {
            server,
            tcp,
            udp,
            keys,
        }
    }

    pub fn client_config(&self) -> ClientConfig {
        let mut config = client_config(self.tcp.addr(), &self.keys);
        config.advertised_udp_port = Some(self.udp.server_side().port());
        config
    }

    pub fn connect(&self, config: ClientConfig) -> (Client, ClientReceivers) {
        let (client, receivers) = Client::connect(config).expect("client starts");
        self.udp.set_client(client.local_udp_addr());
        (client, receivers)
    }

    /// Connects a client and accepts its session with [`settings`].
    pub fn session(&self) -> Session {
        start_session(&self.server, self.connect(self.client_config()))
    }
}

pub struct Session {
    pub client: Client,
    pub receivers: ClientReceivers,
    pub server: ServerSession,
    pub events: Receiver<ServerEvent>,
}

impl Session {
    /// Sends a frame and returns it as the client received it.
    pub fn round_trip(
        &self,
        eye: Eye,
        metadata: &kestrel_proto::frame::FrameMetadata,
        bitstream: &[u8],
    ) -> ReceivedFrame {
        let index = self
            .server
            .send_frame(eye, metadata, bitstream)
            .expect("frame sent");
        let frame = wait_for_frame(frames(&self.receivers, eye), TIMEOUT)
            .unwrap_or_else(|| panic!("frame {index} of {eye:?} did not arrive"));
        assert_eq!(frame.frame_index, index);
        frame
    }
}
