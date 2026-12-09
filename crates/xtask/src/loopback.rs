//! Streams on this machine from a server to a headless `kestrel-client`
//! through `kestrel-netsim` relays, once per impairment profile and seed,
//! and summarizes what the client showed ([`crate::report`]).
//!
//! The server is `kestrel-session` with `hello_xr` rendering, or
//! `kestrel-test-server`. Each run gets its own key store, so no pairing
//! step is needed, and its own ports. Monado puts its IPC socket in
//! `$XDG_RUNTIME_DIR`, whose path must stay under 108 bytes.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use kestrel_netsim::{Profile, TcpProxy, UdpProxy};
use kestrel_transport::{ClientKeys, ServerKeys};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::report::{self, RunResult, Setup};
use crate::{run, target_dir, workspace_root};

/// The stream's refresh rate: the headless client names 90 Hz, and
/// `kestrel-session` streams at the rate the client names.
const REFRESH_HZ: u32 = 90;

/// Time for the server, the client and the app to start, on top of the
/// run's length.
const STARTUP: Duration = Duration::from_secs(60);

/// How long a process may take to exit on its own, and then after SIGTERM.
const EXIT_GRACE: Duration = Duration::from_secs(10);

/// Monado's IPC socket in `$XDG_RUNTIME_DIR`.
const IPC_SOCKET: &str = "monado_comp_ipc";

#[derive(Debug, Parser)]
#[command(
    name = "cargo xtask loopback",
    about = "Streams through kestrel-netsim profiles on this machine and writes summary.json \
             and summary.md"
)]
struct Args {
    /// What streams to the client.
    #[arg(long, value_enum, default_value_t = ServerKind::Session)]
    server: ServerKind,
    /// A profile to run; repeat for more. All profiles by default.
    #[arg(long = "profile", value_name = "NAME", value_parser = parse_profile)]
    profiles: Vec<Profile>,
    /// Runs per profile. Run n uses seed `--seed` plus n.
    #[arg(long, default_value_t = 3)]
    runs: u64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Length of each run, counted in frames of the stream at 90 Hz.
    #[arg(long, default_value_t = 60)]
    seconds: u32,
    /// Eye size the client asks for.
    #[arg(long, default_value = "2160x2160")]
    size: String,
    /// Bitrate per eye in Mbit/s, for `--server test-server`.
    /// `kestrel-session` streams at its default, 60 at 90 Hz.
    #[arg(long, default_value_t = 50)]
    bitrate: u32,
    /// Start the session with `--pad-frames`, so that frames have the size
    /// the bitrate allows.
    #[arg(long)]
    pad_frames: bool,
    /// The session's `--pacing`.
    #[arg(long)]
    pacing: Option<f32>,
    /// The session's `--bitrate-mode`.
    #[arg(long, value_name = "MODE", value_parser = ["adaptive", "fixed"])]
    bitrate_mode: Option<String>,
    /// The session's `--min-parity`.
    #[arg(long)]
    min_parity: Option<f32>,
    /// The session's `--max-parity`.
    #[arg(long)]
    max_parity: Option<f32>,
    /// The session's `--foveation`.
    #[arg(long, value_name = "SHARE")]
    foveation: Option<String>,
    /// Make the client send a scripted eye gaze (`kestrel-client --gaze`).
    #[arg(long)]
    gaze: bool,
    /// Make the client send scripted finger curls
    /// (`kestrel-client --finger-curls`).
    #[arg(long)]
    finger_curls: bool,
    /// Directory for the summaries and each run's logs and statistics.
    #[arg(long, default_value = "target/loopback")]
    out: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ServerKind {
    /// `kestrel-session` from `build/session` with `hello_xr` rendering.
    Session,
    /// `kestrel-test-server`, which streams moving test content and does
    /// not pace frames to the client's display.
    TestServer,
}

impl ServerKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Session => "kestrel-session with hello_xr",
            Self::TestServer => "kestrel-test-server",
        }
    }
}

