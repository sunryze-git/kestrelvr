//! Runs `kestrel-client --headless` against `kestrel-test-server` on
//! 127.0.0.1, through relays that can drop datagrams.
//!
//! The tests are ignored by default: the test server encodes on the GPU, so
//! they need a GPU with Vulkan Video H.265 encode. Run them in the dev shell
//! with `cargo nextest run -p kestrel-client-linux --run-ignored only`.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use kestrel_netsim::{Impairment, TcpProxy, UdpProxy};
use kestrel_proto::control::Codec;
use kestrel_test_server::{Config, Report, TestServer};
use kestrel_transport::{ClientKeys, Eye, ServerKeys};
use serde_json::Value;

const FRAMES: u32 = 450;
const TIMEOUT: Duration = Duration::from_secs(60);

struct Run {
    output: Output,
    records: Vec<Value>,
    report: Report,
}

impl Run {
    fn eye(&self, eye: &str) -> Vec<&Value> {
        self.records
            .iter()
            .filter(|record| record["eye"] == eye)
            .collect()
    }

    fn outcome(&self, eye: &str, frame: u32) -> Option<&str> {
        self.eye(eye)
            .into_iter()
            .find(|record| record["frame"] == frame)
            .and_then(|record| record["outcome"].as_str())
    }

    /// The transport's counts of `eye` at the end of the run.
    fn reassembly(&self, eye: &str) -> &Value {
        let last = self
            .records
            .iter()
            .rfind(|record| record.get("reassembly").is_some())
            .expect("the client wrote its reassembly counts");
        &last["reassembly"][eye]
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
    }
}

/// Streams `FRAMES` frames per eye with `loss` in each direction and
/// returns what both sides saw.
fn run(seed: u64, loss: f64, corrupt_frame: Option<u32>) -> Run {
    run_with(seed, loss, corrupt_frame, TenBit::default())
}

/// Whether the server offers 10-bit, and the client's saved codec choice.
#[derive(Clone, Copy, Default)]
struct TenBit {
    server: bool,
    /// The `codec` of the client's `stream-settings.json`.
    client_choice: Option<&'static str>,
}

