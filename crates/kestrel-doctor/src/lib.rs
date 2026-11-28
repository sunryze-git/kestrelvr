//! The checks behind `kestrel doctor` (docs/server.md): whether this PC can
//! encode, can be reached and found by a headset, and hands OpenXR and
//! OpenVR apps to KestrelVR, and whether a SlimeVR server can give them
//! trackers. Each check passes, warns or fails with a
//! one-line reason and, unless it passes, a one-line fix.
//!
//! Nothing here changes the system. Vulkan is loaded at run time, so the
//! crate builds without native libraries.

mod firewall;
mod mdns;
mod openvr;
mod openxr;
mod pipewire;
mod slimevr;
mod vulkan;

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

use serde::Serialize;

/// How a check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    /// KestrelVR can work, but something is likely to get in the way.
    Warn,
    /// Something KestrelVR needs is missing or broken.
    Fail,
}

impl Status {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// The outcome of one check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Stable identifier, such as `h265-encode`. Checks run once per GPU
    /// share one.
    pub id: &'static str,
    /// What was checked, for people.
    pub title: String,
    pub status: Status,
    /// One line on what was found.
    pub reason: String,
    /// One line on what to do; empty when the check passes.
    pub fix: String,
}

impl Check {
    fn pass(id: &'static str, title: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            id,
            title: title.into(),
            status: Status::Pass,
            reason: reason.into(),
            fix: String::new(),
        }
    }

    fn warn(
        id: &'static str,
        title: impl Into<String>,
        reason: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            status: Status::Warn,
            fix: fix.into(),
            ..Self::pass(id, title, reason)
        }
    }

    fn fail(
        id: &'static str,
        title: impl Into<String>,
        reason: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            status: Status::Fail,
            ..Self::warn(id, title, reason, fix)
        }
    }
}

/// What `kestrel-server` reports over D-Bus, when it runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Server {
    /// The address it listens on; empty while it cannot listen.
    pub address: String,
    /// The key fingerprint its advertisement carries.
    pub fingerprint: String,
    pub settings: HashMap<String, String>,
}

/// The environment variables the checks read, taken once so that tests
/// can supply their own.
#[derive(Debug, Clone, Default)]
pub struct Environment {
    pub home: Option<PathBuf>,
    pub xdg_config_home: Option<PathBuf>,
    pub xdg_config_dirs: Option<OsString>,
    pub xdg_data_home: Option<PathBuf>,
    pub xdg_data_dirs: Option<OsString>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub xr_runtime_json: Option<PathBuf>,
    pub pipewire_runtime_dir: Option<PathBuf>,
    pub pipewire_remote: Option<OsString>,
    pub vk_driver_files: Option<OsString>,
    pub slimevr_socket_dir: Option<PathBuf>,
}

impl Environment {
    /// This process's environment.
    #[must_use]
    pub fn current() -> Self {
        let path = |name| env::var_os(name).filter(|value| !value.is_empty());
        Self {
            home: path("HOME").map(PathBuf::from),
            xdg_config_home: path("XDG_CONFIG_HOME").map(PathBuf::from),
            xdg_config_dirs: path("XDG_CONFIG_DIRS"),
            xdg_data_home: path("XDG_DATA_HOME").map(PathBuf::from),
            xdg_data_dirs: path("XDG_DATA_DIRS"),
            xdg_runtime_dir: path("XDG_RUNTIME_DIR").map(PathBuf::from),
            xr_runtime_json: path("XR_RUNTIME_JSON").map(PathBuf::from),
            pipewire_runtime_dir: path("PIPEWIRE_RUNTIME_DIR").map(PathBuf::from),
            pipewire_remote: path("PIPEWIRE_REMOTE"),
            vk_driver_files: path("VK_DRIVER_FILES").or_else(|| path("VK_ICD_FILENAMES")),
            slimevr_socket_dir: path("SLIMEVR_SOCKET_DIR").map(PathBuf::from),
        }
    }

    /// `$XDG_CONFIG_HOME`, or `~/.config`.
    fn config_home(&self) -> Option<PathBuf> {
        self.xdg_config_home
            .clone()
            .or_else(|| self.home.as_ref().map(|home| home.join(".config")))
    }

    /// `$XDG_CONFIG_DIRS`, or `/etc/xdg`.
    fn config_dirs(&self) -> Vec<PathBuf> {
        split_paths(self.xdg_config_dirs.as_ref(), "/etc/xdg")
    }

    /// `$XDG_DATA_HOME`, or `~/.local/share`.
    fn data_home(&self) -> Option<PathBuf> {
        self.xdg_data_home
            .clone()
            .or_else(|| self.home.as_ref().map(|home| home.join(".local/share")))
    }

    /// `$XDG_DATA_DIRS`, or `/usr/local/share:/usr/share`.
    fn data_dirs(&self) -> Vec<PathBuf> {
        split_paths(self.xdg_data_dirs.as_ref(), "/usr/local/share:/usr/share")
    }
}

fn split_paths(value: Option<&OsString>, default: &str) -> Vec<PathBuf> {
    match value {
        Some(value) => env::split_paths(value).collect(),
        None => env::split_paths(default).collect(),
    }
}

/// What the checks need besides the environment.
#[derive(Debug, Clone)]
pub struct Options {
    pub environment: Environment,
    /// `kestrel-server`'s state, or why it could not be reached.
    pub server: Result<Server, String>,
    /// The mDNS port to look for the advertisement on, 5353 but in tests.
    pub mdns_port: u16,
}

/// Runs every check, in the order `kestrel doctor` prints them.
#[must_use]
pub fn run(options: &Options) -> Vec<Check> {
    let environment = &options.environment;
    let settings = options.server.as_ref().map(|server| &server.settings).ok();
    let mut checks = vulkan::checks(environment);
    checks.push(firewall::check(firewall::Ports::from_settings(settings)));
    checks.push(mdns::check(&options.server, options.mdns_port));
    checks.push(pipewire::check(environment));
    checks.push(openxr::check(environment));
    checks.push(openvr::check(environment));
    checks.push(slimevr::check(environment, settings));
    checks
}
