//! Pairs the `kestrel-client` binary with a transport server: the client
//! prints its code, the test types it on the "PC", and both sides store the
//! other's key. No GPU is needed, since the test ends before streaming.

use std::io::{BufRead, BufReader};
use std::net::{Ipv4Addr, SocketAddr};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use kestrel_proto::control::{AudioSet, Capabilities, CodecSet, FecSet, TrackingSet};
use kestrel_transport::{ClientKeys, Server, ServerConfig, ServerKeys};

const TIMEOUT: Duration = Duration::from_secs(30);

/// Kills the client when the test ends, also on a panic.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn client(address: &str, config_dir: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kestrel-client"));
    command
        .env("KESTREL_CONFIG_DIR", config_dir)
        .args([address, "--headless", "--no-audio"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[test]
fn the_client_prints_its_code_and_stores_the_server_key() {
    let dirs = [
        tempfile::tempdir().expect("temporary directory"),
        tempfile::tempdir().expect("temporary directory"),
    ];
    let server_keys = ServerKeys::open(dirs[0].path()).expect("server keys");
    let mut config = ServerConfig::new(
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0),
        Capabilities {
            codecs: CodecSet::H265,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::empty(),
            audio: AudioSet::empty(),
        },
        server_keys.clone(),
    );
    config.name = Some("test PC".into());
    let server = Server::bind(config).expect("server binds");
    let requests = server.accept_pairing();
    let address = server.local_addr().to_string();

    let unpaired = client(&address, dirs[1].path())
        .output()
        .expect("the client runs");
    assert!(!unpaired.status.success());
    let stderr = String::from_utf8_lossy(&unpaired.stderr);
    assert!(
        stderr.contains(&format!("run `kestrel-client --pair {address}`")),
        "{stderr}"
    );

    let mut running = Running(
        client(&address, dirs[1].path())
            .arg("--pair")
            .spawn()
            .expect("the client starts"),
    );
    let mut stdout = BufReader::new(running.0.stdout.take().expect("stdout"));
    let mut line = String::new();
    stdout.read_line(&mut line).expect("the client prints");
    let code = line
        .strip_prefix("Pairing code: ")
        .and_then(|rest| rest.strip_suffix(". Enter it on the PC.\n"))
        .unwrap_or_else(|| panic!("unexpected output {line:?}"));
    let request = requests.recv_timeout(TIMEOUT).expect("a pairing request");
    assert_eq!(request.device_name(), Some("Desktop client"));
    request
        .enter_code(code.parse().expect("six digits"))
        .expect("pairing succeeds");

    let client_keys = ClientKeys::open(dirs[1].path()).expect("client keys");
    assert_eq!(
        client_keys.server_key(&address).expect("readable"),
        Some(server_keys.public_key())
    );
    assert_eq!(
        server_keys.headsets().expect("readable")[0].public_key,
        client_keys.public_key()
    );
    assert!(
        server
            .accept_timeout(TIMEOUT)
            .expect("server runs")
            .is_some()
    );
}
