//! The D-Bus interface of the `kestrel-server` binary on a private bus run
//! by `dbus-daemon`, with its key directory in a temporary directory.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kestrel_dbus::{Error, ServerProxy, telemetry};
use kestrel_proto::control::ProtocolVersion;
use kestrel_proto::discovery::{Advertisement, SERVICE_TYPE};
use kestrel_session_link::{
    FromSession, Headset, PairingOutcome, SlimeVrState, Stage, StageLatency, Telemetry, encode,
};
use kestrel_transport::{PublicKey, ServerKeys};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tempfile::TempDir;
use zbus::Connection;
use zbus::proxy::CacheProperties;

const TIMEOUT: Duration = Duration::from_secs(15);

/// Kills the process when dropped, also when a test fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A session bus of its own, so the tests touch neither the user's bus nor
/// each other.
struct PrivateBus {
    address: String,
    _daemon: Running,
    _dir: TempDir,
}

impl PrivateBus {
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let config = dir.path().join("bus.conf");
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
                dir.path().display()
            ),
        )
        .expect("bus configuration written");
        let mut daemon = Running(
            Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon starts; it comes with the dev shell"),
        );
        let mut address = String::new();
        BufReader::new(daemon.0.stdout.take().expect("stdout"))
            .read_line(&mut address)
            .expect("dbus-daemon prints its address");
        Self {
            address: address.trim().to_owned(),
            _daemon: daemon,
            _dir: dir,
        }
    }

    async fn connect(&self) -> Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .build()
            .await
            .expect("connected to the private bus")
    }
}

/// `kestrel-server` on a private bus, listening on loopback, with its
/// home, XDG directories and runtime manifest in a temporary directory.
struct Server {
    process: Child,
    config: TempDir,
    xdg: TempDir,
    /// The UDP port it advertises on instead of 5353, so tests stay off
    /// the network's mDNS.
    mdns_port: u16,
}

impl Server {
    fn start(bus: &PrivateBus, session: &Path) -> Self {
        let config = tempfile::tempdir().expect("temporary directory");
        fs::write(
            config.path().join("settings.json"),
            "{\"listen\": \"127.0.0.1:0\"}",
        )
        .expect("settings written");
        let mdns_port = free_udp_port();
        let xdg = tempfile::tempdir().expect("temporary directory");
        let process = Command::new(env!("CARGO_BIN_EXE_kestrel-server"))
            .arg("--session")
            .arg(session)
            .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env("KESTREL_CONFIG_DIR", config.path())
            .env("KESTREL_MDNS_PORT", mdns_port.to_string())
            .env("HOME", xdg.path().join("home"))
            .env("XDG_CONFIG_HOME", xdg.path().join("config"))
            .env("XDG_CONFIG_DIRS", xdg.path().join("etc"))
            .env("XDG_DATA_HOME", xdg.path().join("data"))
            .env("XDG_DATA_DIRS", xdg.path().join("share"))
            .env(
                "KESTREL_RUNTIME_MANIFEST",
                xdg.path().join("openxr_kestrel.json"),
            )
            // The daemon keeps these from the session.
            .env("KESTREL_BITRATE", "20")
            .env("KESTREL_TEN_BIT", "off")
            .stderr(Stdio::piped())
            .spawn()
            .expect("kestrel-server starts");
        Self {
            process,
            config,
            xdg,
            mdns_port,
        }
    }

    fn keys(&self) -> ServerKeys {
        ServerKeys::open(self.config.path()).expect("key store")
    }

