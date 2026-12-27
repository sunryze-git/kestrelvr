//! The stream settings the headset asks the PC for ([protocol.md] section
//! 4.9), and the file in the client's config directory that keeps the
//! user's choices for the next connection.
//!
//! During a stream, [`Client::request_settings`](crate::Client::request_settings)
//! asks for a change at once. [`Setting::is_offered_by`] says which
//! settings the PC's protocol version takes, and
//! [`Setting::applies_during_stream`] which of those it may only apply to
//! its next session. Before a connection, [`load`] reads the saved choices
//! and [`configure`] makes the connection ask for them; [`save`] keeps new
//! ones.
//!
//! [protocol.md]: ../../../../docs/protocol.md

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use kestrel_foveation::Level;
use kestrel_proto::control::{
    BitrateMode, Codec, GazeOffset, ProtocolVersion, Settings, Thousandths,
};
use kestrel_proto::{PROTOCOL_MAJOR, ViewSize};
use kestrel_transport::ClientConfig;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The file in the config directory that holds the choices.
pub const FILE_NAME: &str = "stream-settings.json";

/// A setting the headset can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Setting {
    Codec,
    EyeSize,
    RefreshRate,
    Bitrate,
    BitrateMode,
    MinBitrate,
    Pacing,
    MinParity,
    MaxParity,
    Foveation,
    /// How far the foveation band reaches to each side of its center.
    Fovea,
    /// Where the band looks without eye tracking.
    FixedGaze,
}

impl Setting {
    pub const ALL: [Self; 12] = [
        Self::Codec,
        Self::EyeSize,
        Self::RefreshRate,
        Self::Bitrate,
        Self::BitrateMode,
        Self::MinBitrate,
        Self::Pacing,
        Self::MinParity,
        Self::MaxParity,
        Self::Foveation,
        Self::Fovea,
        Self::FixedGaze,
    ];

    /// The protocol minor version that added it.
    #[must_use]
    pub fn since_minor(self) -> u16 {
        match self {
            Self::Codec | Self::EyeSize | Self::RefreshRate | Self::Bitrate | Self::BitrateMode => {
                0
            }
            Self::MinBitrate | Self::Pacing | Self::MinParity | Self::MaxParity => 4,
            Self::Foveation => 6,
            Self::Fovea | Self::FixedGaze => 7,
        }
    }

    /// Whether a server of protocol version `server`, from `Welcome`
    /// ([`SessionInfo::server_version`](kestrel_transport::SessionInfo::server_version)),
    /// takes this setting.
    #[must_use]
    pub fn is_offered_by(self, server: ProtocolVersion) -> bool {
        server.major == PROTOCOL_MAJOR && server.minor >= self.since_minor()
    }

    /// Whether a server applies a change from the next frame. The codec,
    /// eye size, refresh rate and foveation decide the encoder's setup and
    /// what apps render, so a server may keep them until its session ends.
    #[must_use]
    pub fn applies_during_stream(self) -> bool {
        !matches!(
            self,
            Self::Codec | Self::EyeSize | Self::RefreshRate | Self::Foveation
        )
    }
}

/// The settings a server of protocol version `server` takes, in the order
/// of [`Setting::ALL`].
#[must_use]
pub fn offered_by(server: ProtocolVersion) -> Vec<Setting> {
    Setting::ALL
        .into_iter()
        .filter(|setting| setting.is_offered_by(server))
        .collect()
}

/// The foveation a headset asks for unless the user chose another.
pub const DEFAULT_FOVEATION: Thousandths = Thousandths(Level::Medium.thousandths());

/// `choices` with the headset's defaults for what the user left open:
/// 10-bit H.265 and [`DEFAULT_FOVEATION`]. The PC streams 8-bit where
/// either side has no 10-bit codec.
#[must_use]
pub fn headset_defaults(choices: Settings) -> Settings {
    Settings {
        codec: choices.codec.or(Some(Codec::H265TenBit)),
        foveation: choices.foveation.or(Some(DEFAULT_FOVEATION)),
        ..choices
    }
}

/// Makes a connection ask for `choices`: the eye size goes into `Hello`, so
/// the PC can start its session at that size, and the rest is asked for at
/// the start of each new session. `Hello` also carries the foveation from
/// the request. The microphone is the PC's to turn on,
/// and the refresh rate is the headset's own, so both are left out.
pub fn configure(config: &mut ClientConfig, choices: &Settings) {
    if let Some(view_size) = choices.view_size {
        config.view_size = view_size;
    }
    config.settings_request = Settings {
        microphone: None,
        refresh_millihertz: None,
        ..*choices
    };
}

/// The settings file could not be read or written.
#[derive(Debug, Error)]
pub enum SettingsFileError {
    #[error("cannot read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("{} is not a valid settings file: {source}; fix or delete it", path.display())]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("cannot write {}: {source}", path.display())]
    Write { path: PathBuf, source: io::Error },
}

