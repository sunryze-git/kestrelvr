//! Pairs the desktop client with `kestrel-server` through `kestrel pair` on
//! loopback, then lists, inspects and revokes it with the CLI. Every program
//! runs as its own process on a private bus. The daemon's session program is
//! this test binary in the role of [`stand_in_session`], which pairs and
//! accepts the headset like kestrel-session but streams nothing, so no GPU
//! or Monado build is needed.
//!
//! `kestrel-server` and `kestrel-client` must be built next to `kestrel`, as
//! `cargo nextest run --workspace` and `cargo build --workspace` do.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kestrel_proto::ViewSize;
use kestrel_proto::control::{
    AudioSet, BitrateMode, Capabilities, Codec, CodecSet, FecSet, Settings, TrackingSet,
};
use kestrel_session_link::{FromSession, Headset, SessionLink, StreamSettings, Telemetry};
use kestrel_transport::{ClientKeys, Server, ServerConfig, ServerEvent, ServerKeys, keys};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(30);

/// Set in the environment of the stand-in session.
const STAND_IN: &str = "KESTREL_TEST_STAND_IN";

/// Not a test of its own: `kestrel-server` runs this test binary filtered to
/// this function as its session program, with [`STAND_IN`] set.
#[test]
fn stand_in_session() {
    if std::env::var_os(STAND_IN).is_none() {
        return;
    }
    let (listener, link) = SessionLink::from_env()
        .expect("usable descriptors")
        .expect("started by kestrel-server");
    let keys = ServerKeys::open(&keys::default_dir().expect("key directory")).expect("keys");
    let mut config = ServerConfig::new(
        listener.local_addr().expect("listener address"),
        Capabilities {
            codecs: CodecSet::H265,
            fec: FecSet::REED_SOLOMON_GF16,
            tracking: TrackingSet::empty(),
            audio: AudioSet::empty(),
        },
        keys,
    );
    config.name = std::env::var("KESTREL_NAME").ok();
    let server = Arc::new(Mutex::new(
        Server::from_listener(listener, config).expect("server starts"),
    ));
    link.serve_pairing(Arc::clone(&server))
        .expect("pairing thread");
    loop {
        link.report(&FromSession::Waiting);
        stand_in_stream(&server, &link);
    }
}

/// Accepts one headset and serves it until it closes or the daemon
/// disconnects it.
fn stand_in_stream(server: &Mutex<Server>, link: &SessionLink) {
    // The daemon that started this process may be killed without stopping it.
    let deadline = Instant::now() + Duration::from_secs(30);
    let incoming = loop {
        if Instant::now() >= deadline {
            std::process::exit(0);
        }
        // Held through a wait, the lock would starve the link thread.
        let accepted = server
            .lock()
            .expect("server lock")
            .accept_timeout(Duration::ZERO)
            .expect("server runs");
        match accepted {
            Some(incoming) => break incoming,
            None => thread::sleep(Duration::from_millis(20)),
        }
    };
    let headset = Headset {
        name: incoming.hello().device_name.clone(),
        address: incoming.peer_addr(),
        public_key: incoming.client_key(),
    };
    let (session, events) = incoming
        .accept(Settings {
            codec: Some(Codec::H265),
            view_size: Some(ViewSize {
                width: 1832,
                height: 1920,
            }),
            refresh_millihertz: Some(90_000),
            bitrate_bps: Some(20_000_000),
            bitrate_mode: Some(BitrateMode::Fixed),
            microphone: None,
            ..Default::default()
        })
        .expect("session starts");
    link.take_disconnect();
    link.report(&FromSession::Streaming { headset });
    link.report(&FromSession::Settings(StreamSettings::from_settings(
        &session.settings(),
    )));
    link.report(&FromSession::Telemetry(Telemetry {
        frame_rate: 90.0,
        keyframes: 2,
        ..Telemetry::default()
    }));
    while !link.take_disconnect() {
        match events.recv_timeout(Duration::from_millis(100)) {
            Ok(ServerEvent::SettingsRequested(request)) => {
                let applied = session
                    .answer_settings_request(request)
                    .expect("request answered");
                link.report(&FromSession::Settings(StreamSettings::from_settings(
                    &applied,
                )));
            }
            Ok(ServerEvent::Closed(_)) | Err(RecvTimeoutError::Disconnected) => return,
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
        }
    }
    session.close();
}