    /// Stops the daemon as systemd would and returns its log.
    fn stop(mut self) -> String {
        let pid = Pid::from_raw(i32::try_from(self.process.id()).expect("pid fits"));
        kill(pid, Signal::SIGTERM).expect("SIGTERM sent");
        let status = self.process.wait().expect("kestrel-server exits");
        let mut log = String::new();
        if let Some(mut stderr) = self.process.stderr.take() {
            let _ = stderr.read_to_string(&mut log);
        }
        assert!(status.success(), "{status}: {log}");
        log
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .expect("a free UDP port")
        .port()
}

/// A proxy that reads properties fresh on every call, once the daemon owns
/// its name.
async fn proxy(connection: &Connection) -> ServerProxy<'static> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let proxy = ServerProxy::builder(connection)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .expect("proxy");
        if proxy.version().await.is_ok() {
            return proxy;
        }
        assert!(Instant::now() < deadline, "kestrel-server did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_until<F: Future<Output = bool>>(what: &str, mut done: impl FnMut() -> F) {
    let deadline = Instant::now() + TIMEOUT;
    while !done().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn settings_are_checked_stored_and_reset() {
    let bus = PrivateBus::start();
    let server = Server::start(&bus, Path::new("/nonexistent"));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;

    let settings = proxy.settings().await.expect("settings");
    assert_eq!(settings["listen"], "127.0.0.1:0");
    assert_eq!(settings["udp-port"], "0");
    proxy
        .set_setting("advertised-udp-port", "9772")
        .await
        .expect("setting changes");
    assert_eq!(
        proxy.settings().await.expect("settings")["advertised-udp-port"],
        "9772"
    );
    let stored = fs::read_to_string(server.config.path().join("settings.json")).expect("file");
    assert!(stored.contains("\"advertised-udp-port\": 9772"), "{stored}");

    let error = proxy.set_setting("udp-port", "port").await.unwrap_err();
    assert_eq!(
        error,
        Error::InvalidSetting("The udp-port setting takes a port number from 0 to 65535.".into())
    );
    assert!(matches!(
        proxy.set_setting("volume", "50").await,
        Err(Error::InvalidSetting(_))
    ));
    proxy
        .reset_setting("advertised-udp-port")
        .await
        .expect("setting resets");
    assert_eq!(
        proxy.settings().await.expect("settings")["advertised-udp-port"],
        ""
    );

    assert!(
        !proxy
            .settings()
            .await
            .expect("settings")
            .contains_key("slimevr")
    );
    for value in ["on", "off", "yes"] {
        assert!(matches!(
            proxy.set_setting("slimevr", value).await,
            Err(Error::InvalidSetting(_))
        ));
    }
    assert!(matches!(
        proxy.reset_setting("slimevr").await,
        Err(Error::InvalidSetting(_))
    ));
    server.stop();
}

/// A session program that appends its `KESTREL_SLIMEVR` to `starts` in
/// `dir` when it starts, and reports a connected SlimeVR client with three
/// trackers when that is `on`, as kestrel-session would.
fn slimevr_session(dir: &Path) -> std::path::PathBuf {
    let line = |message: &FromSession| String::from_utf8(encode(message)).expect("UTF-8");
    let script = dir.join("session");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$KESTREL_SLIMEVR\" >> '{starts}'\n\
             printf '%s' '{waiting}' >&4\n\
             if [ \"$KESTREL_SLIMEVR\" = on ]; then printf '%s' '{connected}' >&4; fi\n\
             exec cat <&4 > /dev/null\n",
            starts = dir.join("starts").display(),
            waiting = line(&FromSession::Waiting),
            connected = line(&FromSession::SlimeVr {
                state: SlimeVrState::Connected,
                trackers: 3,
            }),
        ),
    )
    .expect("script written");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("executable");
    script
}

#[tokio::test(flavor = "current_thread")]
async fn slimevr_starts_with_the_session_and_survives_a_restart() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let server = Server::start(&bus, &slimevr_session(dir.path()));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    let starts = dir.path().join("starts");
    let slimevr = || async { proxy.slimevr().await.expect("SlimeVR") };
    wait_until("the session", || async {
        proxy.state().await.expect("state") == "waiting"
    })
    .await;
    wait_until("the SlimeVR client", || async {
        slimevr().await.state == "connected"
    })
    .await;
    assert_eq!(read(&starts), "on\n");
    assert_eq!(slimevr().await.trackers, 3);
    proxy
        .set_setting("name", "Another PC")
        .await
        .expect("restart the session");
    wait_until("the next session", || async {
        read(&starts) == "on\non\n" && slimevr().await.trackers == 3
    })
    .await;
    server.stop();
}

