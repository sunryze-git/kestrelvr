//! The last headset's display, which Monado's system is created for when the
//! session starts, before any headset has connected.

use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use kestrel_proto::control::{BlendSet, Hello};
use serde::{Deserialize, Serialize};

use crate::stream::hello_refresh_millihertz;

/// What a headset's `Hello` says about its display and its runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Display {
    /// Each eye's size as the headset reported it, 0 if it reported none.
    pub eye_width: u16,
    pub eye_height: u16,
    /// The rate the display refreshes at, if the headset named one.
    pub refresh_millihertz: Option<u32>,
    /// The headset shows the room behind alpha-blended frames.
    pub alpha_blend: bool,
    /// The device name of the headset's runtime.
    pub name: Option<String>,
    pub vendor_id: Option<u32>,
}

impl Display {
    pub fn of(hello: &Hello) -> Self {
        Self {
            eye_width: hello.view_size.width,
            eye_height: hello.view_size.height,
            refresh_millihertz: hello_refresh_millihertz(hello),
            alpha_blend: hello.blend.contains(BlendSet::ALPHA_BLEND),
            name: hello.device_name.clone(),
            vendor_id: hello.vendor_id,
        }
    }
}

/// `display.json` in the key directory.
#[derive(Debug, Clone)]
pub struct DisplayFile {
    path: PathBuf,
}

impl DisplayFile {
    pub fn in_dir(dir: &Path) -> Self {
        Self {
            path: dir.join("display.json"),
        }
    }

    /// The display saved last, or `None` if there is none.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or is not a display.
    pub fn load(&self) -> Result<Option<Display>> {
        match fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .with_context(|| format!("{} is not a display", self.path.display())),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("cannot read {}", self.path.display()))
            }
        }
    }

    /// Writes `display` to a temporary file next to the file and renames it
    /// into place.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be written.
    pub fn save(&self, display: &Display) -> Result<()> {
        let mut json = serde_json::to_vec_pretty(display)?;
        json.push(b'\n');
        let temp = self.path.with_extension("json.tmp");
        let write = || -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(&json)?;
            file.sync_all()?;
            fs::rename(&temp, &self.path)
        };
        write().with_context(|| format!("cannot write {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_display_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = DisplayFile::in_dir(dir.path());
        assert_eq!(file.load().unwrap(), None);
        let display = Display {
            eye_width: 2160,
            eye_height: 2160,
            refresh_millihertz: Some(120_000),
            alpha_blend: true,
            name: Some("SteamVR/OpenXR : cv".into()),
            vendor_id: Some(0x28de),
        };
        file.save(&display).unwrap();
        assert_eq!(file.load().unwrap(), Some(display));
        fs::write(dir.path().join("display.json"), "{}").unwrap();
        assert!(file.load().is_err());
    }
}