impl Args {
    /// The flags passed on to `kestrel-session`.
    fn session_args(&self) -> Vec<String> {
        let mut flags = Vec::new();
        if self.pad_frames {
            flags.push("--pad-frames".to_owned());
        }
        if let Some(mode) = &self.bitrate_mode {
            flags.extend(["--bitrate-mode".to_owned(), mode.clone()]);
        }
        if let Some(share) = &self.foveation {
            flags.extend(["--foveation".to_owned(), share.clone()]);
        }
        for (flag, value) in [
            ("--pacing", self.pacing),
            ("--min-parity", self.min_parity),
            ("--max-parity", self.max_parity),
        ] {
            if let Some(value) = value {
                flags.extend([flag.to_owned(), value.to_string()]);
            }
        }
        flags
    }
}

fn parse_profile(name: &str) -> Result<Profile, String> {
    Profile::named(name).ok_or_else(|| {
        let names: Vec<_> = Profile::ALL.iter().map(|profile| profile.name).collect();
        format!("no profile {name:?}; the profiles are {}", names.join(", "))
    })
}

pub fn measure(args: impl Iterator<Item = String>) -> Result<()> {
    let args = Args::parse_from(std::iter::once("cargo xtask loopback".to_owned()).chain(args));
    let profiles = if args.profiles.is_empty() {
        Profile::ALL.to_vec()
    } else {
        args.profiles.clone()
    };
    let binaries = Binaries::build(args.server)?;
    let runtime_dir = runtime_dir(args.server)?;
    fs::create_dir_all(&args.out)
        .with_context(|| format!("cannot create {}", args.out.display()))?;
    let session_args = args.session_args();
    if !session_args.is_empty() && args.server != ServerKind::Session {
        bail!("{} needs --server session", session_args.join(" "));
    }
    let setup = Setup {
        server: args.server,
        session_args,
        size: args.size.clone(),
        seconds: args.seconds,
        refresh_hz: REFRESH_HZ,
        commit: commit()?,
    };

    let mut results = Vec::new();
    for profile in &profiles {
        for n in 0..args.runs {
            let seed = args.seed + n;
            let dir = args.out.join(format!("{}-seed{seed}", profile.name));
            if dir.exists() {
                fs::remove_dir_all(&dir)
                    .with_context(|| format!("cannot clear {}", dir.display()))?;
            }
            fs::create_dir_all(&dir)?;
            eprintln!("{}, seed {seed}", profile.name);
            let run = Run {
                args: &args,
                binaries: &binaries,
                runtime_dir: runtime_dir.as_deref(),
                profile,
                seed,
                dir: &dir,
            };
            let result = run.execute()?;
            eprintln!("  {}", result.headline());
            report::write_run(&dir, &result)?;
            results.push(result);
        }
    }
    report::write_summary(&args.out, &setup, &profiles, &results)?;
    eprintln!(
        "wrote {} and {}",
        args.out.join("summary.json").display(),
        args.out.join("summary.md").display()
    );
    Ok(())
}

/// The programs a run starts.
struct Binaries {
    client: PathBuf,
    server: PathBuf,
    /// The runtime manifest `hello_xr` loads, for the session.
    runtime_json: Option<PathBuf>,
}

impl Binaries {
    fn build(server: ServerKind) -> Result<Self> {
        let mut cargo = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        cargo.args(["build", "--release", "-p", "kestrel-client-linux"]);
        if server == ServerKind::TestServer {
            cargo.args(["-p", "kestrel-test-server"]);
        }
        run(&mut cargo)?;
        let release = target_dir().join("release");
        let client = release.join("kestrel-client");
        match server {
            ServerKind::TestServer => Ok(Self {
                client,
                server: release.join("kestrel-test-server"),
                runtime_json: None,
            }),
            ServerKind::Session => {
                let build = workspace_root().join("build/session");
                if !build.join("build.ninja").exists() {
                    bail!(
                        "{} is not configured; run `cmake -S server/monado -B build/session -G \
                         Ninja` first",
                        build.display()
                    );
                }
                run(Command::new("cmake").arg("--build").arg(&build))?;
                Ok(Self {
                    client,
                    server: build.join("kestrel-session"),
                    runtime_json: Some(build.join("openxr_kestrel-dev.json")),
                })
            }
        }
    }
}