/// A session program that appends its `KESTREL_BITRATE`, `KESTREL_TEN_BIT`,
/// `KESTREL_FOVEATION`, `KESTREL_VIEW_EYE` and `KESTREL_FINGER_TRACKING` to
/// `starts` in `dir` when it starts, reports `reports`, and appends the
/// daemon's messages to `link` in `dir` until it is stopped.
fn recording_session(dir: &Path, reports: &[FromSession]) -> std::path::PathBuf {
    let reports = String::from_utf8(reports.iter().flat_map(encode).collect()).expect("UTF-8");
    let script = dir.join("session");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             printf '%s %s %s %s %s\\n' \"${{KESTREL_BITRATE-unset}}\" \"${{KESTREL_TEN_BIT-unset}}\" \"$KESTREL_FOVEATION\" \"$KESTREL_VIEW_EYE\" \"$KESTREL_FINGER_TRACKING\" >> '{starts}'\n\
             printf '%s' '{reports}' >&4\n\
             exec cat <&4 >> '{link}'\n",
            starts = dir.join("starts").display(),
            link = dir.join("link").display(),
        ),
    )
    .expect("script written");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("executable");
    script
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[tokio::test(flavor = "current_thread")]
async fn stream_settings_reach_the_running_session_and_others_restart_it() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let server = Server::start(
        &bus,
        &recording_session(dir.path(), &[FromSession::Waiting]),
    );
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    let starts = dir.path().join("starts");
    let link = dir.path().join("link");
    // The session starts with the daemon, before any headset connects.
    wait_until("the session", || async {
        proxy.state().await.expect("state") == "waiting"
    })
    .await;
    assert_eq!(read(&starts), "unset unset medium left off\n");

    assert_eq!(
        proxy.settings().await.expect("settings")["view-eye"],
        "left"
    );
    assert_eq!(
        proxy.set_setting("view-eye", "both").await.unwrap_err(),
        Error::InvalidSetting("The view-eye setting takes left or right.".into())
    );
    proxy
        .set_setting("view-eye", "right")
        .await
        .expect("setting changes");
    assert_eq!(
        proxy.settings().await.expect("settings")["finger-tracking"],
        "off"
    );
    assert_eq!(
        proxy
            .set_setting("finger-tracking", "yes")
            .await
            .unwrap_err(),
        Error::InvalidSetting("The finger-tracking setting takes on or off.".into())
    );
    proxy
        .set_setting("finger-tracking", "on")
        .await
        .expect("setting changes");
    let stored = fs::read_to_string(server.config.path().join("settings.json")).expect("file");
    assert!(stored.contains("\"view-eye\": \"right\""), "{stored}");
    assert!(stored.contains("\"finger-tracking\": true"), "{stored}");
    wait_until("the eye on the link", || async {
        read(&link).contains("{\"type\":\"view-eye\",\"eye\":\"right\"}")
    })
    .await;
    wait_until("finger tracking on the link", || async {
        read(&link).contains("{\"type\":\"finger-tracking\",\"on\":true}")
    })
    .await;
    proxy.stop_session().await.expect("headset disconnected");
    wait_until("the disconnect on the link", || async {
        read(&link).contains("{\"type\":\"disconnect\"}")
    })
    .await;
    assert_eq!(read(&starts), "unset unset medium left off\n");

    // The name is part of the transport server, which the session creates
    // at start.
    proxy
        .set_setting("name", "test PC")
        .await
        .expect("setting changes");
    wait_until("the next session", || async {
        read(&starts) == "unset unset medium left off\nunset unset medium right on\n"
    })
    .await;
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn stop_server_ends_the_session_and_the_daemon() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let session = dir.path().join("session");
    fs::write(
        &session,
        format!(
            "#!/bin/sh\n\
             trap 'echo stopped > \"{stopped}\"; exit 0' TERM\n\
             printf '%s' '{waiting}' >&4\n\
             while :; do sleep 0.05; done\n",
            stopped = dir.path().join("stopped").display(),
            waiting = String::from_utf8(encode(&FromSession::Waiting)).expect("UTF-8"),
        ),
    )
    .expect("script written");
    fs::set_permissions(&session, fs::Permissions::from_mode(0o755)).expect("executable");
    let mut server = Server::start(&bus, &session);
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    wait_until("the session", || async {
        proxy.state().await.expect("state") == "waiting"
    })
    .await;

    proxy.stop_server().await.expect("a reply before it exits");
    let status = server.process.wait().expect("kestrel-server exits");
    // systemd starts it again after any other status.
    assert!(status.success(), "{status}");
    assert_eq!(read(&dir.path().join("stopped")), "stopped\n");
}

#[tokio::test(flavor = "current_thread")]
async fn stop_server_replies_while_no_session_runs() {
    let bus = PrivateBus::start();
    let mut server = Server::start(&bus, Path::new("/nonexistent/session"));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    wait_until("the failed start", || async {
        !proxy.last_error().await.expect("error").is_empty()
    })
    .await;
    proxy.stop_server().await.expect("a reply before it exits");
    assert!(server.process.wait().expect("exits").success());
}

#[tokio::test(flavor = "current_thread")]
async fn a_restart_waits_until_no_app_runs() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let line = |message: &FromSession| String::from_utf8(encode(message)).expect("UTF-8");
    // An app runs until the file `quit` exists.
    let script = dir.path().join("session");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             echo start >> '{starts}'\n\
             printf '%s%s' '{waiting}' '{app}' >&4\n\
             while [ ! -e '{quit}' ]; do sleep 0.05; done\n\
             printf '%s' '{no_app}' >&4\n\
             exec sleep 60\n",
            starts = dir.path().join("starts").display(),
            quit = dir.path().join("quit").display(),
            waiting = line(&FromSession::Waiting),
            app = line(&FromSession::Apps { count: 1 }),
            no_app = line(&FromSession::Apps { count: 0 }),
        ),
    )
    .expect("script written");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("executable");
    let server = Server::start(&bus, &script);
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    wait_until("the app", || async {
        proxy.apps().await.expect("apps") == 1
    })
    .await;
    proxy
        .set_setting("udp-port", &free_udp_port().to_string())
        .await
        .expect("setting changes");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let starts = dir.path().join("starts");
    assert_eq!(read(&starts), "start\n");
    assert_eq!(proxy.state().await.expect("state"), "waiting");

    fs::write(dir.path().join("quit"), "").expect("file written");
    wait_until("the next session", || async {
        read(&starts) == "start\nstart\n"
    })
    .await;
    assert_eq!(proxy.last_error().await.expect("error"), "");
    server.stop();
}

/// A session program that sends what a test appends to `reports` in `dir`,
/// and appends the daemon's messages to `link` there.
fn scripted_session(dir: &Path) -> std::path::PathBuf {
    let reports = dir.join("reports");
    fs::write(&reports, encode(&FromSession::Waiting)).expect("file written");
    let script = dir.join("session");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             tail -n +1 -s 0.05 -f '{}' --pid=$$ >&4 &\n\
             exec cat <&4 >> '{}'\n",
            reports.display(),
            dir.join("link").display(),
        ),
    )
    .expect("script written");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("executable");
    script
}

