//! Whether a SlimeVR server answers where the session looks for it
//! (docs/slimevr.md, "Sockets"), which server it is, and for the rewrite
//! whether its driver setting is on.

use std::collections::HashMap;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use kestrel_solarxr::socket::{INPUT_SOCKET, RPC_SOCKET, SocketDirs};
use kestrel_solarxr::{DriverSetting, driver_setting};

use crate::{Check, Environment};

const ID: &str = "slimevr";
const TITLE: &str = "SlimeVR";
const START: &str = "Start the SlimeVR server. The session finds it within a few seconds.";

/// How long the rewrite has to offer a handshake, and then to answer what
/// its driver setting is.
const REWRITE_WAITS: (Duration, Duration) = (Duration::from_secs(1), Duration::from_secs(1));

/// What the socket search found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// `SlimeVRRpc` and the `SlimeVRInput` next to it answer.
    Server21(PathBuf),
    /// `SlimeVRRpc` answers alone and speaks as the rewrite, with its driver
    /// setting on or off.
    Rewrite { path: PathBuf, driver: bool },
    /// `SlimeVRRpc` answers alone, but says nothing the client can read.
    Unsupported(PathBuf),
    /// Nothing answers, but this `SlimeVRRpc` file exists.
    Leftover(PathBuf),
    /// Nothing answers in these directories.
    Nothing(Vec<PathBuf>),
}

pub fn check(environment: &Environment, settings: Option<&HashMap<String, String>>) -> Check {
    let enabled = settings
        .and_then(|settings| settings.get("slimevr"))
        .map(|value| value == "on");
    assess(enabled, &detect(&socket_dirs(environment), REWRITE_WAITS))
}

fn socket_dirs(environment: &Environment) -> SocketDirs {
    SocketDirs {
        slimevr_socket_dir: environment.slimevr_socket_dir.clone(),
        xdg_runtime_dir: environment.xdg_runtime_dir.clone(),
        xdg_data_home: environment.xdg_data_home.clone(),
        home: environment.home.clone(),
    }
}

// Server 21 deletes its socket files only on a clean exit, so only an
// accepted connection counts. Its `SlimeVRInput` accepts one client at a time
// and queues the next behind the session's feeder. A connection to it still
// succeeds from the listen backlog, so this closes it at once, as server 21's
// own check for a socket in use does (`SocketUtils.isSocketInUse`), and server
// 21 drops it when it gets to it. A left-over file refuses the connection.
// The rewrite is asked for its driver setting and never for a handshake,
// which would take the driver name from a running session and move bones in
// the rewrite's routing.
fn detect(dirs: &SocketDirs, waits: (Duration, Duration)) -> Found {
    let candidates = dirs.candidates();
    let mut leftover = None;
    for dir in &candidates {
        let rpc = dir.join(RPC_SOCKET);
        if let Ok(stream) = UnixStream::connect(&rpc) {
            if UnixStream::connect(dir.join(INPUT_SOCKET)).is_ok() {
                return Found::Server21(rpc);
            }
            return match driver_setting(&stream, waits.0, waits.1) {
                Ok(DriverSetting::On) => Found::Rewrite {
                    path: rpc,
                    driver: true,
                },
                Ok(DriverSetting::Off) => Found::Rewrite {
                    path: rpc,
                    driver: false,
                },
                Ok(DriverSetting::Unknown) | Err(_) => Found::Unsupported(rpc),
            };
        }
        if leftover.is_none() && fs::symlink_metadata(&rpc).is_ok() {
            leftover = Some(rpc);
        }
    }
    leftover.map_or(Found::Nothing(candidates), Found::Leftover)
}