/// The choices saved in `dir`, or none if no file is there.
///
/// # Errors
///
/// Fails if the file cannot be read or does not hold settings.
pub fn load(dir: &Path) -> Result<Settings, SettingsFileError> {
    let path = dir.join(FILE_NAME);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Settings::default()),
        Err(source) => return Err(SettingsFileError::Read { path, source }),
    };
    let file: SettingsFile = serde_json::from_slice(&bytes)
        .map_err(|source| SettingsFileError::Parse { path, source })?;
    Ok(file.into())
}

/// Saves `choices` in `dir`, replacing what was saved. The microphone is
/// left out.
///
/// # Errors
///
/// Fails if the directory cannot be created or the file written.
pub fn save(dir: &Path, choices: &Settings) -> Result<(), SettingsFileError> {
    save_json(dir, FILE_NAME, &SettingsFile::from(*choices)).map_err(|source| {
        SettingsFileError::Write {
            path: dir.join(FILE_NAME),
            source,
        }
    })
}

/// Writes `value` as JSON to `name` in `dir`, creating the directory. A
/// rename replaces the file whole, so a crash leaves the old or the new.
///
/// # Errors
///
/// Fails if serialization, directory creation, writing or renaming fails.
pub fn save_json(dir: &Path, name: &str, value: &impl Serialize) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut json = serde_json::to_vec_pretty(value)?;
    json.push(b'\n');
    let temp = dir.join(format!(".{name}.tmp"));
    let mut file = fs::File::create(&temp)?;
    file.write_all(&json).and_then(|()| file.sync_all())?;
    fs::rename(&temp, dir.join(name))
}

/// `stream-settings.json`. Every key is optional; a missing one leaves the
/// PC's choice. Unknown keys are ignored, so an older client reads a newer
/// file.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct SettingsFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codec: Option<CodecName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    eye_size: Option<EyeSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_millihertz: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bitrate_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bitrate_mode: Option<ModeName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_bitrate_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pacing_thousandths: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_parity_thousandths: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_parity_thousandths: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    foveation_thousandths: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fovea_thousandths: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixed_gaze_decidegrees: Option<Angles>,
}