/// Sends `messages` from [`scripted_session`].
fn report(dir: &Path, messages: &[FromSession]) {
    let mut reports = fs::OpenOptions::new()
        .append(true)
        .open(dir.join("reports"))
        .expect("the session's reports");
    let lines: Vec<u8> = messages.iter().flat_map(encode).collect();
    reports.write_all(&lines).expect("reports written");
}

fn a_headset() -> FromSession {
    FromSession::Streaming {
        headset: Headset {
            name: Some("Steam Frame".into()),
            address: "127.0.0.1:41000".parse().expect("address"),
            public_key: PublicKey([0x33; 32]),
        },
    }
}

/// The names of the apps that are starting.
async fn starting(proxy: &ServerProxy<'_>) -> Vec<String> {
    let apps = proxy.app_list().await.expect("apps");
    let starting = apps.into_iter().filter(|app| app.starting);
    starting.map(|app| app.name).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn the_headset_starts_listed_apps_and_hears_why_a_start_failed() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let server = Server::start(&bus, &scripted_session(dir.path()));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    let manifest = server.xdg.path().join("openxr_kestrel.json");
    write_manifest(&manifest, "KestrelVR", "libopenxr_kestrel.so");

    let applications = server.xdg.path().join("share/applications");
    fs::create_dir_all(&applications).expect("folder created");
    fs::write(
        applications.join("viewer.desktop"),
        "[Desktop Entry]\nType=Application\nName=Viewer\nExec=false\nCategories=X-WiVRn-VR;\n",
    )
    .expect("entry written");
    let starts = dir.path().join("app-starts");
    let command = format!("echo \"$XR_RUNTIME_JSON\" >> '{}'", starts.display());
    // Adding an app looks for the others again too.
    let id = proxy.add_app(" Marker ", &command).await.expect("added");
    assert_eq!(id, "added:marker");
    let app = |id: &str, name: &str, source: &str| kestrel_dbus::App {
        id: id.into(),
        name: name.into(),
        source: source.into(),
        autostart: false,
        starting: false,
    };
    assert_eq!(
        proxy.app_list().await.expect("apps"),
        [
            app("desktop:viewer", "Viewer", "installed"),
            app(&id, "Marker", "added"),
        ]
    );
    wait_until("the session", || async {
        proxy.state().await.expect("state") == "waiting"
    })
    .await;
    assert!(matches!(
        proxy.start_app("steam:1").await,
        Err(Error::NoSuchApp(_))
    ));

    let start = |id: &str| FromSession::StartApp { id: id.into() };
    report(dir.path(), &[a_headset(), start("steam:1"), start(&id)]);
    wait_until("the headset's start", || async {
        starting(&proxy).await == ["Marker"] && !read(&starts).is_empty()
    })
    .await;
    assert_eq!(read(&starts), format!("{}\n", manifest.display()));
    let link = read(&dir.path().join("link"));
    assert!(
        link.contains(
            "{\"id\":\"added:marker\",\"name\":\"Marker\",\"steam\":false,\"starting\":true}"
        ),
        "{link}"
    );
    proxy.start_app(&id).await.expect("it is starting already");
    report(dir.path(), &[FromSession::Apps { count: 1 }]);
    wait_until("the app to connect", || async {
        starting(&proxy).await.is_empty()
    })
    .await;
    assert_eq!(read(&starts).lines().count(), 1);

    report(dir.path(), &[start("desktop:viewer")]);
    let failure = "Viewer exited with status 1 before it connected.";
    wait_until("the failed start", || async {
        proxy.last_error().await.expect("error") == failure
    })
    .await;
    wait_until("the headset to hear of it", || async {
        read(&dir.path().join("link")).contains(&format!("\"error\":\"{failure}\""))
    })
    .await;

    assert!(matches!(
        proxy.remove_app("desktop:viewer").await,
        Err(Error::NoSuchApp(_))
    ));
    proxy.remove_app(&id).await.expect("removed");
    assert_eq!(proxy.app_list().await.expect("apps").len(), 1);
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn autostart_apps_start_for_a_new_headset_while_no_app_runs() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let server = Server::start(&bus, &scripted_session(dir.path()));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    let starts = dir.path().join("app-starts");
    for name in ["One", "Two", "Other"] {
        let command = format!("echo {name} >> '{}'", starts.display());
        proxy.add_app(name, &command).await.expect("added");
    }
    assert!(matches!(
        proxy.set_autostart("steam:1", true).await,
        Err(Error::NoSuchApp(_))
    ));
    for id in ["added:one", "added:two"] {
        proxy.set_autostart(id, true).await.expect("set");
    }
    let stored = read(&server.config.path().join("apps.json"));
    assert!(stored.contains("\"added:two\""), "{stored}");
    let started = || {
        let mut names: Vec<String> = read(&starts).lines().map(str::to_owned).collect();
        names.sort();
        names
    };
    let settle = || tokio::time::sleep(Duration::from_millis(400));

    report(dir.path(), &[a_headset()]);
    wait_until("both apps", || async { started() == ["One", "Two"] }).await;
    assert_eq!(starting(&proxy).await, ["One", "Two"]);

    // A link that resumes, and a headset that connects while they start or
    // run, start nothing.
    report(
        dir.path(),
        &[
            FromSession::LinkLost,
            FromSession::LinkUp,
            FromSession::Waiting,
            a_headset(),
            FromSession::Apps { count: 2 },
            FromSession::Waiting,
            a_headset(),
        ],
    );
    wait_until("the apps to connect", || async {
        starting(&proxy).await.is_empty()
    })
    .await;
    settle().await;
    assert_eq!(started(), ["One", "Two"]);

    proxy.set_autostart("added:two", false).await.expect("set");
    report(
        dir.path(),
        &[
            FromSession::Waiting,
            FromSession::Apps { count: 0 },
            a_headset(),
        ],
    );
    wait_until("the app left on", || async {
        started() == ["One", "One", "Two"]
    })
    .await;
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn a_start_that_fails_after_a_later_app_connected_is_still_reported() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let server = Server::start(&bus, &scripted_session(dir.path()));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    let fail = dir.path().join("fail");
    let command = format!(
        "until [ -e '{}' ]; do sleep 0.05; done; exit 7",
        fail.display()
    );
    let slow = proxy.add_app("Slow", &command).await.expect("added");
    let fast = proxy.add_app("Fast", "sleep 30").await.expect("added");
    report(dir.path(), &[a_headset()]);
    wait_until("the headset", || async {
        proxy.state().await.expect("state") == "streaming"
    })
    .await;
    proxy.start_app(&slow).await.expect("started");
    proxy.start_app(&fast).await.expect("started");

    report(dir.path(), &[FromSession::Apps { count: 1 }]);
    wait_until("one app to connect", || async {
        starting(&proxy).await.len() == 1
    })
    .await;
    fs::write(&fail, "").expect("written");
    wait_until("the failed start", || async {
        proxy.last_error().await.expect("error") == "Slow exited with status 7 before it connected."
    })
    .await;
    assert_eq!(starting(&proxy).await, Vec::<String>::new());
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn an_app_added_again_while_the_removed_one_starts_can_start() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let server = Server::start(&bus, &scripted_session(dir.path()));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    let starts = dir.path().join("app-starts");
    report(dir.path(), &[a_headset()]);
    wait_until("the headset", || async {
        proxy.state().await.expect("state") == "streaming"
    })
    .await;
    for word in ["first", "second"] {
        let command = format!("echo {word} >> '{}'", starts.display());
        let id = proxy.add_app("Marker", &command).await.expect("added");
        proxy.start_app(&id).await.expect("started");
        wait_until(word, || async { read(&starts).contains(word) }).await;
        proxy.remove_app(&id).await.expect("removed");
    }
    server.stop();
}

