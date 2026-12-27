//! The lobby's own choices, kept in `lobby.json` in the client's config
//! directory next to `stream-settings.json`: what the headset offers the PC
//! and how the lobby looks.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::net::SocketAddrV4;
use std::path::Path;

use kestrel_client_core::settings::{self, SettingsFileError};
use serde::{Deserialize, Serialize};

/// The file in the config directory that holds the choices.
pub const FILE_NAME: &str = "lobby.json";

/// The default audio buffer, as `kestrel-client --audio-buffer`.
pub const DEFAULT_AUDIO_BUFFER_MS: u16 = 30;

/// Audio buffers the client takes, in milliseconds.
pub const AUDIO_BUFFER_MS: std::ops::RangeInclusive<u16> = 10..=500;

/// Unknown keys are ignored and missing ones take their default, so an
/// older client reads a newer file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct Prefs {
    /// Show the room behind the panel where the runtime can.
    pub passthrough: bool,
    /// Offer the headset's microphone to the PC, which turns it on.
    pub microphone: bool,
    /// How far audio plays behind the newest packet.
    pub audio_buffer_ms: u16,
    /// The CPU and GPU performance level the headset is asked for.
    pub performance: Performance,
    /// The address last entered in Add Manually.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manual_address: Option<SocketAddrV4>,
    /// The network interface of the link chosen for each PC, by the PC's key
    /// fingerprint. PCs not in here use their fastest link.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, String>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            passthrough: true,
            microphone: false,
            audio_buffer_ms: DEFAULT_AUDIO_BUFFER_MS,
            performance: Performance::default(),
            manual_address: None,
            links: BTreeMap::new(),
        }
    }
}

/// The levels of `XR_EXT_performance_settings`, asked for in both its CPU and
/// GPU domains.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Performance {
    PowerSavings,
    SustainedLow,
    /// The level a runtime assumes for an app that asks for none.
    #[default]
    SustainedHigh,
    /// May run beyond the thermally sustainable range. Meta's runtime treats
    /// it as `SustainedHigh`.
    Boost,
}

impl Prefs {
    /// The choices saved in `dir`, or the defaults if no file is there.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or does not hold the choices.
    pub fn load(dir: &Path) -> Result<Self, SettingsFileError> {
        let path = dir.join(FILE_NAME);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => return Err(SettingsFileError::Read { path, source }),
        };
        let mut prefs: Self = serde_json::from_slice(&bytes)
            .map_err(|source| SettingsFileError::Parse { path, source })?;
        prefs.audio_buffer_ms = prefs
            .audio_buffer_ms
            .clamp(*AUDIO_BUFFER_MS.start(), *AUDIO_BUFFER_MS.end());
        Ok(prefs)
    }

    /// Saves the choices in `dir`, replacing what was saved.
    ///
    /// # Errors
    ///
    /// Fails if the directory cannot be created or the file written.
    pub fn save(&self, dir: &Path) -> Result<(), SettingsFileError> {
        settings::save_json(dir, FILE_NAME, self).map_err(|source| SettingsFileError::Write {
            path: dir.join(FILE_NAME),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefs_survive_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Prefs::load(dir.path()).unwrap(), Prefs::default());
        let prefs = Prefs {
            passthrough: false,
            microphone: true,
            audio_buffer_ms: 120,
            performance: Performance::SustainedLow,
            manual_address: Some("192.168.1.42:9770".parse().unwrap()),
            links: [("7b6e47".to_owned(), "wlan0".to_owned())].into(),
        };
        prefs.save(dir.path()).unwrap();
        assert_eq!(Prefs::load(dir.path()).unwrap(), prefs);
        let text = fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "passthrough": false,
                "microphone": true,
                "audio-buffer-ms": 120,
                "performance": "sustained-low",
                "manual-address": "192.168.1.42:9770",
                "links": {"7b6e47": "wlan0"},
            })
        );
    }

    #[test]
    fn missing_keys_take_defaults_and_bad_values_are_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(
            &path,
            r#"{"microphone": true, "audio-buffer-ms": 9000, "later": 1}"#,
        )
        .unwrap();
        assert_eq!(
            Prefs::load(dir.path()).unwrap(),
            Prefs {
                microphone: true,
                audio_buffer_ms: 500,
                ..Prefs::default()
            }
        );
        fs::write(&path, r#"{"passthrough": "yes"}"#).unwrap();
        let error = Prefs::load(dir.path()).unwrap_err().to_string();
        assert!(error.contains(FILE_NAME), "{error}");
    }
}