fn run_with(seed: u64, loss: f64, corrupt_frame: Option<u32>, ten_bit: TenBit) -> Run {
    let udp = UdpProxy::new(seed).expect("UDP relay binds");
    let impairment = Impairment {
        loss,
        ..Impairment::default()
    };
    udp.set_upstream(impairment);
    udp.set_downstream(impairment);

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
    save_codec_choice(dirs[1].path(), ten_bit.client_choice);

    let (addresses, server_addresses) = mpsc::channel();
    let advertised = udp.client_side().port();
    let server = thread::spawn(move || {
        let mut config = Config::new(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0), server_keys);
        config.advertised_udp_port = Some(advertised);
        config.corrupt_frame = corrupt_frame;
        config.ten_bit = ten_bit.server;
        let mut server = TestServer::bind(config).expect("a GPU with H.265 encode");
        addresses
            .send((server.local_addr(), server.udp_addr()))
            .expect("the test waits for the addresses");
        server.serve().expect("the session runs")
    });
    let (tcp_target, server_udp) = server_addresses
        .recv_timeout(TIMEOUT)
        .expect("the server starts");
    udp.set_server(server_udp);
    let tcp = TcpProxy::new(tcp_target).expect("TCP relay binds");
    client_keys
        .add_server(&tcp.addr().to_string(), None, server_public_key)
        .expect("server stored");

    let client_port = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .and_then(|socket| socket.local_addr())
        .expect("a free UDP port")
        .port();
    udp.set_client(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), client_port));

    let stats = std::env::temp_dir().join(format!(
        "kestrel-client-loopback-{}-{seed}.jsonl",
        std::process::id()
    ));
    let mut child = Command::new(env!("CARGO_BIN_EXE_kestrel-client"))
        .env("KESTREL_CONFIG_DIR", dirs[1].path())
        .arg(tcp.addr().to_string())
        .args([
            "--headless",
            "--no-audio",
            "--motion",
            "--frames",
            &FRAMES.to_string(),
        ])
        .arg("--stats-json")
        .arg(&stats)
        .args(["--udp-port", &client_port.to_string()])
        .args([
            "--advertise-udp-port",
            &udp.server_side().port().to_string(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the client starts");
    let deadline = Instant::now() + TIMEOUT;
    while child
        .try_wait()
        .expect("the client can be waited for")
        .is_none()
    {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("the client did not finish within {TIMEOUT:?}");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().expect("the client output");
    let report = server.join().expect("the server thread");
    let records = std::fs::read_to_string(&stats)
        .expect("the client wrote its stats")
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect();
    std::fs::remove_file(&stats).expect("the stats file can be removed");
    eprintln!(
        "{}{}\nserver: {report:?}",
        output.stdout.escape_ascii(),
        String::from_utf8_lossy(&output.stderr)
    );
    Run {
        output,
        records,
        report,
    }
}

/// Saves `codec` as the client's choice in its config directory `dir`.
fn save_codec_choice(dir: &std::path::Path, codec: Option<&str>) {
    if let Some(codec) = codec {
        std::fs::write(
            dir.join("stream-settings.json"),
            format!("{{\"codec\": \"{codec}\"}}"),
        )
        .expect("the client's settings file is written");
    }
}

/// Frames of `eye` among the first `FRAMES` that were decoded.
fn decoded(run: &Run, eye: &str) -> usize {
    run.eye(eye)
        .into_iter()
        .filter(|record| {
            record["frame"]
                .as_u64()
                .is_some_and(|frame| frame < FRAMES.into())
        })
        .filter(|record| matches!(record["outcome"].as_str(), Some("presented" | "superseded")))
        .count()
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode"]
fn decodes_and_presents_every_frame_without_loss() {
    let run = run(1, 0.0, None);
    assert!(run.output.status.success(), "{}", run.stdout());
    assert!(run.stdout().contains("missing frames: 0 left, 0 right"));
    for eye in ["left", "right"] {
        assert_eq!(decoded(&run, eye), FRAMES as usize, "{eye}");
        let presented: Vec<_> = run
            .eye(eye)
            .into_iter()
            .filter(|record| record["outcome"] == "presented")
            .collect();
        // Server and client tick at 90 Hz on separate timers. When their
        // phases nearly match, about one frame in ten is replaced before it
        // is shown.
        assert!(
            presented.len() * 4 >= FRAMES as usize * 3,
            "{eye}: {}",
            presented.len()
        );
        for record in presented {
            for stage in [
                "first_shard_received",
                "reassembled",
                "decode_start",
                "decode_end",
                "composited",
                "displayed",
            ] {
                assert!(record[stage].is_i64(), "{eye} {stage} missing in {record}");
            }
        }
        let reassembly = run.reassembly(eye);
        assert!(
            reassembly["complete"].as_u64() >= Some(FRAMES.into()),
            "{eye}: {reassembly}"
        );
        assert_eq!(reassembly["recovered"], 0, "{eye}: {reassembly}");
        assert_eq!(reassembly["lost"], 0, "{eye}: {reassembly}");
    }
    assert_eq!(run.report.idr_requests, []);
    assert!(run.report.head_poses > 0);
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode"]
fn streams_ten_bit_where_both_sides_have_it_and_the_client_does_not_ask_for_eight() {
    let cases = [
        (false, None, Codec::H265),
        (true, None, Codec::H265TenBit),
        (true, Some("h265-10bit"), Codec::H265TenBit),
        (true, Some("h265"), Codec::H265),
    ];
    for (seed, (server, client_choice, codec)) in (10..).zip(cases) {
        let run = run_with(
            seed,
            0.0,
            None,
            TenBit {
                server,
                client_choice,
            },
        );
        assert!(run.output.status.success(), "{}", run.stdout());
        assert_eq!(run.report.codec, codec, "{server} {client_choice:?}");
        for eye in ["left", "right"] {
            assert_eq!(decoded(&run, eye), FRAMES as usize, "{eye}");
        }
    }
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode"]
fn recovers_from_two_percent_loss() {
    let run = run(2, 0.02, None);
    for eye in ["left", "right"] {
        let decoded = decoded(&run, eye);
        assert!(
            decoded * 100 >= FRAMES as usize * 95,
            "{eye}: {decoded} decoded"
        );
        // Whatever was lost, the stream is decoding again at the end.
        let last = run
            .eye(eye)
            .into_iter()
            .filter_map(|record| record["frame"].as_u64())
            .max()
            .expect("records");
        let tail_decoded = (last - 10..=last)
            .filter(|&frame| {
                matches!(
                    run.outcome(eye, u32::try_from(frame).expect("small")),
                    Some("presented" | "superseded")
                )
            })
            .count();
        assert!(
            tail_decoded >= 8,
            "{eye}: {tail_decoded} of the last 11 decoded"
        );
        let reassembly = run.reassembly(eye);
        assert!(
            reassembly["recovered"].as_u64() >= Some(10),
            "{eye}: {reassembly}"
        );
    }
    // Every keyframe request was answered with a later keyframe of that eye.
    assert!(!run.report.idr_requests.is_empty(), "no loss was recovered");
    for &(eye, requested) in &run.report.idr_requests {
        let requested = requested.unwrap_or(0);
        assert!(
            run.report
                .keyframes
                .iter()
                .any(|&(keyframe_eye, index)| keyframe_eye == eye && index > requested),
            "{eye:?} request for {requested} unanswered"
        );
    }
}

#[test]
#[ignore = "needs a GPU with Vulkan Video H.265 encode"]
fn keyframe_request_recovers_from_a_corrupt_frame() {
    let corrupt = 100;
    let run = run(3, 0.0, Some(corrupt));
    assert_eq!(run.report.corrupted, Some(corrupt));
    assert!(
        run.report
            .idr_requests
            .contains(&(Eye::Left, Some(corrupt))),
        "{:?}",
        run.report.idr_requests
    );
    assert_eq!(run.outcome("left", corrupt), Some("undecodable"));

    let recovered = run
        .eye("left")
        .into_iter()
        .find(|record| {
            record["keyframe"] == true
                && record["frame"]
                    .as_u64()
                    .is_some_and(|frame| frame > corrupt.into())
                && matches!(record["outcome"].as_str(), Some("presented" | "superseded"))
        })
        .expect("a keyframe after the corrupt frame");
    let recovered_at = recovered["frame"].as_u64().expect("frame index");
    assert!(
        recovered_at <= u64::from(corrupt) + 5,
        "recovered only at frame {recovered_at}"
    );
    let missing_left = (FRAMES as usize) - decoded(&run, "left");
    assert_eq!(missing_left as u64, recovered_at - u64::from(corrupt));
    assert_eq!(decoded(&run, "right"), FRAMES as usize);

    // The client reports the missing frames through its exit status.
    assert!(!run.output.status.success());
    assert!(
        run.stdout()
            .contains(&format!("missing frames: {missing_left} left, 0 right")),
        "{}",
        run.stdout()
    );
}