/// Writes an OpenXR runtime manifest named `name` that loads `library`.
fn write_manifest(path: &Path, name: &str, library: &str) {
    fs::create_dir_all(path.parent().expect("parent")).expect("directory");
    fs::write(
        path,
        format!(
            r#"{{"file_format_version": "1.0.0",
                "runtime": {{"name": "{name}", "library_path": "{library}"}}}}"#
        ),
    )
    .expect("manifest written");
}

#[tokio::test(flavor = "current_thread")]
async fn kestrel_is_made_the_default_runtime_and_the_earlier_one_restored() {
    let bus = PrivateBus::start();
    let server = Server::start(&bus, Path::new("/nonexistent"));
    let active = server
        .xdg
        .path()
        .join("config/openxr/1/active_runtime.json");
    write_manifest(&active, "SteamVR", "/steam/libopenxr.so");
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;

    let runtime = proxy.openxr_runtime().await.expect("runtime");
    assert!(!runtime.kestrel);
    assert_eq!(runtime.name, "SteamVR");
    assert_eq!(runtime.manifest, active.display().to_string());
    assert_eq!(runtime.kestrel_manifest, "");
    assert!(!runtime.can_restore);
    let Err(Error::Failed(message)) = proxy.make_default_runtime().await else {
        panic!("MakeDefaultRuntime works without KestrelVR's manifest");
    };
    assert!(message.contains("--runtime-manifest"), "{message}");

    let kestrel = server.xdg.path().join("openxr_kestrel.json");
    write_manifest(&kestrel, "Monado", "/build/libopenxr_monado.so");
    let Err(Error::Failed(message)) = proxy.make_default_runtime().await else {
        panic!("MakeDefaultRuntime selects a manifest for another runtime");
    };
    assert!(message.contains("does not load"), "{message}");
    assert!(fs::read_link(&active).is_err());
    assert!(!proxy.openxr_runtime().await.expect("runtime").can_restore);

    write_manifest(&kestrel, "Monado", "/build/libopenxr_kestrel.so");
    proxy.make_default_runtime().await.expect("made default");
    let runtime = proxy.openxr_runtime().await.expect("runtime");
    assert!(runtime.kestrel && runtime.can_restore, "{runtime:?}");
    assert_eq!(runtime.kestrel_manifest, kestrel.display().to_string());
    assert_eq!(fs::read_link(&active).expect("a link"), kestrel);

    proxy.restore_previous_runtime().await.expect("restored");
    let runtime = proxy.openxr_runtime().await.expect("runtime");
    assert!(!runtime.kestrel && !runtime.can_restore, "{runtime:?}");
    assert_eq!(runtime.name, "SteamVR");
    assert!(matches!(
        proxy.restore_previous_runtime().await,
        Err(Error::NothingToRestore(_))
    ));

    // A change by another program shows within the poll interval.
    fs::remove_file(&active).expect("removed");
    std::os::unix::fs::symlink(&kestrel, &active).expect("linked");
    wait_until("the runtime change", || async {
        proxy
            .openxr_runtime()
            .await
            .is_ok_and(|runtime| runtime.kestrel)
    })
    .await;
    server.stop();
}