/// `$XDG_RUNTIME_DIR`, which holds Monado's IPC socket for the session.
fn runtime_dir(server: ServerKind) -> Result<Option<PathBuf>> {
    if server != ServerKind::Session {
        return Ok(None);
    }
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .context("set XDG_RUNTIME_DIR to a short directory of its own for Monado's IPC socket")?;
    let socket = dir.join(IPC_SOCKET);
    if socket.as_os_str().len() >= 108 {
        bail!(
            "{} is too long for a socket path; use a shorter XDG_RUNTIME_DIR",
            socket.display()
        );
    }
    Ok(Some(dir))
}

fn commit() -> Result<String> {
    let output = Command::new("git")
        .args(["describe", "--always", "--dirty"])
        .current_dir(workspace_root())
        .output()
        .context("cannot run `git`")?;
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// One stream through one profile.
struct Run<'a> {
    args: &'a Args,
    binaries: &'a Binaries,
    runtime_dir: Option<&'a Path>,
    profile: &'a Profile,
    seed: u64,
    dir: &'a Path,
}

impl Run<'_> {
    fn execute(&self) -> Result<RunResult> {
        let load_average = load_average();
        let server_tcp = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), free_tcp_port()?);
        let server_udp = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), free_udp_port()?);
        let client_udp = free_udp_port()?;

        let udp = UdpProxy::new(self.seed).context("cannot bind the UDP relay")?;
        udp.set_downstream(self.profile.downstream);
        udp.set_upstream(self.profile.upstream);
        udp.set_server(server_udp);
        udp.set_client(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), client_udp));
        let tcp = TcpProxy::new(server_tcp).context("cannot bind the TCP relay")?;

        let keys = self.dir.join("keys");
        let server_keys = ServerKeys::open(&keys)?;
        let client_keys = ClientKeys::open(&keys)?;
        server_keys.add_headset(client_keys.public_key(), None)?;
        client_keys.add_server(&tcp.addr().to_string(), None, server_keys.public_key())?;

        if let Some(dir) = self.runtime_dir {
            remove_stale_socket(&dir.join(IPC_SOCKET))?;
        }
        let mut server = Process::spawn(
            "server",
            self.server_command(server_tcp, server_udp, udp.client_side().port()),
            &self.dir.join("server.log"),
            false,
        )?;
        let frames = self.args.seconds * REFRESH_HZ;
        let stats = self.dir.join("stats.jsonl");
        let mut client = Command::new(&self.binaries.client);
        client
            .env("KESTREL_CONFIG_DIR", &keys)
            .arg(tcp.addr().to_string())
            .args(["--headless", "--no-audio", "--motion"])
            .args(["--frames", &frames.to_string()])
            .arg("--stats-json")
            .arg(&stats)
            .args(["--view-size", &self.args.size])
            .args(["--udp-port", &client_udp.to_string()])
            .args([
                "--advertise-udp-port",
                &udp.server_side().port().to_string(),
            ]);
        if self.args.finger_curls {
            client.arg("--finger-curls");
        }
        if self.args.gaze {
            client.arg("--gaze");
        }
        let mut client = Process::spawn("client", client, &self.dir.join("client.log"), false)?;
        let mut app = match self.runtime_dir {
            Some(dir) => Some(self.start_app(dir, &mut client)?),
            None => None,
        };

        let deadline = Instant::now() + STARTUP + Duration::from_secs(self.args.seconds.into());
        let client_status = loop {
            if let Some(status) = client.try_wait()? {
                break Some(status);
            }
            if Instant::now() > deadline {
                eprintln!("  the client did not finish in time; stopping it");
                break None;
            }
            thread::sleep(Duration::from_millis(100));
        };
        // The client's `Close` ends the session, and the session ends the
        // app. The test server serves until it is stopped.
        client.stop(EXIT_GRACE)?;
        if let Some(app) = &mut app {
            app.stop(EXIT_GRACE)?;
        }
        server.stop(match self.args.server {
            ServerKind::Session => EXIT_GRACE,
            ServerKind::TestServer => Duration::ZERO,
        })?;

        let records = fs::read_to_string(&stats)
            .with_context(|| format!("the client wrote no {}", stats.display()))?;
        let server_log = fs::read_to_string(self.dir.join("server.log"))?;
        Ok(RunResult::new(
            self.profile.name,
            self.seed,
            load_average,
            client_status.and_then(|status| status.code()),
            &records,
            &server_log,
            [udp.downstream_stats(), udp.upstream_stats()],
        ))
    }

    fn server_command(&self, tcp: SocketAddr, udp: SocketAddr, advertised: u16) -> Command {
        let mut command = Command::new(&self.binaries.server);
        command
            .env("KESTREL_CONFIG_DIR", self.dir.join("keys"))
            .args(["--listen", &tcp.to_string()])
            .args(["--udp-port", &udp.port().to_string()])
            .args(["--advertise-udp-port", &advertised.to_string()]);
        if self.args.server == ServerKind::Session {
            command.args(self.args.session_args());
        }
        if self.args.server == ServerKind::TestServer {
            command
                .args(["--size", &self.args.size])
                .args(["--refresh", &REFRESH_HZ.to_string()])
                .args(["--bitrate", &self.args.bitrate.to_string()]);
        }
        command
    }

    /// Starts `hello_xr` once the session has a headset and has created its
    /// IPC socket.
    fn start_app(&self, runtime_dir: &Path, client: &mut Process) -> Result<Process> {
        let socket = runtime_dir.join(IPC_SOCKET);
        let deadline = Instant::now() + STARTUP;
        while !socket.exists() {
            if client.try_wait()?.is_some() {
                bail!(
                    "the client exited before the session started; see {}",
                    self.dir.join("client.log").display()
                );
            }
            if Instant::now() > deadline {
                bail!("the session created no {} in time", socket.display());
            }
            thread::sleep(Duration::from_millis(100));
        }
        let runtime_json = self
            .binaries
            .runtime_json
            .as_ref()
            .context("the session has a runtime manifest")?;
        let mut app = Command::new("hello_xr");
        app.env("XR_RUNTIME_JSON", runtime_json)
            .args(["-g", "Vulkan2", "-ff", "Hmd", "-vc", "Stereo"]);
        // `hello_xr` quits on any input or end of file on standard input.
        Process::spawn("hello_xr", app, &self.dir.join("app.log"), true)
    }
}

