//! The user's default OpenXR runtime: whether it is KestrelVR's, and
//! making it so (docs/server.md, "Runtime switching").

use std::env;
use std::path::{Path, PathBuf};

use kestrel_dbus::{Error, OpenXrRuntime};
use kestrel_runtime::{ConfigDirs, Manifest, SwitchError};

/// The manifest a build of `server/monado` writes next to `kestrel-session`.
const DEV_MANIFEST: &str = "openxr_kestrel-dev.json";

/// Where an installed KestrelVR's manifest sits in a data directory.
const INSTALLED_MANIFEST: &str = "openxr/1/openxr_kestrel.json";

/// The name of the record of the runtime `MakeDefaultRuntime` replaced, in
/// the key directory.
const RECORD: &str = "previous-openxr-runtime.json";

#[derive(Debug)]
pub struct RuntimeSwitch {
    config: ConfigDirs,
    record: PathBuf,
    /// Where KestrelVR's manifest is looked for, in order.
    candidates: Vec<PathBuf>,
}

impl RuntimeSwitch {
    /// `manifest` is the one the user chose; without it, the dev build's
    /// manifest next to `session`, then an installed one in the XDG data
    /// directories.
    pub fn new(key_dir: &Path, manifest: Option<PathBuf>, session: &Path) -> Self {
        let candidates = match manifest {
            Some(manifest) => vec![manifest],
            None => session
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .map(|dir| dir.join(DEV_MANIFEST))
                .into_iter()
                .chain(
                    data_dirs()
                        .into_iter()
                        .map(|dir| dir.join(INSTALLED_MANIFEST)),
                )
                .collect(),
        };
        Self {
            config: ConfigDirs::from_env(),
            record: key_dir.join(RECORD),
            candidates,
        }
    }

    /// KestrelVR's manifest: the first candidate that exists.
    pub fn kestrel_manifest(&self) -> Option<&Path> {
        self.candidates
            .iter()
            .map(PathBuf::as_path)
            .find(|path| path.exists())
    }

    /// The runtime as the OpenXR loader finds it now.
    pub fn status(&self) -> OpenXrRuntime {
        let manifest = self.config.active_manifest();
        let read = manifest
            .as_deref()
            .and_then(|path| Manifest::read(path).ok());
        OpenXrRuntime {
            kestrel: read.as_ref().is_some_and(Manifest::is_kestrel),
            name: read.and_then(|read| read.name).unwrap_or_default(),
            manifest: display(manifest.as_deref()),
            kestrel_manifest: display(self.kestrel_manifest()),
            can_restore: kestrel_runtime::can_restore(&self.record),
        }
    }

    pub fn make_default(&self) -> Result<(), Error> {
        let failed = |fix: &str, error: &dyn std::fmt::Display| {
            Error::Failed(format!(
                "Cannot make KestrelVR the default OpenXR runtime: {error}. {fix}"
            ))
        };
        let Some(manifest) = self.kestrel_manifest() else {
            let looked = self
                .candidates
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(failed(
                "Build the session, or start kestrel-server with --runtime-manifest.",
                &format!("its manifest is not in {looked}"),
            ));
        };
        kestrel_runtime::make_default(&self.config, manifest, &self.record).map_err(|error| {
            let fix = match error {
                SwitchError::NoConfigHome => "Start kestrel-server with HOME set.",
                SwitchError::Manifest { .. } | SwitchError::NotKestrel { .. } => {
                    "Build the session again, or start kestrel-server with --runtime-manifest \
                     naming KestrelVR's manifest."
                }
                _ => "Check that the directory exists and that you can write to it.",
            };
            failed(fix, &error)
        })
    }

    pub fn restore_previous(&self) -> Result<(), Error> {
        kestrel_runtime::restore_previous(&self.record).map_err(|error| match error {
            SwitchError::NothingToRestore => Error::NothingToRestore(
                "There is no earlier OpenXR runtime to return to: KestrelVR did not replace one, \
                 or the runtime was changed since."
                    .into(),
            ),
            error => Error::Failed(format!(
                "Cannot return to the earlier OpenXR runtime: {error}. Check that you can write \
                 to the file."
            )),
        })
    }
}

fn display(path: Option<&Path>) -> String {
    path.map_or_default(|path| path.display().to_string())
}

/// `$XDG_DATA_HOME`, or `~/.local/share`, then `$XDG_DATA_DIRS`, or
/// `/usr/local/share:/usr/share`.
fn data_dirs() -> Vec<PathBuf> {
    let var = |name| env::var_os(name).filter(|value| !value.is_empty());
    let home = var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(env::split_paths(&system).filter(|dir| dir.is_absolute()))
        .collect()
}
