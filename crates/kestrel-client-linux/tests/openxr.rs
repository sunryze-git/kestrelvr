//! Runs `kestrel-client --openxr` against `kestrel-test-server`, with
//! Monado's service as the OpenXR runtime: a simulated headset and
//! controllers, and the null compositor, which accepts frames without
//! showing them.
//!
//! The test is ignored by default: it needs a GPU with Vulkan Video H.265
//! encode and `monado-service` on `PATH`, both of which the dev shell has.
//! Run it with
//! `cargo nextest run -p kestrel-client-linux --run-ignored only -E 'binary(openxr)'`.

use std::fs;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use kestrel_test_server::{Config, Report, TestServer};
use kestrel_transport::{ClientKeys, ServerKeys};

const FRAMES: u32 = 60;
const TIMEOUT: Duration = Duration::from_secs(60);

/// A `monado-service` in its own runtime directory, stopped on drop.
struct Monado {
    child: Child,
    runtime_dir: PathBuf,
    manifest: PathBuf,
}

impl Monado {
    fn start() -> Self {
        let service = which("monado-service");
        let manifest = service
            .parent()
            .and_then(Path::parent)
            .expect("monado-service lives in a bin directory")
            .join("share/openxr/1/openxr_monado.json");
        assert!(manifest.exists(), "{} is missing", manifest.display());
        // Short, because the IPC socket path must stay under 108 bytes.
        let runtime_dir = PathBuf::from(format!("/tmp/kvr-test-{}", std::process::id()));
        fs::create_dir_all(&runtime_dir).expect("the runtime directory can be created");
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700))
            .expect("the runtime directory can be made private");
        let child = Command::new(service)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("XRT_COMPOSITOR_NULL", "1")
            .env("SIMULATED_ENABLE", "1")
            .env("SIMULATED_LEFT", "simple")
            .env("SIMULATED_RIGHT", "simple")
            // The service watches stdin and stops on EOF.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("monado-service starts");
        let monado = Self {
            child,
            runtime_dir,
            manifest,
        };
        let socket = monado.runtime_dir.join("monado_comp_ipc");
        let deadline = Instant::now() + TIMEOUT;
        while !socket.exists() {
            assert!(Instant::now() < deadline, "monado-service did not start");
            thread::sleep(Duration::from_millis(50));
        }
        monado
    }
}

impl Drop for Monado {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.runtime_dir);
    }
}

fn which(program: &str) -> PathBuf {
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(program))
                .find(|candidate| candidate.is_file())
        })
        .unwrap_or_else(|| panic!("{program} is not on PATH; run the test in the dev shell"))
}

/// A binary PPM's width and height.
fn size(ppm: &[u8]) -> (usize, usize) {
    let mut header = ppm.splitn(4, u8::is_ascii_whitespace);
    assert_eq!(header.next(), Some(&b"P6"[..]));
    (parse(header.next()), parse(header.next()))
}

/// The mean of each colour channel of a binary PPM.
fn mean_rgb(ppm: &[u8]) -> [f64; 3] {
    let (width, height) = size(ppm);
    let pixels = &ppm[ppm.len() - width * height * 3..];
    let mut sums = [0.0; 3];
    for pixel in pixels.as_chunks::<3>().0 {
        for (sum, value) in sums.iter_mut().zip(pixel) {
            *sum += f64::from(*value);
        }
    }
    #[expect(clippy::cast_precision_loss, reason = "pixel counts are small")]
    sums.map(|sum| sum / (width * height) as f64)
}

/// Reads a pipe to its end on a thread, so a chatty client never blocks on it.
fn drain(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut text = String::new();
        let _ = pipe.read_to_string(&mut text);
        text
    })
}

fn parse(field: Option<&[u8]>) -> usize {
    std::str::from_utf8(field.expect("the PPM header has the field"))
        .expect("the header is ASCII")
        .parse()
        .expect("the field is a number")
}

