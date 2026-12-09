//! The daemon's settings, kept in `settings.json` in the key directory.

use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::Context;
use kestrel_proto::DEFAULT_PORT;
use kestrel_session_link::{StreamDefaults, ViewEye};
use serde::{Deserialize, Serialize};

pub const LISTEN: &str = "listen";
pub const UDP_PORT: &str = "udp-port";
pub const ADVERTISED_UDP_PORT: &str = "advertised-udp-port";
pub const NAME: &str = "name";
pub const ADVERTISE: &str = "advertise";
pub const MICROPHONE: &str = "microphone";
pub const BITRATE: &str = "bitrate";
pub const FOVEATION: &str = "foveation";
pub const TEN_BIT: &str = "ten-bit";
pub const SLIMEVR: &str = "slimevr";
pub const VIEW_EYE: &str = "view-eye";
pub const FINGER_TRACKING: &str = "finger-tracking";

/// Every setting, in the order `kestrel config get` lists them.
pub const KEYS: [&str; 12] = [
    LISTEN,
    UDP_PORT,
    ADVERTISED_UDP_PORT,
    NAME,
    ADVERTISE,
    MICROPHONE,
    BITRATE,
    FOVEATION,
    TEN_BIT,
    SLIMEVR,
    VIEW_EYE,
    FINGER_TRACKING,
];

/// Longest server name, in bytes.
const MAX_NAME_BYTES: usize = 255;

/// The bitrate setting's value for the session's default.
const AUTO: &str = "auto";

/// Bitrates the bitrate setting takes, in Mbit/s per eye: the range of the
/// headset lobby's bitrate stepper.
const BITRATES_MBPS: RangeInclusive<u32> = 10..=200;

/// The values the user set. A missing value means the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listen: Option<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    udp_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    advertised_udp_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    advertise: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    microphone: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bitrate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    foveation: Option<Foveation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ten_bit: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slimevr: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    view_eye: Option<ViewEye>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finger_tracking: Option<bool>,
}

/// The foveation setting's values: off, or a strength the session and the
/// headset's lobby know by name (`kestrel_foveation::Level`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Foveation {
    Off,
    Light,
    Medium,
    Strong,
}

impl Foveation {
    const ALL: [Self; 4] = [Self::Off, Self::Light, Self::Medium, Self::Strong];

    /// The value as `kestrel config` and kestrel-session's `--foveation`
    /// take it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Light => "light",
            Self::Medium => "medium",
            Self::Strong => "strong",
        }
    }
}

impl Settings {
    /// TCP address headsets connect to. UDP binds the same IP.
    pub fn listen(&self) -> SocketAddr {
        self.listen
            .unwrap_or(SocketAddr::from((Ipv4Addr::UNSPECIFIED, DEFAULT_PORT)))
    }

    /// UDP port the session binds, 0 for any free one.
    pub fn udp_port(&self) -> u16 {
        self.udp_port.unwrap_or(0)
    }

    /// UDP port named to headsets instead of the bound one.
    pub fn advertised_udp_port(&self) -> Option<u16> {
        self.advertised_udp_port
    }

    /// Server name shown on the headset: the host name unless set.
    pub fn name(&self) -> String {
        self.name.clone().unwrap_or_else(host_name)
    }

    /// Whether to advertise the server over mDNS. Off unless set, since the
    /// advertisement tells every network the PC joins its name and a stable
    /// key fingerprint.
    pub fn advertise(&self) -> bool {
        self.advertise.unwrap_or(false)
    }

    /// The UDP port the server advertises, when it uses a fixed one.
    pub fn fixed_udp_port(&self) -> Option<u16> {
        self.advertised_udp_port
            .or(Some(self.udp_port()).filter(|port| *port != 0))
    }

    /// Whether the headset's microphone streams to the PC. Off unless set,
    /// so that nothing records the room around the headset without the
    /// user asking.
    pub fn microphone(&self) -> bool {
        self.microphone.unwrap_or(false)
    }

    /// Each eye's bitrate in Mbit/s: fixed, or the most in adaptive mode.
    /// `None` leaves the session's default, which scales with the display
    /// rate. The session holds the bitrate a headset asks for to at most
    /// this.
    pub fn bitrate(&self) -> Option<u32> {
        self.bitrate
    }

    /// The foveation a session uses for a headset that does not ask for
    /// its own. Medium unless set (results/frame-worn.md).
    pub fn foveation(&self) -> Foveation {
        self.foveation.unwrap_or(Foveation::Medium)
    }

