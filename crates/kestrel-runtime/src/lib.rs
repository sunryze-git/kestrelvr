//! The active OpenXR runtime, found as the OpenXR loader finds it, and the
//! switch that makes KestrelVR's runtime the user's default
//! (docs/server.md, "Runtime switching").
//!
//! The only files written are the user-level `active_runtime.json` and the
//! record of what it was before. The files in `XDG_CONFIG_DIRS` and `/etc`
//! are only read.

mod switch;

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;

pub use switch::{SwitchError, can_restore, make_default, restore_previous};

/// The file name of KestrelVR's runtime library (server/monado).
pub const KESTREL_LIBRARY: &str = "libopenxr_kestrel.so";

/// Where the active runtime's manifest sits in a config directory.
const RUNTIME_DIR: &str = "openxr/1";

/// The directories the loader searches for the active runtime, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDirs {
    /// `$XDG_CONFIG_HOME`, or `~/.config`; `None` without either variable.
    pub home: Option<PathBuf>,
    /// The absolute entries of `$XDG_CONFIG_DIRS`, or `/etc/xdg`, then
    /// `/etc`.
    pub system: Vec<PathBuf>,
}

impl ConfigDirs {
    /// The directories this process's environment names.
    #[must_use]
    pub fn from_env() -> Self {
        let var = |name| env::var_os(name).filter(|value| !value.is_empty());
        Self::new(
            var("HOME").map(PathBuf::from).as_deref(),
            var("XDG_CONFIG_HOME").map(PathBuf::from),
            var("XDG_CONFIG_DIRS").as_deref(),
        )
    }

    #[must_use]
    pub fn new(
        home: Option<&Path>,
        xdg_config_home: Option<PathBuf>,
        xdg_config_dirs: Option<&OsStr>,
    ) -> Self {
        let mut system: Vec<PathBuf> =
            env::split_paths(xdg_config_dirs.unwrap_or(OsStr::new("/etc/xdg")))
                .filter(|dir| dir.is_absolute())
                .collect();
        system.push(PathBuf::from("/etc"));
        Self {
            home: xdg_config_home.or_else(|| home.map(|home| home.join(".config"))),
            system,
        }
    }

    /// The manifest the loader uses when `XR_RUNTIME_JSON` is not set.
    #[must_use]
    pub fn active_manifest(&self) -> Option<PathBuf> {
        self.home
            .iter()
            .chain(&self.system)
            .find_map(|dir| active_in(dir))
    }

    /// The user-level file the loader reads before the system ones:
    /// `active_runtime.<arch>.json` if it exists, else
    /// `active_runtime.json`.
    #[must_use]
    pub fn user_active_runtime(&self) -> Option<PathBuf> {
        let home = self.home.as_deref()?;
        Some(active_in(home).unwrap_or_else(|| home.join(RUNTIME_DIR).join("active_runtime.json")))
    }
}

/// The active runtime file in `config_dir`, as the loader picks it: the
/// one for this architecture first.
fn active_in(config_dir: &Path) -> Option<PathBuf> {
    let dir = config_dir.join(RUNTIME_DIR);
    [
        format!("active_runtime.{}.json", loader_arch()),
        "active_runtime.json".to_owned(),
    ]
    .into_iter()
    .map(|name| dir.join(name))
    .find(|path| path.exists())
}

/// The loader's name for this architecture (OpenXR loader specification,
/// "Architecture identifiers").
fn loader_arch() -> &'static str {
    match env::consts::ARCH {
        "x86" => "i686",
        "arm" => "armv7a-vfp",
        "powerpc64" if cfg!(target_endian = "little") => "ppc64el",
        "powerpc64" => "ppc64",
        arch => arch,
    }
}

/// A runtime manifest, as far as KestrelVR reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub name: Option<String>,
    /// The library the loader opens. A relative path is resolved against
    /// the directory of the manifest's real file, as the loader does
    /// through symbolic links. A bare file name stays as it is, for the
    /// dynamic linker's search path.
    pub library: PathBuf,
}

/// Why a manifest could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    runtime: RuntimeEntry,
}

