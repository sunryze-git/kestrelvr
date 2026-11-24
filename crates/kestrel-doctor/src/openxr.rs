//! The active OpenXR runtime, found as the OpenXR loader finds it, and
//! whether it is KestrelVR's. Read only: the runtime is never changed here.

use std::path::PathBuf;

use kestrel_runtime::{ConfigDirs, Manifest};

use crate::{Check, Environment};

const ID: &str = "openxr-runtime";
const TITLE: &str = "OpenXR runtime";

const USE_KESTREL: &str = "Run kestrel runtime make-default, or start OpenXR apps with \
                           XR_RUNTIME_JSON set to KestrelVR's manifest.";

/// The manifest the loader uses: `XR_RUNTIME_JSON`, else the active
/// runtime in the XDG config directories and `/etc`.
fn active_manifest(environment: &Environment) -> Option<PathBuf> {
    if let Some(path) = &environment.xr_runtime_json {
        return Some(path.clone());
    }
    ConfigDirs::new(
        environment.home.as_deref(),
        environment.xdg_config_home.clone(),
        environment.xdg_config_dirs.as_deref(),
    )
    .active_manifest()
}

pub fn check(environment: &Environment) -> Check {
    let Some(path) = active_manifest(environment) else {
        return Check::warn(
            ID,
            TITLE,
            "no active runtime, so OpenXR apps find none",
            USE_KESTREL,
        );
    };
    let shown = path.display();
    let manifest = match Manifest::read(&path) {
        Ok(manifest) => manifest,
        Err(error) => {
            return Check::fail(
                ID,
                TITLE,
                format!("cannot read {shown}: {error}"),
                "Repair or remove the manifest, or point XR_RUNTIME_JSON at a valid one.",
            );
        }
    };
    // A bare file name is found on the dynamic linker's search path.
    if manifest.library.is_absolute() && !manifest.library.exists() {
        return Check::fail(
            ID,
            TITLE,
            format!(
                "{shown} names {}, which does not exist",
                manifest.library.display()
            ),
            "Reinstall that runtime, or select another.",
        );
    }
    if manifest.is_kestrel() {
        Check::pass(ID, TITLE, format!("KestrelVR, from {shown}"))
    } else {
        let name = manifest.name.as_deref().unwrap_or("unnamed");
        Check::warn(
            ID,
            TITLE,
            format!("{name} from {shown}, so OpenXR apps do not reach KestrelVR"),
            USE_KESTREL,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use kestrel_runtime::KESTREL_LIBRARY;

    use super::*;
    use crate::Status;

    fn manifest(dir: &Path, name: &str, library: &Path) -> PathBuf {
        let path = dir.join(format!("{name}.json"));
        let library = library.display();
        fs::write(
            &path,
            format!(
                r#"{{"file_format_version": "1.0.0",
                    "runtime": {{"name": "{name}", "library_path": "{library}"}}}}"#
            ),
        )
        .unwrap();
        path
    }

    #[test]
    fn the_active_runtime_is_read_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let kestrel = dir.path().join(KESTREL_LIBRARY);
        fs::write(&kestrel, "").unwrap();
        let other = dir.path().join("libopenxr_monado.so");
        fs::write(&other, "").unwrap();

        let config = dir.path().join("config");
        fs::create_dir_all(config.join("openxr/1")).unwrap();
        let active = manifest(&config.join("openxr/1"), "active_runtime", &other);
        let environment = Environment {
            xdg_config_home: Some(config),
            xdg_config_dirs: Some(dir.path().join("none").into()),
            ..Environment::default()
        };
        assert_eq!(active_manifest(&environment), Some(active));
        let check = check(&environment);
        assert_eq!(check.status, Status::Warn);
        assert!(
            check.reason.starts_with("active_runtime from "),
            "{check:?}"
        );

        let selected = Environment {
            xr_runtime_json: Some(manifest(dir.path(), "Monado", Path::new(KESTREL_LIBRARY))),
            ..environment.clone()
        };
        assert_eq!(super::check(&selected).status, Status::Pass);

        let missing = Environment {
            xr_runtime_json: Some(manifest(dir.path(), "Gone", Path::new("/nonexistent.so"))),
            ..environment
        };
        assert_eq!(super::check(&missing).status, Status::Fail);
    }
}