/// Waits for the next resolved advertisement or removal from `events`.
fn next_advertisement(events: &mdns_sd::Receiver<ServiceEvent>) -> Option<(Advertisement, u16)> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(left).expect("an mDNS event") {
            ServiceEvent::ServiceResolved(service) => {
                let advertisement =
                    Advertisement::from_txt("", |key| service.get_property_val_str(key))
                        .expect("a valid TXT record");
                return Some((advertisement, service.get_port()));
            }
            ServiceEvent::ServiceRemoved(..) => return None,
            _ => {}
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_server_is_advertised_while_it_listens() {
    let bus = PrivateBus::start();
    let server = Server::start(&bus, Path::new("/nonexistent"));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    proxy
        .set_setting("name", "Advertised PC")
        .await
        .expect("setting changes");
    proxy
        .set_setting("udp-port", "9771")
        .await
        .expect("setting changes");
    proxy
        .set_setting("advertise", "on")
        .await
        .expect("setting changes");
    let fingerprint = server.keys().public_key().fingerprint();
    assert_eq!(
        proxy.fingerprint().await.expect("fingerprint"),
        fingerprint.to_string()
    );
    let port: u16 = proxy
        .address()
        .await
        .expect("address")
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse().ok())
        .expect("a port");

    let browser = ServiceDaemon::new_with_port(server.mdns_port).expect("browser starts");
    let events = browser.browse(SERVICE_TYPE).expect("browsing starts");
    let expected = Advertisement {
        name: "Advertised PC".into(),
        version: ProtocolVersion::CURRENT,
        fingerprint,
        udp_port: Some(9771),
    };
    assert_eq!(next_advertisement(&events), Some((expected, port)));

    proxy
        .set_setting("advertise", "off")
        .await
        .expect("setting changes");
    assert_eq!(
        next_advertisement(&events),
        None,
        "goodbye on advertise off"
    );
    let _ = browser.shutdown();
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn devices_are_listed_and_revoked() {
    let bus = PrivateBus::start();
    let server = Server::start(&bus, Path::new("/nonexistent"));
    let keys = server.keys();
    let frame = PublicKey([0x11; 32]);
    keys.add_headset(frame, Some("Steam Frame")).expect("added");
    keys.add_headset(PublicKey([0x22; 32]), None)
        .expect("added");
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;

    let devices = proxy.devices().await.expect("devices");
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].name, "Steam Frame");
    assert_eq!(devices[0].public_key, frame.to_string());
    assert_eq!(devices[1].name, "");

    proxy
        .revoke_device(&frame.to_string())
        .await
        .expect("revoked");
    assert!(!keys.is_paired(&frame).expect("readable"));
    assert!(matches!(
        proxy.revoke_device(&frame.to_string()).await,
        Err(Error::NoSuchDevice(_))
    ));
    assert!(matches!(
        proxy.revoke_device("Steam Frame").await,
        Err(Error::InvalidArgument(_))
    ));
    assert_eq!(proxy.devices().await.expect("devices").len(), 1);
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn pairing_turns_off_when_its_client_leaves_the_bus() {
    let bus = PrivateBus::start();
    let server = Server::start(&bus, Path::new("/nonexistent"));
    let watcher = bus.connect().await;
    let proxy = proxy(&watcher).await;

    assert!(matches!(
        proxy.start_pairing(0).await,
        Err(Error::InvalidArgument(_))
    ));
    proxy.start_pairing(60).await.expect("pairing on");
    assert!(proxy.pairing().await.expect("pairing"));
    proxy.stop_pairing().await.expect("pairing off");
    assert!(!proxy.pairing().await.expect("pairing"));

    let pairer = bus.connect().await;
    ServerProxy::new(&pairer)
        .await
        .expect("proxy")
        .start_pairing(60)
        .await
        .expect("pairing on");
    assert!(proxy.pairing().await.expect("pairing"));
    drop(pairer);
    wait_until("pairing to turn off", || async {
        !proxy.pairing().await.expect("pairing")
    })
    .await;

    proxy.start_pairing(1).await.expect("pairing on");
    wait_until("the pairing window to close", || async {
        !proxy.pairing().await.expect("pairing")
    })
    .await;
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn requests_arrive_without_a_pairing_window_while_a_client_takes_them() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let request = FromSession::PairingRequest {
        request: 7,
        name: Some("Steam Frame".into()),
        address: "127.0.0.1:41000".parse().expect("address"),
    };
    let gone = FromSession::PairingResult {
        request: 7,
        outcome: PairingOutcome::Disconnected,
    };
    let session = session_on_cue(dir.path(), &[("ask", &request), ("leave", &gone)]);
    let server = Server::start(&bus, &session);
    let watcher = bus.connect().await;
    let proxy = proxy(&watcher).await;
    let requests = || async { proxy.pairing_requests().await.expect("requests").len() };
    let link = || read(&dir.path().join("link"));
    let cue = |name: &str| fs::write(dir.path().join(name), "").expect("written");
    let on = "{\"type\":\"pairing\",\"on\":true}";
    let off = "{\"type\":\"pairing\",\"on\":false}";

    wait_until("the session", || async { link().contains(off) }).await;
    cue("ask");
    wait_until("the request to be turned away", || async {
        link().contains("\"type\":\"reject\"")
    })
    .await;
    assert_eq!(requests().await, 0);

    let dashboard = bus.connect().await;
    ServerProxy::new(&dashboard)
        .await
        .expect("proxy")
        .accept_pairing_requests()
        .await
        .expect("requests taken");
    wait_until("pairing on the link", || async { link().contains(on) }).await;
    assert!(!proxy.pairing().await.expect("pairing"));
    // This proxy keeps the properties the daemon announced last.
    let announced = ServerProxy::new(&watcher).await.expect("proxy");
    let shown = || async { announced.pairing_requests().await.expect("requests").len() };
    assert_eq!(shown().await, 0);
    cue("ask");
    wait_until("the request", || async { shown().await == 1 }).await;
    cue("leave");
    wait_until("the headset to leave", || async { shown().await == 0 }).await;
    cue("ask");
    wait_until("the next request", || async { requests().await == 1 }).await;

    // A window that closes leaves the dashboard's request alone.
    proxy.start_pairing(60).await.expect("pairing on");
    proxy.stop_pairing().await.expect("pairing off");
    assert!(!proxy.pairing().await.expect("pairing"));
    assert_eq!(requests().await, 1);
    assert_eq!(link().matches(off).count(), 1, "{}", link());

    drop(dashboard);
    wait_until("the request to end", || async { requests().await == 0 }).await;
    wait_until("pairing off on the link", || async {
        link().matches(off).count() == 2
    })
    .await;
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn a_headset_that_pairs_ends_the_requests_of_others() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let request = |request| FromSession::PairingRequest {
        request,
        name: None,
        address: "127.0.0.1:41000".parse().expect("address"),
    };
    let paired = FromSession::PairingResult {
        request: 1,
        outcome: PairingOutcome::Paired,
    };
    let session = session_on_cue(
        dir.path(),
        &[
            ("first", &request(1)),
            ("second", &request(2)),
            ("paired", &paired),
        ],
    );
    let server = Server::start(&bus, &session);
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    let requests = || async { proxy.pairing_requests().await.expect("requests").len() };
    let cue = |name: &str| fs::write(dir.path().join(name), "").expect("written");

    proxy.start_pairing(60).await.expect("pairing on");
    cue("first");
    wait_until("the first request", || async { requests().await == 1 }).await;
    cue("second");
    wait_until("the second request", || async { requests().await == 2 }).await;
    cue("paired");
    wait_until("no requests", || async { requests().await == 0 }).await;
    assert!(!proxy.pairing().await.expect("pairing"));
    server.stop();
}

