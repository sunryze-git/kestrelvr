//! Whether a SlimeVR server answers where the session looks for it
//! (docs/slimevr.md, "Sockets"), and whether it is server 21.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use kestrel_solarxr::socket::{INPUT_SOCKET, RPC_SOCKET, SocketDirs};

use crate::{Check, Environment};

const ID: &str = "slimevr";
const TITLE: &str = "SlimeVR";
const START: &str = "Start the SlimeVR server. The session finds it within a few seconds.";

/// What the socket search found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// `SlimeVRRpc` answers with a `SlimeVRInput` socket next to it.
    Server21(PathBuf),
    /// `SlimeVRRpc` answers alone.
    Rewrite(PathBuf),
    /// Nothing answers, but this `SlimeVRRpc` file exists.
    Leftover(PathBuf),
    /// Nothing answers in these directories.
    Nothing(Vec<PathBuf>),
}

pub fn check(environment: &Environment, settings: Option<&HashMap<String, String>>) -> Check {
    let enabled =
        settings.map(|settings| settings.get("slimevr").map(String::as_str) == Some("on"));
    assess(enabled, &detect(&socket_dirs(environment)))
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
// and queues the next behind the session's feeder, so this connects only to
// `SlimeVRRpc`, sends nothing, and tells server 21 from the rewrite by
// whether a `SlimeVRInput` socket file sits next to it.
fn detect(dirs: &SocketDirs) -> Found {
    let candidates = dirs.candidates();
    let mut leftover = None;
    for dir in &candidates {
        let rpc = dir.join(RPC_SOCKET);
        if UnixStream::connect(&rpc).is_ok() {
            return if is_socket(&dir.join(INPUT_SOCKET)) {
                Found::Server21(rpc)
            } else {
                Found::Rewrite(rpc)
            };
        }
        if leftover.is_none() && fs::symlink_metadata(&rpc).is_ok() {
            leftover = Some(rpc);
        }
    }
    leftover.map_or(Found::Nothing(candidates), Found::Leftover)
}

fn is_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

/// `enabled` is the `slimevr` setting, `None` when the daemon cannot be
/// reached.
fn assess(enabled: Option<bool>, found: &Found) -> Check {
    match (found, enabled) {
        (Found::Rewrite(path), _) => Check::warn(
            ID,
            TITLE,
            format!(
                "the SlimeVR server at {} is not server 21, the only one supported",
                path.display()
            ),
            "Install SlimeVR Server v21.",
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

    use super::*;
    use crate::Status;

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
            detect(&dirs(dir.path())),
            Found::Server21(dir.path().join(RPC_SOCKET))
        );
    }

    #[test]
    fn the_rewrite_serves_rpc_alone() {
        let dir = tempfile::tempdir().unwrap();
        let _rpc = UnixListener::bind(dir.path().join(RPC_SOCKET)).unwrap();
        assert_eq!(
            detect(&dirs(dir.path())),
            Found::Rewrite(dir.path().join(RPC_SOCKET))
        );
    }

    #[test]
    fn a_file_nothing_answers_on_is_left_over() {
        let plain = tempfile::tempdir().unwrap();
        fs::write(plain.path().join(RPC_SOCKET), b"").unwrap();
        assert_eq!(
            detect(&dirs(plain.path())),
            Found::Leftover(plain.path().join(RPC_SOCKET))
        );

        let closed = tempfile::tempdir().unwrap();
        drop(UnixListener::bind(closed.path().join(RPC_SOCKET)).unwrap());
        drop(UnixListener::bind(closed.path().join(INPUT_SOCKET)).unwrap());
        assert_eq!(
            detect(&dirs(closed.path())),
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
            detect(&dirs),
            Found::Server21(second.path().join(RPC_SOCKET))
        );
    }

    #[test]
    fn nothing_found_lists_the_directories_tried() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = dirs(dir.path());
        assert_eq!(detect(&dirs), Found::Nothing(dirs.candidates()));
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
    fn the_rewrite_warns_whatever_the_setting() {
        let found = Found::Rewrite("/run/user/1000/SlimeVRRpc".into());
        for enabled in [Some(true), Some(false), None] {
            let check = assess(enabled, &found);
            assert_eq!(check.status, Status::Warn);
            assert_eq!(
                check.reason,
                "the SlimeVR server at /run/user/1000/SlimeVRRpc is not server 21, the only one \
                 supported"
            );
            assert_eq!(check.fix, "Install SlimeVR Server v21.");
        }
    }
}
