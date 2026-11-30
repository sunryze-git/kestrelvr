//! Pointing the user-level active runtime at KestrelVR's manifest, and
//! putting back what was there before.
//!
//! [`make_default`] records the user-level file it replaces, unless that
//! file already selects KestrelVR, so making KestrelVR the default twice
//! keeps the runtime from before the first time. [`restore_previous`] puts
//! the recorded file back while the user-level file still selects
//! KestrelVR, so it never undoes a choice made since.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ConfigDirs, KESTREL_LIBRARY, Manifest, ManifestError};

/// What [`make_default`] replaced, as the record file holds it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Saved {
    /// The user-level file that was replaced.
    path: PathBuf,
    previous: Previous,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Previous {
    /// A symbolic link to this path, as Monado's and WiVRn's instructions
    /// set it up. Kept as a link, since a relative `library_path` resolves
    /// from the link's target.
    Symlink(PathBuf),
    /// A file with this content.
    File(String),
    /// No file, so a system-level manifest or none was active.
    Missing,
}

/// Why the runtime could not be switched.
#[derive(Debug, thiserror::Error)]
pub enum SwitchError {
    #[error("neither XDG_CONFIG_HOME nor HOME is set")]
    NoConfigHome,
    #[error("cannot read {}: {source}", path.display())]
    Manifest {
        path: PathBuf,
        source: ManifestError,
    },
    #[error("{} does not load {KESTREL_LIBRARY}", path.display())]
    NotKestrel { path: PathBuf },
    #[error("no earlier runtime is saved, or the active runtime changed since")]
    NothingToRestore,
    #[error("cannot read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot write {}: {source}", path.display())]
    Write { path: PathBuf, source: io::Error },
}

/// Points the user-level active runtime at `kestrel`, KestrelVR's
/// manifest, with a symbolic link, and records the file it replaces in
/// `record`. The link keeps the symbolic links in `kestrel`'s path, so a
/// stable path such as NixOS's `/run/current-system/sw/share` outlives the
/// store path it resolves to.
///
/// # Errors
///
/// `kestrel` is not a manifest that loads KestrelVR's library, or a file
/// cannot be read or written.
pub fn make_default(config: &ConfigDirs, kestrel: &Path, record: &Path) -> Result<(), SwitchError> {
    let target = config
        .user_active_runtime()
        .ok_or(SwitchError::NoConfigHome)?;
    let manifest_error = |source: ManifestError| SwitchError::Manifest {
        path: kestrel.to_owned(),
        source,
    };
    let kestrel = std::path::absolute(kestrel).map_err(|error| manifest_error(error.into()))?;
    if !Manifest::read(&kestrel)
        .map_err(manifest_error)?
        .is_kestrel()
    {
        return Err(SwitchError::NotKestrel { path: kestrel });
    }
    if !selects_kestrel(&target) {
        let saved = Saved {
            previous: Previous::read(&target)?,
            path: target.clone(),
        };
        let mut json = serde_json::to_vec_pretty(&saved).map_err(|error| SwitchError::Write {
            path: record.to_owned(),
            source: error.into(),
        })?;
        json.push(b'\n');
        write_file(record, &json)?;
    }
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir).map_err(|source| SwitchError::Write {
            path: dir.to_owned(),
            source,
        })?;
    }
    replace_with_symlink(&target, &kestrel)
}

/// Whether [`restore_previous`] has something to put back.
#[must_use]
pub fn can_restore(record: &Path) -> bool {
    read_record(record).is_ok_and(|saved| saved.is_some_and(|saved| selects_kestrel(&saved.path)))
}

/// Puts back the user-level file that [`make_default`] replaced, and
/// removes `record`.
///
/// # Errors
///
/// [`SwitchError::NothingToRestore`] when [`can_restore`] is false, or a
/// file cannot be read or written.
pub fn restore_previous(record: &Path) -> Result<(), SwitchError> {
    let saved = read_record(record)?
        .filter(|saved| selects_kestrel(&saved.path))
        .ok_or(SwitchError::NothingToRestore)?;
    match &saved.previous {
        Previous::Symlink(target) => replace_with_symlink(&saved.path, target)?,
        Previous::File(text) => write_file(&saved.path, text.as_bytes())?,
        Previous::Missing => remove(&saved.path)?,
    }
    remove(record)
}

