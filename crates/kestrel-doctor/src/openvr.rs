//! Whether OpenVR games reach an OpenXR runtime through xrizer or
//! `OpenComposite`, as `openvrpaths.vrpath` selects it. Read only.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{Check, Environment};

const ID: &str = "openvr-runtime";
const TITLE: &str = "OpenVR runtime";

const INSTALL: &str = "Install xrizer or OpenComposite and put its directory first in runtime in \
                       ~/.config/openvr/openvrpaths.vrpath.";

#[derive(Debug, Deserialize)]
struct Paths {
    #[serde(default)]
    runtime: Vec<PathBuf>,
}

pub fn check(environment: &Environment) -> Check {
    let Some(path) = environment
        .config_home()
        .map(|config| config.join("openvr/openvrpaths.vrpath"))
    else {
        return Check::warn(ID, TITLE, "HOME is not set", INSTALL);
    };
    let shown = path.display();
    let paths: Paths = match fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(paths) => paths,
            Err(error) => {
                return Check::fail(ID, TITLE, format!("cannot read {shown}: {error}"), INSTALL);
            }
        },
        Err(_) => {
            return Check::warn(
                ID,
                TITLE,
                format!("no {shown}, so OpenVR games find no runtime"),
                INSTALL,
            );
        }
    };
    let Some(runtime) = paths.runtime.first() else {
        return Check::warn(ID, TITLE, format!("{shown} lists no runtime"), INSTALL);
    };
    let client = runtime.join("bin/linux64/vrclient.so");
    if !client.exists() {
        return Check::fail(
            ID,
            TITLE,
            format!("{} has no bin/linux64/vrclient.so", runtime.display()),
            INSTALL,
        );
    }
    match kind(runtime) {
        Some(name) => Check::pass(ID, TITLE, format!("{name} at {}", runtime.display())),
        None => Check::warn(
            ID,
            TITLE,
            format!(
                "OpenVR games run on {}, not through xrizer or OpenComposite",
                runtime.display()
            ),
            INSTALL,
        ),
    }
}

/// xrizer or `OpenComposite`, recognized by the name in its path.
fn kind(runtime: &Path) -> Option<&'static str> {
    let path = runtime.to_string_lossy().to_lowercase();
    if path.contains("xrizer") {
        Some("xrizer")
    } else if path.contains("opencomposite") {
        Some("OpenComposite")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Status;

    #[test]
    fn the_first_runtime_decides() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        fs::create_dir_all(config.join("openvr")).unwrap();
        let environment = Environment {
            xdg_config_home: Some(config.clone()),
            ..Environment::default()
        };
        assert_eq!(check(&environment).status, Status::Warn);

        let runtime = |name: &str| {
            let runtime = dir.path().join(name);
            fs::create_dir_all(runtime.join("bin/linux64")).unwrap();
            fs::write(runtime.join("bin/linux64/vrclient.so"), "").unwrap();
            runtime
        };
        let write = |runtime: &Path| {
            fs::write(
                config.join("openvr/openvrpaths.vrpath"),
                format!(r#"{{"runtime": ["{}"], "version": 1}}"#, runtime.display()),
            )
            .unwrap();
        };
        write(&runtime("lib/xrizer"));
        let passed = check(&environment);
        assert_eq!(passed.status, Status::Pass);
        assert!(passed.reason.starts_with("xrizer at "));
        write(&runtime("SteamVR"));
        assert_eq!(check(&environment).status, Status::Warn);
        write(&dir.path().join("missing"));
        assert_eq!(check(&environment).status, Status::Fail);
    }
}