/// Only older daemons have a tracker switch. A missing local server is normal otherwise.
fn assess(enabled: Option<bool>, found: &Found) -> Check {
    match (found, enabled) {
        (Found::Unsupported(path), _) => Check::warn(
            ID,
            TITLE,
            format!(
                "the SlimeVR server at {} speaks a protocol KestrelVR does not support",
                path.display()
            ),
            "Run SlimeVR Server v21, or the server rewrite at commit 06a54e1, whose protocol \
             KestrelVR speaks.",
        ),
        (Found::Rewrite { path, driver: true }, Some(false)) => Check::warn(
            ID,
            TITLE,
            format!(
                "the SlimeVR server rewrite answers at {}, but the slimevr setting is off",
                path.display()
            ),
            "To give apps its trackers, run: kestrel config set slimevr on.",
        ),
        (Found::Rewrite { path, driver: true }, _) => Check::pass(
            ID,
            TITLE,
            format!(
                "the rewrite answers at {}, with its driver setting on",
                path.display()
            ),
        ),
        (
            Found::Rewrite {
                path,
                driver: false,
            },
            Some(true) | None,
        ) => Check::warn(
            ID,
            TITLE,
            format!(
                "the SlimeVR server rewrite at {} has its driver setting off",
                path.display()
            ),
            "In SlimeVR, turn on Enable under Settings, SteamVR / Monado.",
        ),
        (Found::Server21(path), Some(false)) => Check::warn(
            ID,
            TITLE,
            format!(
                "SlimeVR server 21 answers at {}, but the slimevr setting is off",
                path.display()
            ),
            "To give apps its trackers, run: kestrel config set slimevr on.",
        ),
        (Found::Server21(path), _) => Check::pass(
            ID,
            TITLE,
            format!("server 21 answers at {}", path.display()),
        ),
        (_, Some(false)) => Check::pass(ID, TITLE, "the slimevr setting is off"),
        (_, None) => Check::pass(ID, TITLE, "no SlimeVR server answers"),
        (Found::Leftover(path), Some(true)) => Check::warn(
            ID,
            TITLE,
            format!("{} is left over and nothing answers", path.display()),
            START,
        ),
        (Found::Nothing(tried), Some(true)) if tried.is_empty() => Check::warn(
            ID,
            TITLE,
            "HOME and XDG_RUNTIME_DIR are not set, so the SlimeVR sockets cannot be found",
            "Run kestrel from a desktop session, where XDG_RUNTIME_DIR is set.",
        ),
        (Found::Nothing(tried), Some(true)) => {
            let tried: Vec<String> = tried.iter().map(|dir| dir.display().to_string()).collect();
            Check::warn(
                ID,
                TITLE,
                format!("no SlimeVR server answers at {}", tried.join(", ")),
                START,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;
    use std::path::Path;
    use std::thread::{self, JoinHandle};

    use kestrel_solarxr::frame::{FrameReader, RECEIVE_LIMIT, write_frame};

    use super::*;
    use crate::Status;

    /// SolarXR bundles that `flatc` built from the rewrite's schema.
    const HANDSHAKE_AVAILABLE: &[u8] =
        include_bytes!("../../kestrel-solarxr/fixtures/rewrite/handshake_available.bin");
    /// A `DriverSettingsResponse` with the setting off, in reply to `tx_id` 1.
    const DRIVER_SETTINGS_OFF: &[u8] =
        include_bytes!("../../kestrel-solarxr/fixtures/rewrite/driver_settings_off.bin");

    /// For a server that says nothing, how long to wait for it.
    const SHORT: Duration = Duration::from_millis(50);
    /// For a server that answers, how long it may take.
    const PATIENCE: Duration = Duration::from_secs(5);
    const SILENT: (Duration, Duration) = (SHORT, SHORT);

    /// A stand-in for the rewrite that accepts one connection, sends
    /// `greeting`, and answers the first frame it gets with `answer`. It
    /// returns the number of frames it got before the connection closed.
    fn rewrite(
        listener: UnixListener,
        greeting: &'static [u8],
        answer: &'static [u8],
    ) -> JoinHandle<usize> {
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            if !greeting.is_empty() {
                write_frame(&mut stream, greeting, RECEIVE_LIMIT).unwrap();
            }
            let mut frames = FrameReader::new(stream.try_clone().unwrap(), RECEIVE_LIMIT);
            let mut received = 0;
            while frames.read_frame().is_ok_and(|frame| frame.is_some()) {
                received += 1;
                if received == 1 && !answer.is_empty() {
                    write_frame(&mut stream, answer, RECEIVE_LIMIT).unwrap();
                }
            }
            received
        })
    }

    fn dirs(runtime: &Path) -> SocketDirs {
        SocketDirs {
            xdg_runtime_dir: Some(runtime.to_owned()),
            ..SocketDirs::default()
        }
    }

    #[test]
    fn server_21_serves_rpc_and_input() {
        let dir = tempfile::tempdir().unwrap();
        let _rpc = UnixListener::bind(dir.path().join(RPC_SOCKET)).unwrap();
        let _input = UnixListener::bind(dir.path().join(INPUT_SOCKET)).unwrap();
        assert_eq!(
            detect(&dirs(dir.path()), SILENT),
            Found::Server21(dir.path().join(RPC_SOCKET))
        );
    }

    #[test]
    fn the_rewrite_offers_a_handshake_and_gets_none() {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join(RPC_SOCKET)).unwrap();
        let server = rewrite(listener, HANDSHAKE_AVAILABLE, &[]);
        assert_eq!(
            detect(&dirs(dir.path()), (PATIENCE, PATIENCE)),
            Found::Rewrite {
                path: dir.path().join(RPC_SOCKET),
                driver: true
            }
        );
        assert_eq!(server.join().unwrap(), 0, "frames sent to the rewrite");
    }

    #[test]
    fn the_rewrite_says_when_its_driver_setting_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let listener = UnixListener::bind(dir.path().join(RPC_SOCKET)).unwrap();
        let server = rewrite(listener, &[], DRIVER_SETTINGS_OFF);
        assert_eq!(
            detect(&dirs(dir.path()), (SHORT, PATIENCE)),
            Found::Rewrite {
                path: dir.path().join(RPC_SOCKET),
                driver: false
            }
        );
        assert_eq!(server.join().unwrap(), 1, "only the DriverSettingsRequest");
    }

    #[test]
    fn a_left_over_input_file_next_to_the_rewrite_is_not_server_21() {
        let dir = tempfile::tempdir().unwrap();
        drop(UnixListener::bind(dir.path().join(INPUT_SOCKET)).unwrap());
        let listener = UnixListener::bind(dir.path().join(RPC_SOCKET)).unwrap();
        let server = rewrite(listener, &[], DRIVER_SETTINGS_OFF);
        assert_eq!(
            detect(&dirs(dir.path()), (SHORT, PATIENCE)),
            Found::Rewrite {
                path: dir.path().join(RPC_SOCKET),
                driver: false
            }
        );
        assert_eq!(server.join().unwrap(), 1, "only the DriverSettingsRequest");
    }

    #[test]
    fn a_server_with_rpc_alone_that_says_nothing_is_unsupported() {
        let dir = tempfile::tempdir().unwrap();
        let _rpc = UnixListener::bind(dir.path().join(RPC_SOCKET)).unwrap();
        assert_eq!(
            detect(&dirs(dir.path()), SILENT),
            Found::Unsupported(dir.path().join(RPC_SOCKET))
        );
    }

    #[test]
    fn a_file_nothing_answers_on_is_left_over() {
        let plain = tempfile::tempdir().unwrap();
        fs::write(plain.path().join(RPC_SOCKET), b"").unwrap();
        assert_eq!(
            detect(&dirs(plain.path()), SILENT),
            Found::Leftover(plain.path().join(RPC_SOCKET))
        );

        let closed = tempfile::tempdir().unwrap();
        drop(UnixListener::bind(closed.path().join(RPC_SOCKET)).unwrap());
        drop(UnixListener::bind(closed.path().join(INPUT_SOCKET)).unwrap());
        assert_eq!(
            detect(&dirs(closed.path()), SILENT),
            Found::Leftover(closed.path().join(RPC_SOCKET))
        );
    }

    #[test]
    fn an_answering_server_wins_over_an_earlier_leftover() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        fs::write(first.path().join(RPC_SOCKET), b"").unwrap();
        let _rpc = UnixListener::bind(second.path().join(RPC_SOCKET)).unwrap();
        let _input = UnixListener::bind(second.path().join(INPUT_SOCKET)).unwrap();
        let dirs = SocketDirs {
            slimevr_socket_dir: Some(first.path().to_owned()),
            ..dirs(second.path())
        };
        assert_eq!(
            detect(&dirs, SILENT),
            Found::Server21(second.path().join(RPC_SOCKET))
        );
    }

    #[test]
    fn nothing_found_lists_the_directories_tried() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = dirs(dir.path());
        assert_eq!(detect(&dirs, SILENT), Found::Nothing(dirs.candidates()));
    }

    #[test]
    fn the_environment_supplies_the_directories() {
        let environment = Environment {
            slimevr_socket_dir: Some("/override".into()),
            xdg_runtime_dir: Some("/run/user/1000".into()),
            xdg_data_home: Some("/data".into()),
            home: Some("/home/user".into()),
            ..Environment::default()
        };
        assert_eq!(
            socket_dirs(&environment),
            SocketDirs {
                slimevr_socket_dir: Some("/override".into()),
                xdg_runtime_dir: Some("/run/user/1000".into()),
                xdg_data_home: Some("/data".into()),
                home: Some("/home/user".into()),
            }
        );
    }

    #[test]
    fn nothing_found_passes_unless_the_setting_is_on() {
        let nothing = Found::Nothing(vec!["/run/user/1000".into()]);
        let leftover = Found::Leftover("/run/user/1000/SlimeVRRpc".into());
        for found in [&nothing, &leftover] {
            let off = assess(Some(false), found);
            assert_eq!(off.status, Status::Pass);
            assert_eq!(off.reason, "the slimevr setting is off");
            let unreachable = assess(None, found);
            assert_eq!(unreachable.status, Status::Pass);
            assert_eq!(unreachable.reason, "no SlimeVR server answers");
        }
    }

    #[test]
    fn nothing_found_warns_while_the_setting_is_on() {
        let nothing = assess(
            Some(true),
            &Found::Nothing(vec![
                "/run/user/1000".into(),
                "/home/user/.local/share/dev.slimevr.SlimeVR".into(),
            ]),
        );
        assert_eq!(nothing.status, Status::Warn);
        assert_eq!(
            nothing.reason,
            "no SlimeVR server answers at /run/user/1000, \
             /home/user/.local/share/dev.slimevr.SlimeVR"
        );
        assert_eq!(
            nothing.fix,
            "Start the SlimeVR server. The session finds it within a few seconds."
        );

        let leftover = assess(
            Some(true),
            &Found::Leftover("/run/user/1000/SlimeVRRpc".into()),
        );
        assert_eq!(leftover.status, Status::Warn);
        assert_eq!(
            leftover.reason,
            "/run/user/1000/SlimeVRRpc is left over and nothing answers"
        );
        assert_eq!(leftover.fix, nothing.fix);

        let nowhere = assess(Some(true), &Found::Nothing(Vec::new()));
        assert_eq!(nowhere.status, Status::Warn);
        assert_eq!(
            nowhere.reason,
            "HOME and XDG_RUNTIME_DIR are not set, so the SlimeVR sockets cannot be found"
        );
        assert_eq!(
            nowhere.fix,
            "Run kestrel from a desktop session, where XDG_RUNTIME_DIR is set."
        );
    }

    #[test]
    fn server_21_passes_unless_the_setting_is_off() {
        let found = Found::Server21("/run/user/1000/SlimeVRRpc".into());
        for enabled in [Some(true), None] {
            let check = assess(enabled, &found);
            assert_eq!(check.status, Status::Pass);
            assert_eq!(
                check.reason,
                "server 21 answers at /run/user/1000/SlimeVRRpc"
            );
            assert_eq!(check.fix, "");
        }
        let off = assess(Some(false), &found);
        assert_eq!(off.status, Status::Warn);
        assert_eq!(
            off.reason,
            "SlimeVR server 21 answers at /run/user/1000/SlimeVRRpc, but the slimevr setting is off"
        );
        assert_eq!(
            off.fix,
            "To give apps its trackers, run: kestrel config set slimevr on."
        );
    }

    #[test]
    fn the_rewrite_passes_with_its_driver_setting_on_unless_the_setting_is_off() {
        let found = Found::Rewrite {
            path: "/run/user/1000/SlimeVRRpc".into(),
            driver: true,
        };
        for enabled in [Some(true), None] {
            let check = assess(enabled, &found);
            assert_eq!(check.status, Status::Pass);
            assert_eq!(
                check.reason,
                "the rewrite answers at /run/user/1000/SlimeVRRpc, with its driver setting on"
            );
            assert_eq!(check.fix, "");
        }
        let off = assess(Some(false), &found);
        assert_eq!(off.status, Status::Warn);
        assert_eq!(
            off.reason,
            "the SlimeVR server rewrite answers at /run/user/1000/SlimeVRRpc, but the slimevr \
             setting is off"
        );
        assert_eq!(
            off.fix,
            "To give apps its trackers, run: kestrel config set slimevr on."
        );
    }

    #[test]
    fn the_rewrite_warns_when_its_driver_setting_is_off() {
        let found = Found::Rewrite {
            path: "/run/user/1000/SlimeVRRpc".into(),
            driver: false,
        };
        for enabled in [Some(true), None] {
            let check = assess(enabled, &found);
            assert_eq!(check.status, Status::Warn);
            assert_eq!(
                check.reason,
                "the SlimeVR server rewrite at /run/user/1000/SlimeVRRpc has its driver setting off"
            );
            assert_eq!(
                check.fix,
                "In SlimeVR, turn on Enable under Settings, SteamVR / Monado."
            );
        }
        let off = assess(Some(false), &found);
        assert_eq!(off.status, Status::Pass);
        assert_eq!(off.reason, "the slimevr setting is off");
    }

    #[test]
    fn a_server_it_cannot_read_warns_whatever_the_setting() {
        let found = Found::Unsupported("/run/user/1000/SlimeVRRpc".into());
        for enabled in [Some(true), Some(false), None] {
            let check = assess(enabled, &found);
            assert_eq!(check.status, Status::Warn);
            assert_eq!(
                check.reason,
                "the SlimeVR server at /run/user/1000/SlimeVRRpc speaks a protocol KestrelVR does \
                 not support"
            );
            assert_eq!(
                check.fix,
                "Run SlimeVR Server v21, or the server rewrite at commit 06a54e1, whose \
                 protocol KestrelVR speaks."
            );
        }
    }
}