fn selects_kestrel(path: &Path) -> bool {
    Manifest::read(path).is_ok_and(|manifest| manifest.is_kestrel())
}

impl Previous {
    fn read(path: &Path) -> Result<Self, SwitchError> {
        let read_error = |source| SwitchError::Read {
            path: path.to_owned(),
            source,
        };
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Self::Missing),
            Err(error) => Err(read_error(error)),
            Ok(metadata) if metadata.is_symlink() => {
                fs::read_link(path).map(Self::Symlink).map_err(read_error)
            }
            Ok(_) => fs::read_to_string(path).map(Self::File).map_err(read_error),
        }
    }
}

fn read_record(record: &Path) -> Result<Option<Saved>, SwitchError> {
    let read_error = |source| SwitchError::Read {
        path: record.to_owned(),
        source,
    };
    match fs::read(record) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| read_error(io::Error::new(ErrorKind::InvalidData, error))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(read_error(error)),
    }
}

/// The temporary name next to `path` that a new file is written under
/// before it replaces `path`.
fn temporary(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(".kestrel-tmp");
    path.with_file_name(name)
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), SwitchError> {
    let temp = temporary(path);
    let write = || -> io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    };
    write().map_err(|source| {
        let _ = fs::remove_file(&temp);
        SwitchError::Write {
            path: path.to_owned(),
            source,
        }
    })
}

fn replace_with_symlink(path: &Path, target: &Path) -> Result<(), SwitchError> {
    let temp = temporary(path);
    let replace = || -> io::Result<()> {
        match fs::remove_file(&temp) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        symlink(target, &temp)?;
        fs::rename(&temp, path)
    };
    replace().map_err(|source| {
        let _ = fs::remove_file(&temp);
        SwitchError::Write {
            path: path.to_owned(),
            source,
        }
    })
}