#[derive(Debug, Deserialize)]
struct RuntimeEntry {
    name: Option<String>,
    library_path: PathBuf,
}

impl Manifest {
    /// Reads the manifest at `path`.
    ///
    /// # Errors
    ///
    /// The file cannot be read or is not a runtime manifest.
    pub fn read(path: &Path) -> Result<Self, ManifestError> {
        let file: ManifestFile = serde_json::from_slice(&fs::read(path)?)?;
        let library = file.runtime.library_path;
        let library = if library.is_relative() && library.components().count() > 1 {
            let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
            real.parent().unwrap_or(Path::new("/")).join(library)
        } else {
            library
        };
        Ok(Self {
            name: file.runtime.name,
            library,
        })
    }

    /// Whether the manifest loads KestrelVR's runtime library.
    #[must_use]
    pub fn is_kestrel(&self) -> bool {
        self.library
            .file_name()
            .is_some_and(|file| file == KESTREL_LIBRARY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes a manifest named `name` that loads `library`.
    pub(crate) fn write_manifest(path: &Path, name: &str, library: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            format!(
                r#"{{"file_format_version": "1.0.0",
                    "runtime": {{"name": "{name}", "library_path": "{library}"}}}}"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn the_user_directory_and_this_architecture_come_first() {
        let dir = tempfile::tempdir().unwrap();
        let config = ConfigDirs {
            home: Some(dir.path().join("home")),
            system: vec![dir.path().join("etc")],
        };
        assert_eq!(config.active_manifest(), None);
        assert_eq!(
            config.user_active_runtime().unwrap(),
            dir.path().join("home/openxr/1/active_runtime.json")
        );

        let system = dir.path().join("etc/openxr/1/active_runtime.json");
        write_manifest(&system, "System", "/lib/libsystem.so");
        assert_eq!(config.active_manifest(), Some(system));

        let user = dir.path().join("home/openxr/1/active_runtime.json");
        write_manifest(&user, "User", "/lib/libuser.so");
        assert_eq!(config.active_manifest(), Some(user));

        let decorated = dir.path().join(format!(
            "home/openxr/1/active_runtime.{}.json",
            loader_arch()
        ));
        write_manifest(&decorated, "Decorated", "/lib/libdecorated.so");
        assert_eq!(config.active_manifest(), Some(decorated.clone()));
        assert_eq!(config.user_active_runtime(), Some(decorated));
    }

    #[test]
    fn xdg_defaults_follow_the_base_directory_specification() {
        let config = ConfigDirs::new(Some(Path::new("/home/user")), None, None);
        assert_eq!(config.home, Some(PathBuf::from("/home/user/.config")));
        assert_eq!(
            config.system,
            [PathBuf::from("/etc/xdg"), PathBuf::from("/etc")]
        );
        let config = ConfigDirs::new(
            None,
            Some("/config".into()),
            Some(OsStr::new("/a:relative:/b")),
        );
        assert_eq!(config.home, Some(PathBuf::from("/config")));
        assert_eq!(
            config.system,
            [
                PathBuf::from("/a"),
                PathBuf::from("/b"),
                PathBuf::from("/etc")
            ]
        );
    }

    #[test]
    fn relative_libraries_resolve_from_the_real_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("share/openxr/1/openxr_kestrel.json");
        write_manifest(&real, "Monado", "../../../lib/libopenxr_kestrel.so");
        let link = dir.path().join("config/active_runtime.json");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let manifest = Manifest::read(&link).unwrap();
        assert_eq!(manifest.name.as_deref(), Some("Monado"));
        assert_eq!(
            manifest.library,
            fs::canonicalize(dir.path())
                .unwrap()
                .join("share/openxr/1/../../../lib/libopenxr_kestrel.so")
        );
        assert!(manifest.is_kestrel());

        write_manifest(&real, "Bare", "libopenxr_monado.so");
        let manifest = Manifest::read(&link).unwrap();
        assert_eq!(manifest.library, Path::new("libopenxr_monado.so"));
        assert!(!manifest.is_kestrel());
    }
}
