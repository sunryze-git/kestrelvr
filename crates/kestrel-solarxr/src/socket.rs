//! Where SlimeVR's sockets are ([docs/slimevr.md](../../../docs/slimevr.md),
//! "Sockets").

use std::env;
use std::path::PathBuf;

/// The socket both servers serve SolarXR on.
pub const RPC_SOCKET: &str = "SlimeVRRpc";

/// Server 21's socket for poses fed to SlimeVR. The rewrite does not have it.
pub const INPUT_SOCKET: &str = "SlimeVRInput";

const APP_ID: &str = "dev.slimevr.SlimeVR";

/// The environment the socket search reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SocketDirs {
    /// `$SLIMEVR_SOCKET_DIR`, which overrides the servers' own choice.
    pub slimevr_socket_dir: Option<PathBuf>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub xdg_data_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
}

impl SocketDirs {
    #[must_use]
    pub fn from_env() -> Self {
        let var = |name| {
            env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            slimevr_socket_dir: var("SLIMEVR_SOCKET_DIR"),
            xdg_runtime_dir: var("XDG_RUNTIME_DIR"),
            xdg_data_home: var("XDG_DATA_HOME"),
            home: var("HOME"),
        }
    }

    /// The directories a server may have put its sockets in, in the order to
    /// try them: `$SLIMEVR_SOCKET_DIR`, `$XDG_RUNTIME_DIR`, the Flatpak's
    /// runtime directory, then the data directory the servers use inside
    /// pressure-vessel.
    #[must_use]
    pub fn candidates(&self) -> Vec<PathBuf> {
        let data_home = self
            .xdg_data_home
            .clone()
            .or_else(|| self.home.as_ref().map(|home| home.join(".local/share")));
        [
            self.slimevr_socket_dir.clone(),
            self.xdg_runtime_dir.clone(),
            self.xdg_runtime_dir
                .as_ref()
                .map(|runtime| runtime.join(".flatpak").join(APP_ID).join("xdg-run")),
            data_home.map(|data| data.join(APP_ID)),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tries_override_runtime_flatpak_then_data() {
        let dirs = SocketDirs {
            slimevr_socket_dir: Some("/override".into()),
            xdg_runtime_dir: Some("/run/user/1000".into()),
            xdg_data_home: Some("/data".into()),
            home: Some("/home/user".into()),
        };
        assert_eq!(
            dirs.candidates(),
            [
                PathBuf::from("/override"),
                "/run/user/1000".into(),
                "/run/user/1000/.flatpak/dev.slimevr.SlimeVR/xdg-run".into(),
                "/data/dev.slimevr.SlimeVR".into(),
            ]
        );
    }

    #[test]
    fn data_directory_falls_back_to_home() {
        let dirs = SocketDirs {
            home: Some("/home/user".into()),
            ..SocketDirs::default()
        };
        assert_eq!(
            dirs.candidates(),
            [PathBuf::from("/home/user/.local/share/dev.slimevr.SlimeVR")]
        );
    }

    #[test]
    fn empty_environment_has_no_candidates() {
        assert_eq!(SocketDirs::default().candidates(), Vec::<PathBuf>::new());
    }
}
