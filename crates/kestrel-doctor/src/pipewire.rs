//! Whether PipeWire answers, for the headset's speaker and microphone.

use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use crate::{Check, Environment};

const ID: &str = "pipewire";
const TITLE: &str = "PipeWire";
const FIX: &str = "Start PipeWire: systemctl --user start pipewire.";

/// Where libpipewire connects: `PIPEWIRE_REMOTE` (default `pipewire-0`) in
/// `PIPEWIRE_RUNTIME_DIR`, else in `XDG_RUNTIME_DIR`.
fn socket(environment: &Environment) -> Option<PathBuf> {
    let name = environment
        .pipewire_remote
        .clone()
        .unwrap_or_else(|| "pipewire-0".into());
    let name = PathBuf::from(name);
    if name.is_absolute() {
        return Some(name);
    }
    environment
        .pipewire_runtime_dir
        .as_ref()
        .or(environment.xdg_runtime_dir.as_ref())
        .map(|dir| dir.join(name))
}

pub fn check(environment: &Environment) -> Check {
    let Some(socket) = socket(environment) else {
        return Check::fail(
            ID,
            TITLE,
            "XDG_RUNTIME_DIR is not set, so the PipeWire socket cannot be found",
            "Run kestrel from a desktop session, where XDG_RUNTIME_DIR is set.",
        );
    };
    match UnixStream::connect(&socket) {
        Ok(_) => Check::pass(ID, TITLE, format!("answers at {}", socket.display())),
        Err(error) => Check::fail(
            ID,
            TITLE,
            format!("cannot connect to {}: {error}", socket.display()),
            FIX,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use super::*;
    use crate::Status;

    #[test]
    fn the_socket_is_found_and_connected_to() {
        let dir = tempfile::tempdir().unwrap();
        let environment = Environment {
            xdg_runtime_dir: Some(dir.path().to_owned()),
            ..Environment::default()
        };
        assert_eq!(check(&environment).status, Status::Fail);
        let _listener = UnixListener::bind(dir.path().join("pipewire-0")).unwrap();
        let check = check(&environment);
        assert_eq!(check.status, Status::Pass, "{check:?}");
        let elsewhere = Environment {
            pipewire_remote: Some("/nonexistent/pipewire-0".into()),
            ..environment
        };
        assert_eq!(
            socket(&elsewhere),
            Some(PathBuf::from("/nonexistent/pipewire-0"))
        );
    }
}