/// A session program that appends the daemon's messages to `link` in `dir`
/// and reports a message of `cues` each time the file it is named by appears
/// there.
fn session_on_cue(dir: &Path, cues: &[(&str, &FromSession)]) -> std::path::PathBuf {
    let line = |message: &FromSession| String::from_utf8(encode(message)).expect("UTF-8");
    let reports: Vec<String> = cues
        .iter()
        .map(|(name, message)| {
            let cue = dir.join(name);
            let cue = cue.display();
            let message = line(message);
            format!("if [ -e '{cue}' ]; then rm '{cue}'; printf '%s' '{message}' >&4; fi\n")
        })
        .collect();
    let reports = reports.concat();
    let script = dir.join("session");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             printf '%s' '{waiting}' >&4\n\
             cat <&4 >> '{link}' &\n\
             while kill -0 $!; do\n\
             {reports}\
             sleep 0.02\n\
             done\n",
            waiting = line(&FromSession::Waiting),
            link = dir.join("link").display(),
        ),
    )
    .expect("script written");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("executable");
    script
}

#[tokio::test(flavor = "current_thread")]
async fn codes_are_checked_before_they_reach_a_session() {
    let bus = PrivateBus::start();
    let server = Server::start(&bus, Path::new("/nonexistent"));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    assert_eq!(
        proxy.enter_pairing_code(1, "48392").await.unwrap_err(),
        Error::InvalidCode("A pairing code is six digits, such as 483 920.".into())
    );
    assert!(matches!(
        proxy.enter_pairing_code(1, "483 920").await,
        Err(Error::NoSuchRequest(_))
    ));
    assert!(matches!(
        proxy.reject_pairing_request(1).await,
        Err(Error::NoSuchRequest(_))
    ));
    assert_eq!(proxy.pairing_requests().await.expect("requests"), []);
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn a_session_that_cannot_start_turns_the_headset_away() {
    let bus = PrivateBus::start();
    let server = Server::start(&bus, Path::new("/nonexistent/kestrel-session"));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    assert_eq!(proxy.state().await.expect("state"), "idle");
    wait_until("the failed start", || async {
        !proxy.last_error().await.expect("error").is_empty()
    })
    .await;

    let address = proxy.address().await.expect("address");
    let mut headset = TcpStream::connect(&address).expect("the daemon listens");
    headset
        .set_read_timeout(Some(TIMEOUT))
        .expect("timeout set");
    let mut byte = [0];
    assert_eq!(headset.read(&mut byte).expect("closed, not reset"), 0);
    let error = proxy.last_error().await.expect("error");
    assert_eq!(
        error,
        "cannot start /nonexistent/kestrel-session: No such file or directory (os error 2)"
    );
    assert_eq!(proxy.state().await.expect("state"), "idle");
    server.stop();
}

#[tokio::test(flavor = "current_thread")]
async fn a_second_daemon_on_the_bus_refuses_to_start() {
    let bus = PrivateBus::start();
    let first = Server::start(&bus, Path::new("/nonexistent"));
    let connection = bus.connect().await;
    proxy(&connection).await;
    let second_config = tempfile::tempdir().expect("temporary directory");
    let output = Command::new(env!("CARGO_BIN_EXE_kestrel-server"))
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env("KESTREL_CONFIG_DIR", second_config.path())
        .output()
        .expect("kestrel-server runs");
    assert!(!output.status.success());
    assert_eq!(
        proxy(&connection).await.state().await.expect("state"),
        "idle"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("is kestrel-server already running?"),
        "{stderr}"
    );
    first.stop();
}

/// A session program that reports a streaming headset and one second of
/// statistics over the link, waits for the file `stream-ended` in `dir`,
/// reports that it waits for a headset again, and waits to be stopped.
fn streaming_session(dir: &Path) -> std::path::PathBuf {
    let headset = Headset {
        name: Some("Steam Frame".into()),
        address: "127.0.0.1:41000".parse().expect("address"),
        public_key: PublicKey([0x33; 32]),
    };
    let telemetry = Telemetry {
        frame_rate: 90.0,
        video_mbps: 41.2,
        loss_percent: Some(0.5),
        recovery_requests: 3,
        latency: vec![StageLatency {
            stage: Stage::CommitToDecoded,
            p50_ms: 4.75,
            p99_ms: 6.5,
        }],
        ..Telemetry::default()
    };
    let mut lines = Vec::new();
    for message in [
        FromSession::Waiting,
        FromSession::Streaming { headset },
        FromSession::Telemetry(telemetry),
    ] {
        lines.extend(encode(&message));
    }
    let lines = String::from_utf8(lines).expect("JSON is UTF-8");
    let script = dir.join("session");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             printf '%s' '{lines}' >&4\n\
             while [ ! -e '{ended}' ]; do sleep 0.05; done\n\
             printf '%s' '{waiting}' >&4\n\
             exec sleep 60\n",
            ended = dir.join("stream-ended").display(),
            waiting = String::from_utf8(encode(&FromSession::Waiting)).expect("JSON is UTF-8"),
        ),
    )
    .expect("script written");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("executable");
    script
}