/// Kills the process when dropped, also when the test fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A program built next to this package's `kestrel`.
fn sibling(name: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_BIN_EXE_kestrel")).with_file_name(name);
    assert!(
        path.exists(),
        "{} is missing; build the workspace first (cargo build --workspace)",
        path.display()
    );
    path
}

fn start_bus(dir: &Path) -> (Running, String) {
    let config = dir.join("bus.conf");
    fs::write(
        &config,
        format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}/bus</listen>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            dir.display()
        ),
    )
    .expect("bus configuration written");
    let mut bus = Running(
        Command::new("dbus-daemon")
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon starts; it comes with the dev shell"),
    );
    let mut address = String::new();
    BufReader::new(bus.0.stdout.take().expect("stdout"))
        .read_line(&mut address)
        .expect("dbus-daemon prints its address");
    (bus, address.trim().to_owned())
}

#[test]
fn start_retries_after_missing_binary_and_reuses_the_owner() {
    let dir = TempDir::new().unwrap();
    let (_bus, address) = start_bus(dir.path());
    let binary = Path::new(env!("CARGO_BIN_EXE_kestrel"));
    let bin = TempDir::new_in(binary.parent().unwrap()).unwrap();
    let cli = bin.path().join("kestrel");
    fs::hard_link(binary, &cli).unwrap();
    let start = || {
        Command::new(&cli)
            .env("DBUS_SESSION_BUS_ADDRESS", &address)
            .current_dir(dir.path())
            .arg("start")
            .output()
            .unwrap()
    };
    let missing = start();
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Cannot start"));
    let server = bin.path().join("kestrel-server");
    fs::write(&server, "#!/bin/sh\necho $$ >> launches\nexec dbus-test-tool echo --name=io.github.sunryze_git.KestrelVR\n").unwrap();
    fs::set_permissions(&server, fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..2 {
        let output = start();
        assert!(output.status.success(), "{output:?}");
    }
    let launches = fs::read_to_string(dir.path().join("launches")).unwrap();
    assert_eq!(launches.lines().count(), 1);
}

/// The `kestrel` CLI on the private bus.
struct Cli {
    bus: String,
}

impl Cli {
    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kestrel"));
        command.env("DBUS_SESSION_BUS_ADDRESS", &self.bus);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("kestrel runs")
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "kestrel {args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).expect("JSON output")
    }

    fn wait_for_status(&self, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let output = self.run(&["status", "--json"]);
            if output.status.success() {
                let status = serde_json::from_slice(&output.stdout).expect("JSON output");
                if done(&status) {
                    return status;
                }
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Starts `kestrel-server` with its session program set to the stand-in
/// and returns it with the address it listens on.
fn start_server(cli: &Cli, config_dir: &Path, script_dir: &Path) -> (Running, SocketAddr) {
    fs::write(
        config_dir.join("settings.json"),
        "{\"listen\": \"127.0.0.1:0\", \"name\": \"Test PC\", \"advertise\": false}",
    )
    .expect("settings written");
    let session = script_dir.join("stand-in-session");
    fs::write(
        &session,
        format!(
            "#!/bin/sh\nexec '{}' --exact stand_in_session --nocapture\n",
            std::env::current_exe().expect("test binary").display()
        ),
    )
    .expect("session script written");
    fs::set_permissions(&session, fs::Permissions::from_mode(0o700)).expect("executable");
    let server = Running(
        Command::new(sibling("kestrel-server"))
            .arg("--session")
            .arg(&session)
            .env("DBUS_SESSION_BUS_ADDRESS", &cli.bus)
            .env("KESTREL_CONFIG_DIR", config_dir)
            .env(STAND_IN, "1")
            .spawn()
            .expect("kestrel-server starts"),
    );
    // The session starts with the daemon, before any headset connects.
    let status = cli.wait_for_status("the session", |status| status["state"] == "waiting");
    let address: SocketAddr = status["address"]
        .as_str()
        .and_then(|address| address.parse().ok())
        .expect("a socket address");
    assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
    (server, address)
}

#[test]
fn kestrel_stop_returns_once_the_server_has_left() {
    let dir = TempDir::new().unwrap();
    let config = TempDir::new().unwrap();
    let (_bus, bus) = start_bus(dir.path());
    let cli = Cli { bus };
    // A second start would fail if the first still owned the name.
    for _ in 0..2 {
        let (mut server, _) = start_server(&cli, config.path(), dir.path());
        let output = cli.run(&["stop"]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(cli.run(&["status"]).status.code(), Some(3));
        assert!(server.0.wait().unwrap().success());
    }
    assert_eq!(cli.run(&["stop"]).status.code(), Some(3));
}

/// Runs `kestrel pair` and `kestrel-client --pair`, types the client's code
/// into `kestrel pair` and returns the client, which goes on to stream.
fn pair(cli: &Cli, address: SocketAddr, client_dir: &Path) -> Running {
    let mut pair = Running(
        cli.command()
            .arg("pair")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("kestrel pair starts"),
    );
    let mut pair_output = BufReader::new(pair.0.stdout.take().expect("stdout"));
    let mut line = String::new();
    pair_output
        .read_line(&mut line)
        .expect("kestrel pair prints");
    assert_eq!(
        line,
        format!(
            "Pairing is on for 5 minutes. On the headset, connect to this PC on port {} and \
             choose to pair.\n",
            address.port()
        )
    );

    let mut client = Running(
        Command::new(sibling("kestrel-client"))
            .arg(address.to_string())
            .args(["--pair", "--headless", "--no-audio"])
            .env("KESTREL_CONFIG_DIR", client_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("kestrel-client starts"),
    );
    line.clear();
    BufReader::new(client.0.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("the client prints its code");
    let code = line
        .strip_prefix("Pairing code: ")
        .and_then(|rest| rest.strip_suffix(". Enter it on the PC.\n"))
        .unwrap_or_else(|| {
            let mut stderr = String::new();
            let _ = client
                .0
                .stderr
                .as_mut()
                .expect("stderr")
                .read_to_string(&mut stderr);
            panic!("unexpected client output {line:?}: {stderr}")
        });

    let mut stdin = pair.0.stdin.take().expect("stdin");
    writeln!(stdin, "{code}").expect("code typed");
    let mut rest = String::new();
    pair_output
        .read_to_string(&mut rest)
        .expect("kestrel pair output");
    let status = pair.0.wait().expect("kestrel pair exits");
    assert_eq!(
        rest,
        "Pairing request from Desktop client (127.0.0.1). Enter the code shown on the headset: \
         Paired with Desktop client.\n"
    );
    assert!(status.success(), "{status}");
    client
}

#[test]
fn kestrel_pair_pairs_the_desktop_client_and_revoke_unpairs_it() {
    let dirs: [TempDir; 3] = std::array::from_fn(|_| tempfile::tempdir().expect("temporary dir"));
    let [bus_dir, server_dir, client_dir] = &dirs;
    let (_bus, bus) = start_bus(bus_dir.path());
    let cli = Cli { bus };
    let (mut server, address) = start_server(&cli, server_dir.path(), bus_dir.path());
    let set = cli.run(&["config", "set", "bitrate", "20"]);
    assert!(!set.status.success());
    assert!(
        String::from_utf8_lossy(&set.stderr).contains("There is no setting \"bitrate\"."),
        "{set:?}"
    );
    // The client asks for the stream settings saved on the headset. The
    // session holds its bitrate to the one it started with.
    fs::write(
        client_dir.path().join("stream-settings.json"),
        r#"{"bitrate-bps": 30000000, "pacing-thousandths": 500}"#,
    )
    .expect("settings saved");
    let client = pair(&cli, address, client_dir.path());

    let client_key = ClientKeys::open(client_dir.path())
        .expect("client keys")
        .public_key()
        .to_string();
    let devices = cli.json(&["devices", "--json"]);
    assert_eq!(devices[0]["name"], "Desktop client");
    assert_eq!(devices[0]["public_key"], client_key.as_str());
    let status = cli.wait_for_status("the stream", |status| status["state"] == "streaming");
    assert_eq!(status["headset"]["public_key"], client_key.as_str());
    assert_eq!(status["pairing"], false);
    assert_eq!(status["microphone"], false);
    assert_eq!(
        status["slimevr"],
        serde_json::json!({ "enabled": true, "state": "off", "trackers": 0 })
    );
    cli.wait_for_status("the statistics", |status| {
        status["telemetry"]["frame-rate"] == 90.0
    });
    let status = cli.wait_for_status("the headset's stream settings", |status| {
        status["stream_settings"]["pacing"] == "0.5"
    });
    assert_eq!(status["stream_settings"]["bitrate"], "20");
    assert_eq!(status["stream_settings"]["eye-size"], "1832x1920");
    assert_eq!(status["stream_settings"]["bitrate-mode"], "fixed");
    let text = cli.run(&["status"]);
    let text = String::from_utf8(text.stdout).expect("UTF-8");
    assert!(
        text.contains(
            "Bitrate:   fixed at 20 Mbit/s per eye\nPacing:    0.5 of the frame interval\n"
        ),
        "{text}"
    );
    let mut watch = Running(
        cli.command()
            .args(["status", "--watch", "--json"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("kestrel status --watch starts"),
    );
    let mut line = String::new();
    BufReader::new(watch.0.stdout.take().expect("stdout"))
        .read_line(&mut line)
        .expect("kestrel status --watch prints");
    let watched: Value = serde_json::from_str(&line).expect("one JSON object per line");
    assert_eq!(watched["telemetry"]["keyframes"], 2.0);
    drop(watch);

    // Revoking the streaming headset disconnects it, and the session waits
    // for the next one.
    let revoked = cli.run(&["devices", "revoke", "Desktop client"]);
    assert!(revoked.status.success(), "{revoked:?}");
    assert_eq!(revoked.stdout, b"Unpaired Desktop client.\n");
    let status = cli.wait_for_status("the headset to leave", |status| {
        status["state"] == "waiting"
    });
    drop(client);
    assert_eq!(status["last_error"], "");
    assert_eq!(status["headset"], Value::Null);
    assert_eq!(status["stream_settings"], serde_json::json!({}));
    assert_eq!(cli.json(&["devices", "--json"]), Value::Array(Vec::new()));

    let pid = Pid::from_raw(i32::try_from(server.0.id()).expect("pid fits"));
    kill(pid, Signal::SIGTERM).expect("SIGTERM sent");
    let status = server.0.wait().expect("kestrel-server exits");
    assert!(status.success(), "{status}");
}

/// The `mdns` check of `kestrel doctor --json`.
fn doctor_mdns_check(cli: &Cli, mdns_port: u16) -> Value {
    let output = cli
        .command()
        .args(["doctor", "--json"])
        .env("KESTREL_MDNS_PORT", mdns_port.to_string())
        .output()
        .expect("kestrel doctor runs");
    assert_ne!(output.status.code(), Some(2), "{output:?}");
    let checks: Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    checks
        .as_array()
        .expect("an array of checks")
        .iter()
        .find(|check| check["id"] == "mdns")
        .expect("an mdns check")
        .clone()
}

#[test]
fn kestrel_doctor_sees_the_daemons_advertisement() {
    let dir = TempDir::new().expect("temporary directory");
    let (_bus, bus) = start_bus(dir.path());
    let cli = Cli { bus };
    let mdns_port = std::net::UdpSocket::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .expect("a free UDP port")
        .port();

    let check = doctor_mdns_check(&cli, mdns_port);
    assert_eq!(check["status"], "fail");
    assert_eq!(
        check["reason"],
        "nothing is advertised: kestrel-server is not running"
    );

    let config_dir = dir.path().join("config");
    fs::create_dir(&config_dir).expect("config directory");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700)).expect("private");
    fs::write(
        config_dir.join("settings.json"),
        "{\"listen\": \"127.0.0.1:0\", \"name\": \"Doctor PC\", \"advertise\": true}",
    )
    .expect("settings written");
    let _server = Running(
        Command::new(sibling("kestrel-server"))
            .args(["--session", "/nonexistent"])
            .env("DBUS_SESSION_BUS_ADDRESS", &cli.bus)
            .env("KESTREL_CONFIG_DIR", &config_dir)
            .env("KESTREL_MDNS_PORT", mdns_port.to_string())
            .spawn()
            .expect("kestrel-server starts"),
    );
    cli.wait_for_status("kestrel-server", |status| {
        status["address"]
            .as_str()
            .is_some_and(|address| !address.is_empty())
    });
    let check = doctor_mdns_check(&cli, mdns_port);
    assert_eq!(check["status"], "pass", "{check}");
    assert!(
        check["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("seen on this PC as Doctor PC at ")),
        "{check}"
    );
}

#[test]
fn kestrel_runtime_makes_kestrel_the_default_and_restores_the_earlier_one() {
    let dir = TempDir::new().expect("temporary directory");
    let (_bus, bus) = start_bus(dir.path());
    let cli = Cli { bus };
    let config_dir = dir.path().join("config");
    fs::create_dir(&config_dir).expect("config directory");
    fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700)).expect("private");
    fs::write(
        config_dir.join("settings.json"),
        "{\"listen\": \"127.0.0.1:0\"}",
    )
    .expect("settings written");
    let library = dir.path().join("libopenxr_kestrel.so");
    fs::write(&library, "").expect("library written");
    let kestrel = dir.path().join("openxr_kestrel-dev.json");
    let manifest = |name: &str, library: &Path| {
        format!(
            r#"{{"file_format_version": "1.0.0",
                "runtime": {{"name": "{name}", "library_path": "{}"}}}}"#,
            library.display()
        )
    };
    fs::write(&kestrel, manifest("Monado", &library)).expect("manifest written");
    let active = dir.path().join("xdg/openxr/1/active_runtime.json");
    fs::create_dir_all(active.parent().expect("parent")).expect("directory");
    let earlier = manifest("SteamVR", &dir.path().join("vrclient.so"));
    fs::write(&active, &earlier).expect("manifest written");
    let environment = [
        ("HOME", dir.path().join("home")),
        ("XDG_CONFIG_HOME", dir.path().join("xdg")),
        ("XDG_CONFIG_DIRS", dir.path().join("etc")),
        ("XDG_DATA_HOME", dir.path().join("data")),
        ("XDG_DATA_DIRS", dir.path().join("share")),
    ];
    let _server = Running(
        Command::new(sibling("kestrel-server"))
            .args(["--session", "/nonexistent", "--runtime-manifest"])
            .arg(&kestrel)
            .env("DBUS_SESSION_BUS_ADDRESS", &cli.bus)
            .env("KESTREL_CONFIG_DIR", &config_dir)
            .envs(environment.clone())
            .spawn()
            .expect("kestrel-server starts"),
    );
    cli.wait_for_status("kestrel-server", |status| status["state"] == "idle");

    let runtime = cli.json(&["runtime", "--json"]);
    assert_eq!(runtime["kestrel"], false);
    assert_eq!(runtime["name"], "SteamVR");
    let text = cli.run(&["runtime"]);
    assert!(
        String::from_utf8_lossy(&text.stdout).contains("kestrel runtime make-default"),
        "{text:?}"
    );

    let made = cli.run(&["runtime", "make-default"]);
    assert!(made.status.success(), "{made:?}");
    assert_eq!(
        String::from_utf8_lossy(&made.stdout),
        "KestrelVR is the default OpenXR runtime.\n"
    );
    let runtime = cli.json(&["runtime", "--json"]);
    assert_eq!(runtime["kestrel"], true);
    assert_eq!(runtime["can_restore"], true);
    let doctor = cli
        .command()
        .args(["doctor", "--json"])
        .env_remove("XR_RUNTIME_JSON")
        .envs(environment)
        .output()
        .expect("kestrel doctor runs");
    let checks: Value = serde_json::from_slice(&doctor.stdout).expect("JSON output");
    let openxr = checks
        .as_array()
        .expect("an array of checks")
        .iter()
        .find(|check| check["id"] == "openxr-runtime")
        .expect("an openxr-runtime check");
    assert_eq!(openxr["status"], "pass", "{openxr}");

    let restored = cli.run(&["runtime", "restore"]);
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(
        String::from_utf8_lossy(&restored.stdout),
        "The default OpenXR runtime is SteamVR again.\n"
    );
    assert_eq!(fs::read_to_string(&active).expect("restored"), earlier);
    let again = cli.run(&["runtime", "restore"]);
    assert_eq!(again.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&again.stderr).starts_with("kestrel: There is no earlier"),
        "{again:?}"
    );
}