fn remove(path: &Path) -> Result<(), SwitchError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(SwitchError::Write {
            path: path.to_owned(),
            source: error,
        }),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::write_manifest;

    struct Fixture {
        dir: tempfile::TempDir,
        config: ConfigDirs,
        kestrel: PathBuf,
        record: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let kestrel = dir.path().join("build/openxr_kestrel-dev.json");
            write_manifest(&kestrel, "Monado", "/build/libopenxr_kestrel.so");
            Self {
                config: ConfigDirs {
                    home: Some(dir.path().join("config")),
                    system: vec![dir.path().join("etc")],
                },
                kestrel,
                record: dir.path().join("state/previous-openxr-runtime.json"),
                dir,
            }
        }

        fn user_file(&self) -> PathBuf {
            self.dir.path().join("config/openxr/1/active_runtime.json")
        }

        fn active_is_kestrel(&self) -> bool {
            self.config
                .active_manifest()
                .is_some_and(|path| selects_kestrel(&path))
        }
    }

    #[test]
    fn a_user_file_is_replaced_and_put_back() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.record.parent().unwrap()).unwrap();
        write_manifest(&fixture.user_file(), "SteamVR", "/steam/vrclient.so");
        let original = fs::read_to_string(fixture.user_file()).unwrap();
        assert!(!can_restore(&fixture.record));

        make_default(&fixture.config, &fixture.kestrel, &fixture.record).unwrap();
        assert!(fixture.active_is_kestrel());
        assert_eq!(fs::read_link(fixture.user_file()).unwrap(), fixture.kestrel);
        assert!(can_restore(&fixture.record));

        // A second time keeps the runtime from before the first.
        make_default(&fixture.config, &fixture.kestrel, &fixture.record).unwrap();
        restore_previous(&fixture.record).unwrap();
        assert!(
            !fs::symlink_metadata(fixture.user_file())
                .unwrap()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(fixture.user_file()).unwrap(), original);
        assert!(!fixture.record.exists());
        assert!(matches!(
            restore_previous(&fixture.record),
            Err(SwitchError::NothingToRestore)
        ));
    }

    #[test]
    fn the_link_keeps_symbolic_links_in_the_manifest_path() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.record.parent().unwrap()).unwrap();
        let profile = fixture.dir.path().join("profile");
        symlink(fixture.kestrel.parent().unwrap(), &profile).unwrap();
        let through_profile = profile.join("openxr_kestrel-dev.json");

        make_default(&fixture.config, &through_profile, &fixture.record).unwrap();
        assert_eq!(fs::read_link(fixture.user_file()).unwrap(), through_profile);
        assert!(fixture.active_is_kestrel());
    }

    #[test]
    fn a_symbolic_link_stays_a_link() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.record.parent().unwrap()).unwrap();
        let monado = fixture.dir.path().join("share/openxr_monado.json");
        write_manifest(&monado, "Monado", "libopenxr_monado.so");
        fs::create_dir_all(fixture.user_file().parent().unwrap()).unwrap();
        symlink(&monado, fixture.user_file()).unwrap();

        make_default(&fixture.config, &fixture.kestrel, &fixture.record).unwrap();
        restore_previous(&fixture.record).unwrap();
        assert_eq!(fs::read_link(fixture.user_file()).unwrap(), monado);
    }

    #[test]
    fn a_missing_user_file_is_removed_again() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.record.parent().unwrap()).unwrap();
        let system = fixture.dir.path().join("etc/openxr/1/active_runtime.json");
        write_manifest(&system, "System", "/lib/libsystem.so");

        make_default(&fixture.config, &fixture.kestrel, &fixture.record).unwrap();
        assert!(fixture.active_is_kestrel());
        restore_previous(&fixture.record).unwrap();
        assert!(fs::symlink_metadata(fixture.user_file()).is_err());
        assert_eq!(fixture.config.active_manifest(), Some(system));
    }

    #[test]
    fn a_later_choice_is_not_undone() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.record.parent().unwrap()).unwrap();
        make_default(&fixture.config, &fixture.kestrel, &fixture.record).unwrap();
        write_manifest(&fixture.user_file(), "WiVRn", "/lib/libopenxr_wivrn.so");
        assert!(!can_restore(&fixture.record));
        assert!(matches!(
            restore_previous(&fixture.record),
            Err(SwitchError::NothingToRestore)
        ));
        assert!(
            fs::read_to_string(fixture.user_file())
                .unwrap()
                .contains("WiVRn")
        );
    }

    #[test]
    fn the_architecture_file_is_the_one_replaced() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.record.parent().unwrap()).unwrap();
        let decorated = fixture.dir.path().join(format!(
            "config/openxr/1/active_runtime.{}.json",
            crate::loader_arch()
        ));
        write_manifest(&decorated, "Other", "/lib/libother.so");
        make_default(&fixture.config, &fixture.kestrel, &fixture.record).unwrap();
        assert!(fixture.active_is_kestrel());
        assert!(fs::read_link(&decorated).is_ok());
        assert!(!fixture.user_file().exists());
    }

    #[test]
    fn only_kestrel_manifests_are_made_default() {
        let fixture = Fixture::new();
        let other = fixture.dir.path().join("other.json");
        write_manifest(&other, "Other", "/lib/libother.so");
        assert!(matches!(
            make_default(&fixture.config, &other, &fixture.record),
            Err(SwitchError::NotKestrel { .. })
        ));
        assert!(matches!(
            make_default(
                &fixture.config,
                &fixture.dir.path().join("missing.json"),
                &fixture.record
            ),
            Err(SwitchError::Manifest { .. })
        ));
        let homeless = ConfigDirs {
            home: None,
            system: Vec::new(),
        };
        assert!(matches!(
            make_default(&homeless, &fixture.kestrel, &fixture.record),
            Err(SwitchError::NoConfigHome)
        ));
        assert!(fs::symlink_metadata(fixture.user_file()).is_err());
    }

    #[test]
    fn a_failed_replace_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let occupied = dir.path().join("active_runtime.json");
        fs::create_dir_all(occupied.join("entry")).unwrap();
        assert!(write_file(&occupied, b"{}").is_err());
        assert!(replace_with_symlink(&occupied, &dir.path().join("target.json")).is_err());
        assert!(fs::symlink_metadata(temporary(&occupied)).is_err());
    }
}