#[tokio::test(flavor = "current_thread")]
async fn telemetry_follows_the_streaming_session() {
    let bus = PrivateBus::start();
    let dir = tempfile::tempdir().expect("temporary directory");
    let server = Server::start(&bus, &streaming_session(dir.path()));
    let connection = bus.connect().await;
    let proxy = proxy(&connection).await;
    wait_until("the statistics", || async {
        !proxy.telemetry().await.expect("telemetry").is_empty()
    })
    .await;
    assert_eq!(proxy.state().await.expect("state"), "streaming");
    let values = proxy.telemetry().await.expect("telemetry");
    assert_eq!(values[telemetry::FRAME_RATE], 90.0);
    assert_eq!(values[telemetry::LOSS_PERCENT], 0.5);
    assert_eq!(values[telemetry::RECOVERY_REQUESTS], 3.0);
    assert_eq!(values[&telemetry::p50_key("commit-to-decoded")], 4.75);
    assert!(!values.contains_key(telemetry::ENCODER_MBPS));

    fs::write(dir.path().join("stream-ended"), "").expect("file written");
    wait_until("the stream to end", || async {
        proxy.state().await.expect("state") == "waiting"
    })
    .await;
    assert_eq!(proxy.telemetry().await.expect("telemetry"), HashMap::new());
    server.stop();
}