/// The 1-minute load average, from `/proc/loadavg`.
fn load_average() -> Option<f64> {
    fs::read_to_string("/proc/loadavg")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn free_tcp_port() -> Result<u16> {
    Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

fn free_udp_port() -> Result<u16> {
    Ok(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?
        .local_addr()?
        .port())
}

/// Removes the IPC socket a killed session left behind, which would make
/// the next session fail to bind it.
fn remove_stale_socket(socket: &Path) -> Result<()> {
    match fs::remove_file(socket) {
        Ok(()) => {
            eprintln!("  removed a stale {}", socket.display());
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot remove {}", socket.display())),
    }
}

/// A child process with its output in a log file. Dropping it stops it.
struct Process {
    name: &'static str,
    child: Child,
    /// Held open for programs that quit when their input ends.
    stdin: Option<ChildStdin>,
}

impl Process {
    fn spawn(
        name: &'static str,
        mut command: Command,
        log: &Path,
        keep_stdin: bool,
    ) -> Result<Self> {
        let log = File::create(log)?;
        let mut child = command
            .stdin(if keep_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| {
                format!("cannot start {name} ({})", command.get_program().display())
            })?;
        let stdin = child.stdin.take();
        Ok(Self { name, child, stdin })
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    /// Closes its input and waits `grace` for it to exit, then sends
    /// SIGTERM, then SIGKILL.
    fn stop(&mut self, grace: Duration) -> Result<()> {
        self.stdin = None;
        if self.wait_for(grace)? {
            return Ok(());
        }
        if !grace.is_zero() {
            eprintln!("  stopping {}", self.name);
        }
        let pid = Pid::from_raw(i32::try_from(self.child.id())?);
        // The process may exit between the check and the signal.
        let _ = kill(pid, Signal::SIGTERM);
        if self.wait_for(EXIT_GRACE)? {
            return Ok(());
        }
        eprintln!("  killing {}", self.name);
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    fn wait_for(&mut self, time: Duration) -> Result<bool> {
        let deadline = Instant::now() + time;
        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                return Ok(true);
            }
            thread::sleep(Duration::from_millis(50));
        }
        Ok(false)
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