fn assert_headset_views_and_tracking(report: &Report) {
    let fovs = report
        .eye_fovs
        .expect("the headset sent both fields of view");
    for fov in fovs {
        assert!(fov.angle_left < fov.angle_right && fov.angle_down < fov.angle_up);
    }
    assert!(
        matches!(report.ipd_micrometers, Some(30_000..=100_000)),
        "the simulated headset tracks both eyes"
    );
    assert!(report.head_poses > 0, "no head poses reached the server");
    assert!(
        report.controller_poses > 0,
        "no controller poses reached the server"
    );
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode and monado-service"]
fn presents_the_stream_through_openxr() {
    let monado = Monado::start();
    // The client runs with its own key store; the server knows its key.
    let dirs = [
        tempfile::tempdir().expect("temporary directory"),
        tempfile::tempdir().expect("temporary directory"),
    ];
    let server_keys = ServerKeys::open(dirs[0].path()).expect("server keys");
    let client_keys = ClientKeys::open(dirs[1].path()).expect("client keys");
    server_keys
        .add_headset(client_keys.public_key(), None)
        .expect("headset stored");
    let server_public_key = server_keys.public_key();
    let (addresses, server_address) = mpsc::channel();
    let (widths, eye_width) = mpsc::channel();
    let server = thread::spawn(move || {
        let config = Config::new(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0), server_keys);
        widths
            .send(config.width as usize)
            .expect("the test waits for the width");
        let mut server = TestServer::bind(config).expect("a GPU with H.265 encode");
        addresses
            .send(server.local_addr())
            .expect("the test waits for the address");
        server.serve().expect("the session runs")
    });
    let address = server_address
        .recv_timeout(TIMEOUT)
        .expect("the server starts");
    client_keys
        .add_server(&address.to_string(), None, server_public_key)
        .expect("server stored");
    let snapshots = monado.runtime_dir.join("snapshots");
    fs::create_dir(&snapshots).expect("the snapshot directory can be created");

    let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-client"))
        .env("KESTREL_CONFIG_DIR", dirs[1].path())
        .arg(address.to_string())
        .args([
            "--openxr",
            "--no-audio",
            "--frames",
            &FRAMES.to_string(),
            "--snapshot",
        ])
        .arg(&snapshots)
        .env("XDG_RUNTIME_DIR", &monado.runtime_dir)
        .env("XR_RUNTIME_JSON", &monado.manifest)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the client starts");
    let stdout = drain(child.stdout.take().expect("stdout is piped"));
    let stderr = drain(child.stderr.take().expect("stderr is piped"));
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().expect("the client can be waited for") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the client did not finish within {TIMEOUT:?}");
        }
        thread::sleep(Duration::from_millis(50));
    };
    let report = server.join().expect("the server thread");
    let stdout = stdout.join().expect("the stdout reader");
    let stderr = stderr.join().expect("the stderr reader");
    eprintln!("{stdout}{stderr}\nserver: {report:?}");

    assert!(status.success(), "the client failed");
    assert!(stdout.contains("missing frames: 0 left, 0 right"));
    assert_headset_views_and_tracking(&report);

    // The test server tints the left eye red-ward and the right eye blue-ward;
    // the snapshots are read back from the swapchains.
    let [left, right] = ["left.ppm", "right.ppm"]
        .map(|name| fs::read(snapshots.join(name)).expect("the snapshot exists"));
    // The simulated headset recommends 320x240 and allows the stream's width, but not its
    // height.
    let eye_width = eye_width.recv().expect("the server sent its eye width");
    assert_eq!(size(&left).0, eye_width, "the left swapchain's width");
    assert_eq!(size(&right), size(&left));
    let [left_red, _, left_blue] = mean_rgb(&left);
    let [right_red, _, right_blue] = mean_rgb(&right);
    eprintln!("left mean red {left_red:.1} blue {left_blue:.1}");
    eprintln!("right mean red {right_red:.1} blue {right_blue:.1}");
    assert!(
        left_red - left_blue > right_red - right_blue + 20.0,
        "the left eye's red minus blue does not exceed the right eye's"
    );
}