    /// Whether a session streams 10-bit to a headset that leaves the bit
    /// depth to the PC, where both sides support it. On unless set
    /// (results/ten-bit.md).
    pub fn ten_bit(&self) -> bool {
        self.ten_bit.unwrap_or(true)
    }

    /// Whether the session gives apps the trackers of the SlimeVR server on
    /// this PC and sends that server the headset and controller poses
    /// (docs/slimevr.md). Off unless set.
    pub fn slimevr(&self) -> bool {
        self.slimevr.unwrap_or(false)
    }

    /// The headset eye the VR View shows (docs/view.md). Left unless set.
    pub fn view_eye(&self) -> ViewEye {
        self.view_eye.unwrap_or_default()
    }

    /// Whether apps get hand tracking from the finger curls the headset's
    /// controllers send (docs/session.md). Off unless set.
    pub fn finger_tracking(&self) -> bool {
        self.finger_tracking.unwrap_or(false)
    }

    /// The settings a running session applies to the next headset.
    pub fn stream_defaults(&self) -> StreamDefaults {
        StreamDefaults {
            bitrate_mbps: self.bitrate(),
            foveation: self.foveation().name().into(),
            ten_bit: self.ten_bit(),
        }
    }

    /// Every setting with its current value as text.
    pub fn values(&self) -> HashMap<String, String> {
        KEYS.iter()
            .map(|key| ((*key).to_owned(), self.value(key).unwrap_or_default()))
            .collect()
    }

    fn value(&self, key: &str) -> Option<String> {
        Some(match key {
            LISTEN => self.listen().to_string(),
            UDP_PORT => self.udp_port().to_string(),
            ADVERTISED_UDP_PORT => self
                .advertised_udp_port
                .map_or_default(|port| port.to_string()),
            NAME => self.name(),
            ADVERTISE => on_off(self.advertise()).into(),
            MICROPHONE => on_off(self.microphone()).into(),
            BITRATE => self
                .bitrate
                .map_or_else(|| AUTO.to_owned(), |mbps| mbps.to_string()),
            FOVEATION => self.foveation().name().to_owned(),
            TEN_BIT => on_off(self.ten_bit()).into(),
            SLIMEVR => on_off(self.slimevr()).into(),
            VIEW_EYE => self.view_eye().name().to_owned(),
            FINGER_TRACKING => on_off(self.finger_tracking()).into(),
            _ => return None,
        })
    }

    /// Sets `key` from text. The error is a message for the user.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let value = value.trim();
        match key {
            LISTEN => {
                self.listen = Some(value.parse().map_err(|_| {
                    format!(
                        "The {LISTEN} setting takes an IP address and port, such as 0.0.0.0:9770."
                    )
                })?);
            }
            UDP_PORT => self.udp_port = Some(port(UDP_PORT, value)?),
            ADVERTISED_UDP_PORT => {
                self.advertised_udp_port =
                    Some(port(ADVERTISED_UDP_PORT, value)?).filter(|port| *port != 0);
            }
            NAME => {
                if value.is_empty() || value.len() > MAX_NAME_BYTES {
                    return Err(format!(
                        "The {NAME} setting takes 1 to {MAX_NAME_BYTES} bytes of text."
                    ));
                }
                self.name = Some(value.to_owned());
            }
            ADVERTISE => {
                self.advertise = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(format!("The {ADVERTISE} setting takes on or off.")),
                });
            }
            MICROPHONE => {
                self.microphone = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(format!("The {MICROPHONE} setting takes on or off.")),
                });
            }
            TEN_BIT => {
                self.ten_bit = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(format!("The {TEN_BIT} setting takes on or off.")),
                });
            }
            SLIMEVR => {
                self.slimevr = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(format!("The {SLIMEVR} setting takes on or off.")),
                });
            }
            FINGER_TRACKING => {
                self.finger_tracking = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(format!("The {FINGER_TRACKING} setting takes on or off.")),
                });
            }
            BITRATE => {
                self.bitrate = if value == AUTO {
                    None
                } else {
                    Some(
                        value
                            .parse()
                            .ok()
                            .filter(|mbps| BITRATES_MBPS.contains(mbps))
                            .ok_or_else(|| {
                                format!(
                                    "The {BITRATE} setting takes {AUTO} or a bitrate in Mbit/s \
                                     per eye from {} to {}.",
                                    BITRATES_MBPS.start(),
                                    BITRATES_MBPS.end()
                                )
                            })?,
                    )
                };
            }
            FOVEATION => {
                self.foveation = Some(
                    Foveation::ALL
                        .into_iter()
                        .find(|level| level.name() == value)
                        .ok_or_else(|| {
                            format!("The {FOVEATION} setting takes off, light, medium or strong.")
                        })?,
                );
            }
            VIEW_EYE => {
                self.view_eye = Some(
                    ViewEye::from_name(value)
                        .ok_or_else(|| format!("The {VIEW_EYE} setting takes left or right."))?,
                );
            }
            _ => return Err(unknown(key)),
        }
        Ok(())
    }

    /// Returns `key` to its default.
    pub fn reset(&mut self, key: &str) -> Result<(), String> {
        match key {
            LISTEN => self.listen = None,
            UDP_PORT => self.udp_port = None,
            ADVERTISED_UDP_PORT => self.advertised_udp_port = None,
            NAME => self.name = None,
            ADVERTISE => self.advertise = None,
            MICROPHONE => self.microphone = None,
            BITRATE => self.bitrate = None,
            FOVEATION => self.foveation = None,
            TEN_BIT => self.ten_bit = None,
            SLIMEVR => self.slimevr = None,
            VIEW_EYE => self.view_eye = None,
            FINGER_TRACKING => self.finger_tracking = None,
            _ => return Err(unknown(key)),
        }
        Ok(())
    }
}