/// Right and up from straight ahead, in tenths of a degree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Angles {
    right: i16,
    up: i16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum CodecName {
    H264,
    H265,
    #[serde(rename = "h265-10bit")]
    H265TenBit,
    Av1,
    #[serde(rename = "av1-10bit")]
    Av1TenBit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ModeName {
    Fixed,
    Adaptive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct EyeSize {
    width: u16,
    height: u16,
}

impl From<Settings> for SettingsFile {
    fn from(settings: Settings) -> Self {
        Self {
            codec: settings.codec.map(|codec| match codec {
                Codec::H264 => CodecName::H264,
                Codec::H265 => CodecName::H265,
                Codec::H265TenBit => CodecName::H265TenBit,
                Codec::Av1 => CodecName::Av1,
                Codec::Av1TenBit => CodecName::Av1TenBit,
            }),
            eye_size: settings.view_size.map(|size| EyeSize {
                width: size.width,
                height: size.height,
            }),
            refresh_millihertz: settings.refresh_millihertz,
            bitrate_bps: settings.bitrate_bps,
            bitrate_mode: settings.bitrate_mode.map(|mode| match mode {
                BitrateMode::Fixed => ModeName::Fixed,
                BitrateMode::Adaptive => ModeName::Adaptive,
            }),
            min_bitrate_bps: settings.min_bitrate_bps,
            pacing_thousandths: settings.pacing.map(|share| share.0),
            min_parity_thousandths: settings.min_parity.map(|share| share.0),
            max_parity_thousandths: settings.max_parity.map(|share| share.0),
            foveation_thousandths: settings.foveation.map(|share| share.0),
            fovea_thousandths: settings.fovea.map(|share| share.0),
            fixed_gaze_decidegrees: settings.fixed_gaze.map(|gaze| Angles {
                right: gaze.right,
                up: gaze.up,
            }),
        }
    }
}

impl From<SettingsFile> for Settings {
    fn from(file: SettingsFile) -> Self {
        Self {
            codec: file.codec.map(|codec| match codec {
                CodecName::H264 => Codec::H264,
                CodecName::H265 => Codec::H265,
                CodecName::H265TenBit => Codec::H265TenBit,
                CodecName::Av1 => Codec::Av1,
                CodecName::Av1TenBit => Codec::Av1TenBit,
            }),
            view_size: file.eye_size.map(|size| ViewSize {
                width: size.width,
                height: size.height,
            }),
            refresh_millihertz: file.refresh_millihertz,
            bitrate_bps: file.bitrate_bps,
            bitrate_mode: file.bitrate_mode.map(|mode| match mode {
                ModeName::Fixed => BitrateMode::Fixed,
                ModeName::Adaptive => BitrateMode::Adaptive,
            }),
            microphone: None,
            min_bitrate_bps: file.min_bitrate_bps,
            pacing: file.pacing_thousandths.map(Thousandths),
            min_parity: file.min_parity_thousandths.map(Thousandths),
            max_parity: file.max_parity_thousandths.map(Thousandths),
            foveation: file.foveation_thousandths.map(Thousandths),
            fovea: file.fovea_thousandths.map(Thousandths),
            fixed_gaze: file.fixed_gaze_decidegrees.map(|gaze| GazeOffset {
                right: gaze.right,
                up: gaze.up,
            }),
            alpha: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use kestrel_proto::control::{AudioSet, Capabilities, CodecSet, FecSet, TrackingSet};
    use kestrel_transport::ClientKeys;

    use super::*;

    fn choices() -> Settings {
        Settings {
            codec: Some(Codec::H265),
            view_size: Some(ViewSize {
                width: 2160,
                height: 2160,
            }),
            refresh_millihertz: Some(120_000),
            bitrate_bps: Some(80_000_000),
            bitrate_mode: Some(BitrateMode::Adaptive),
            microphone: None,
            min_bitrate_bps: Some(20_000_000),
            pacing: Some(Thousandths(300)),
            min_parity: Some(Thousandths(50)),
            max_parity: Some(Thousandths(250)),
            foveation: Some(Thousandths(700)),
            fovea: Some(Thousandths(180)),
            fixed_gaze: Some(GazeOffset { right: 0, up: -50 }),
            alpha: None,
        }
    }

    #[test]
    fn a_headset_asks_for_ten_bit_and_medium_foveation_unless_chosen() {
        let open = headset_defaults(Settings::default());
        assert_eq!(open.codec, Some(Codec::H265TenBit));
        assert_eq!(open.foveation, Some(Thousandths(750)));
        assert_eq!(headset_defaults(choices()), choices());
    }

    #[test]
    fn choices_survive_a_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), Settings::default());
        save(dir.path(), &choices()).unwrap();
        assert_eq!(load(dir.path()).unwrap(), choices());
        let partial = Settings {
            pacing: Some(Thousandths(0)),
            microphone: Some(true),
            ..Settings::default()
        };
        save(dir.path(), &partial).unwrap();
        assert_eq!(
            load(dir.path()).unwrap(),
            Settings {
                pacing: Some(Thousandths(0)),
                ..Settings::default()
            }
        );
    }

    #[test]
    fn the_file_names_its_units() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &choices()).unwrap();
        let text = fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "codec": "h265",
                "eye-size": {"width": 2160, "height": 2160},
                "refresh-millihertz": 120_000,
                "bitrate-bps": 80_000_000,
                "bitrate-mode": "adaptive",
                "min-bitrate-bps": 20_000_000,
                "pacing-thousandths": 300,
                "min-parity-thousandths": 50,
                "max-parity-thousandths": 250,
                "foveation-thousandths": 700,
                "fovea-thousandths": 180,
                "fixed-gaze-decidegrees": {"right": 0, "up": -50},
            })
        );
    }

    #[test]
    fn unknown_keys_are_ignored_and_bad_files_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(&path, r#"{"bitrate-bps": 30000000, "later": 1}"#).unwrap();
        assert_eq!(
            load(dir.path()).unwrap(),
            Settings {
                bitrate_bps: Some(30_000_000),
                ..Settings::default()
            }
        );
        fs::write(&path, r#"{"bitrate-mode": "sometimes"}"#).unwrap();
        let error = load(dir.path()).unwrap_err().to_string();
        assert!(error.contains(FILE_NAME), "{error}");
        assert!(error.ends_with("fix or delete it"), "{error}");
    }

    #[test]
    fn a_1_3_server_takes_the_settings_of_1_0() {
        let version = |minor| ProtocolVersion { major: 1, minor };
        assert_eq!(
            offered_by(version(3)),
            [
                Setting::Codec,
                Setting::EyeSize,
                Setting::RefreshRate,
                Setting::Bitrate,
                Setting::BitrateMode
            ]
        );
        assert_eq!(offered_by(version(5)).len(), Setting::ALL.len() - 3);
        assert_eq!(offered_by(version(6)).len(), Setting::ALL.len() - 2);
        assert_eq!(offered_by(version(7)), Setting::ALL);
        assert_eq!(offered_by(ProtocolVersion { major: 2, minor: 4 }), []);
    }

    #[test]
    fn configure_puts_the_eye_size_in_hello_and_asks_for_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ClientConfig::new(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 9770)),
            Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: TrackingSet::empty(),
                audio: AudioSet::empty(),
            },
            ViewSize {
                width: 1832,
                height: 1920,
            },
            Vec::new(),
            ClientKeys::open(dir.path()).unwrap(),
        );
        configure(
            &mut config,
            &Settings {
                microphone: Some(true),
                ..choices()
            },
        );
        assert_eq!(config.view_size, choices().view_size.unwrap());
        assert_eq!(
            config.settings_request,
            Settings {
                refresh_millihertz: None,
                ..choices()
            }
        );
    }
}