/// A switch setting as text.
pub fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn port(key: &str, value: &str) -> Result<u16, String> {
    value
        .parse()
        .map_err(|_| format!("The {key} setting takes a port number from 0 to 65535."))
}

fn unknown(key: &str) -> String {
    format!(
        "There is no setting {key:?}. The settings are {}.",
        KEYS.join(", ")
    )
}

fn host_name() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "KestrelVR".into())
}

/// Reads the settings at `path`, or the defaults if there is no file.
pub fn load(path: &Path) -> anyhow::Result<Settings> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "{} is not valid; fix or delete it to use the defaults",
                path.display()
            )
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Settings::default()),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Writes `settings` to a temporary file next to `path` and renames it into
/// place.
pub fn save(path: &Path, settings: &Settings) -> anyhow::Result<()> {
    let mut json = serde_json::to_vec_pretty(settings)?;
    json.push(b'\n');
    let temp = path.with_extension("json.tmp");
    let write = || -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(&json)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    };
    write().with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_standard_port_and_the_host_name() {
        let settings = Settings::default();
        let values = settings.values();
        assert_eq!(values[LISTEN], "0.0.0.0:9770");
        assert_eq!(values[UDP_PORT], "0");
        assert_eq!(values[ADVERTISED_UDP_PORT], "");
        assert_eq!(values[NAME], host_name());
        assert_eq!(values[ADVERTISE], "off");
        assert_eq!(values[MICROPHONE], "off");
        assert_eq!(values[BITRATE], "auto");
        assert_eq!(values[FOVEATION], "medium");
        assert_eq!(values[TEN_BIT], "on");
        assert_eq!(values[SLIMEVR], "off");
        assert_eq!(values[VIEW_EYE], "left");
        assert_eq!(values[FINGER_TRACKING], "off");
        assert_eq!(values.len(), KEYS.len());
        assert_eq!(settings.fixed_udp_port(), None);
    }

    #[test]
    fn values_are_checked_and_reset() {
        let mut settings = Settings::default();
        settings.set(LISTEN, " 127.0.0.1:9771 ").unwrap();
        settings.set(ADVERTISED_UDP_PORT, "9772").unwrap();
        settings.set(NAME, "Desk PC").unwrap();
        assert_eq!(settings.listen(), "127.0.0.1:9771".parse().unwrap());
        assert_eq!(settings.advertised_udp_port(), Some(9772));
        assert_eq!(settings.name(), "Desk PC");
        assert_eq!(settings.fixed_udp_port(), Some(9772));
        settings.set(ADVERTISED_UDP_PORT, "0").unwrap();
        assert_eq!(settings.advertised_udp_port(), None);
        settings.set(UDP_PORT, "9773").unwrap();
        assert_eq!(settings.fixed_udp_port(), Some(9773));
        settings.set(ADVERTISE, "on").unwrap();
        assert!(settings.advertise());
        assert!(
            settings
                .set(ADVERTISE, "no")
                .unwrap_err()
                .contains("on or off")
        );

        assert!(
            settings
                .set(LISTEN, "9770")
                .unwrap_err()
                .contains("0.0.0.0:9770")
        );
        assert!(settings.set(UDP_PORT, "70000").is_err());
        assert!(settings.set(NAME, "").is_err());
        assert!(
            settings
                .set("volume", "1")
                .unwrap_err()
                .contains("listen, udp-port")
        );

        settings.set(MICROPHONE, "on").unwrap();
        assert!(settings.microphone());
        assert!(
            settings
                .set(MICROPHONE, "yes")
                .unwrap_err()
                .contains("on or off")
        );
        settings.reset(MICROPHONE).unwrap();
        assert!(!settings.microphone());

        settings.reset(LISTEN).unwrap();
        assert_eq!(settings.listen().port(), 9770);
        assert!(settings.reset("volume").is_err());
    }

    #[test]
    fn finger_tracking_is_off_unless_turned_on() {
        let mut settings = Settings::default();
        assert!(!settings.finger_tracking());
        settings.set(FINGER_TRACKING, " on ").unwrap();
        assert!(settings.finger_tracking());
        assert_eq!(settings.values()[FINGER_TRACKING], "on");
        assert_eq!(
            settings.set(FINGER_TRACKING, "yes").unwrap_err(),
            "The finger-tracking setting takes on or off."
        );
        assert!(settings.finger_tracking());
        settings.reset(FINGER_TRACKING).unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn ten_bit_is_on_unless_turned_off() {
        let mut settings = Settings::default();
        assert!(settings.ten_bit());
        assert_eq!(settings.values()[TEN_BIT], "on");
        settings.set(TEN_BIT, "off").unwrap();
        assert!(!settings.ten_bit());
        assert!(settings.set(TEN_BIT, "10").is_err());
        settings.reset(TEN_BIT).unwrap();
        assert!(settings.ten_bit());
    }

    #[test]
    fn slimevr_is_off_unless_turned_on() {
        let mut settings = Settings::default();
        assert!(!settings.slimevr());
        assert_eq!(settings.values()[SLIMEVR], "off");
        settings.set(SLIMEVR, " on ").unwrap();
        assert!(settings.slimevr());
        assert_eq!(settings.values()[SLIMEVR], "on");
        assert_eq!(
            settings.set(SLIMEVR, "yes").unwrap_err(),
            "The slimevr setting takes on or off."
        );
        assert!(settings.slimevr());
        settings.reset(SLIMEVR).unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn the_view_eye_is_left_unless_set() {
        let mut settings = Settings::default();
        assert_eq!(settings.view_eye(), ViewEye::Left);
        settings.set(VIEW_EYE, " right ").unwrap();
        assert_eq!(settings.view_eye(), ViewEye::Right);
        assert_eq!(settings.values()[VIEW_EYE], "right");
        assert_eq!(
            settings.set(VIEW_EYE, "both").unwrap_err(),
            "The view-eye setting takes left or right."
        );
        assert_eq!(settings.view_eye(), ViewEye::Right);
        settings.reset(VIEW_EYE).unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn foveation_is_off_or_a_level_the_session_knows() {
        let mut settings = Settings::default();
        assert_eq!(settings.foveation(), Foveation::Medium);
        for level in kestrel_foveation::Level::ALL {
            settings.set(FOVEATION, level.name()).unwrap();
            assert_eq!(settings.values()[FOVEATION], level.name());
        }
        assert_eq!(settings.foveation(), Foveation::Strong);
        let error = settings.set(FOVEATION, "70").unwrap_err();
        assert!(error.contains("off, light, medium or strong"), "{error}");
        settings.set(FOVEATION, " light ").unwrap();
        assert_eq!(settings.foveation(), Foveation::Light);
        settings.reset(FOVEATION).unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn the_bitrate_is_auto_or_10_to_200_mbit() {
        let mut settings = Settings::default();
        assert_eq!(settings.bitrate(), None);
        settings.set(BITRATE, " 80 ").unwrap();
        assert_eq!(settings.bitrate(), Some(80));
        assert_eq!(settings.values()[BITRATE], "80");
        for wrong in ["9", "201", "80.5", "-1", "fast", ""] {
            let error = settings.set(BITRATE, wrong).unwrap_err();
            assert!(error.contains("auto or a bitrate"), "{wrong}: {error}");
        }
        assert_eq!(settings.bitrate(), Some(80));
        settings.set(BITRATE, "10").unwrap();
        settings.set(BITRATE, "200").unwrap();
        settings.set(BITRATE, "auto").unwrap();
        assert_eq!(settings.bitrate(), None);
        settings.set(BITRATE, "60").unwrap();
        settings.reset(BITRATE).unwrap();
        assert_eq!(settings, Settings::default());
    }

    #[test]
    fn only_set_values_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(load(&path).unwrap(), Settings::default());
        let mut settings = Settings::default();
        settings.set(UDP_PORT, "9771").unwrap();
        save(&path, &settings).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "{\n  \"udp-port\": 9771\n}\n"
        );
        assert_eq!(load(&path).unwrap(), settings);
        fs::write(&path, "{\"volume\": 1}").unwrap();
        assert!(load(&path).is_err());
    }
}
