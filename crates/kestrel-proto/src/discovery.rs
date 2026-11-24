//! The mDNS advertisement of a server (protocol.md section 10): the service
//! type and the keys of its TXT record.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

use crate::control::ProtocolVersion;

/// DNS-SD service type and domain.
pub const SERVICE_TYPE: &str = "_kestrelvr._udp.local.";

/// Longest DNS label, and so the longest instance name, in bytes.
pub const MAX_INSTANCE_NAME_BYTES: usize = 63;

/// Longest `name` value: a TXT string is at most 255 bytes, and `name=`
/// takes 5 of them.
pub const MAX_TXT_NAME_BYTES: usize = 250;

/// The value of `txtvers` this version writes and reads.
pub const TXT_VERSION: &str = "1";

/// The first 16 bytes of the SHA-256 of a server's static public key.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub [u8; 16]);

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

impl FromStr for Fingerprint {
    type Err = AdvertisementError;

    fn from_str(hex: &str) -> Result<Self, Self::Err> {
        let invalid = || AdvertisementError::Invalid("fp");
        if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid());
        }
        let mut fingerprint = [0; 16];
        for (byte, pair) in fingerprint
            .iter_mut()
            .zip(hex.as_bytes().as_chunks::<2>().0)
        {
            let pair = std::str::from_utf8(pair).map_err(|_| invalid())?;
            *byte = u8::from_str_radix(pair, 16).map_err(|_| invalid())?;
        }
        Ok(Self(fingerprint))
    }
}

/// Why a TXT record is not a server advertisement this version can use.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AdvertisementError {
    #[error("the TXT record has no {0} key")]
    Missing(&'static str),
    #[error("the TXT record's {0} value is malformed")]
    Invalid(&'static str),
    #[error("the TXT record has format {0}, this build reads format {TXT_VERSION}")]
    UnknownFormat(String),
}

/// What a server advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertisement {
    /// The server name, as in `Welcome`.
    pub name: String,
    pub version: ProtocolVersion,
    pub fingerprint: Fingerprint,
    /// The server's UDP port, when it uses a fixed one.
    pub udp_port: Option<u16>,
}

impl Advertisement {
    /// The DNS-SD instance name: the server name cut to a DNS label.
    #[must_use]
    pub fn instance_name(&self) -> &str {
        truncate(&self.name, MAX_INSTANCE_NAME_BYTES)
    }

    /// The SRV target host: `kestrelvr-` and the first 8 hex digits of the
    /// fingerprint.
    #[must_use]
    pub fn host_name(&self) -> String {
        let fingerprint = self.fingerprint.to_string();
        format!("kestrelvr-{}.local.", &fingerprint[..8])
    }

    /// The TXT record's keys and values, `txtvers` first.
    #[must_use]
    pub fn txt(&self) -> Vec<(&'static str, String)> {
        let mut txt = vec![
            ("txtvers", TXT_VERSION.to_owned()),
            ("name", truncate(&self.name, MAX_TXT_NAME_BYTES).to_owned()),
            (
                "proto",
                format!("{}.{}", self.version.major, self.version.minor),
            ),
            ("fp", self.fingerprint.to_string()),
        ];
        if let Some(port) = self.udp_port {
            txt.push(("udp", port.to_string()));
        }
        txt
    }

    /// Reads a TXT record through `value`, which returns the value of a
    /// key. Unknown keys are ignored. Without `name`, the server name is
    /// `instance`. The name passes through [`printable`], since any host on
    /// the network can send one.
    ///
    /// # Errors
    ///
    /// Fails if `txtvers` is not [`TXT_VERSION`], `proto` or `fp` is
    /// missing, or a value is malformed.
    pub fn from_txt<'a>(
        instance: &str,
        value: impl Fn(&str) -> Option<&'a str>,
    ) -> Result<Self, AdvertisementError> {
        let txt_version = value("txtvers").ok_or(AdvertisementError::Missing("txtvers"))?;
        if txt_version != TXT_VERSION {
            return Err(AdvertisementError::UnknownFormat(txt_version.to_owned()));
        }
        let version = value("proto").ok_or(AdvertisementError::Missing("proto"))?;
        let version = version
            .split_once('.')
            .and_then(|(major, minor)| {
                Some(ProtocolVersion {
                    major: major.parse().ok()?,
                    minor: minor.parse().ok()?,
                })
            })
            .ok_or(AdvertisementError::Invalid("proto"))?;
        let fingerprint = value("fp")
            .ok_or(AdvertisementError::Missing("fp"))?
            .parse()?;
        let udp_port = value("udp")
            .map(|port| port.parse().map_err(|_| AdvertisementError::Invalid("udp")))
            .transpose()?;
        let name = value("name")
            .filter(|name| !name.is_empty())
            .unwrap_or(instance);
        Ok(Self {
            name: printable(name, MAX_TXT_NAME_BYTES),
            version,
            fingerprint,
            udp_port,
        })
    }
}

/// A name received from the network, safe to print to a terminal or log:
/// control characters, which could move the cursor or clear the screen,
/// become U+FFFD, and the result is cut to at most `max` bytes.
#[must_use]
pub fn printable(text: &str, max: usize) -> String {
    let text: String = text
        .chars()
        .map(|c| {
            if c.is_control() {
                char::REPLACEMENT_CHARACTER
            } else {
                c
            }
        })
        .collect();
    truncate(&text, max).to_owned()
}

/// `text` cut to at most `max` bytes at a character boundary.
fn truncate(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use proptest::prelude::*;

    use super::*;

    fn advertisement() -> Advertisement {
        Advertisement {
            name: "Desk PC".into(),
            version: ProtocolVersion { major: 1, minor: 3 },
            fingerprint: Fingerprint([0xab; 16]),
            udp_port: Some(9771),
        }
    }

    fn read(instance: &str, txt: &[(&str, &str)]) -> Result<Advertisement, AdvertisementError> {
        let map: HashMap<_, _> = txt.iter().copied().collect();
        Advertisement::from_txt(instance, |key| map.get(key).copied())
    }

    #[test]
    fn txt_record_lists_every_key() {
        let txt = advertisement().txt();
        assert_eq!(
            txt,
            [
                ("txtvers", "1".to_owned()),
                ("name", "Desk PC".to_owned()),
                ("proto", "1.3".to_owned()),
                ("fp", "ab".repeat(16)),
                ("udp", "9771".to_owned()),
            ]
        );
        assert_eq!(advertisement().host_name(), "kestrelvr-abababab.local.");
    }

    #[test]
    fn a_name_with_control_characters_cannot_reach_the_terminal() {
        let fp = "ab".repeat(16);
        let advertisement = read(
            "a",
            &[
                ("txtvers", "1"),
                ("name", "PC\u{1b}[2J\nnext"),
                ("proto", "1.2"),
                ("fp", &fp),
            ],
        )
        .unwrap();
        assert_eq!(advertisement.name, "PC\u{fffd}[2J\u{fffd}next");
        assert_eq!(printable(&"é".repeat(40), 63).len(), 62);
    }

    #[test]
    fn unknown_keys_are_ignored_and_udp_is_optional() {
        let fp = "00112233445566778899aabbccddeeff";
        let read = read(
            "Desk",
            &[("txtvers", "1"), ("proto", "2.0"), ("fp", fp), ("x", "y")],
        )
        .unwrap();
        assert_eq!(read.name, "Desk");
        assert_eq!(read.version, ProtocolVersion { major: 2, minor: 0 });
        assert_eq!(read.fingerprint.to_string(), fp);
        assert_eq!(read.udp_port, None);
    }

    #[test]
    fn unusable_records_are_refused() {
        let fp = "00112233445566778899aabbccddeeff";
        assert_eq!(
            read("a", &[("txtvers", "2"), ("proto", "1.3"), ("fp", fp)]),
            Err(AdvertisementError::UnknownFormat("2".into()))
        );
        assert_eq!(
            read("a", &[("proto", "1.3"), ("fp", fp)]),
            Err(AdvertisementError::Missing("txtvers"))
        );
        assert_eq!(
            read("a", &[("txtvers", "1"), ("fp", fp)]),
            Err(AdvertisementError::Missing("proto"))
        );
        assert_eq!(
            read("a", &[("txtvers", "1"), ("proto", "1"), ("fp", fp)]),
            Err(AdvertisementError::Invalid("proto"))
        );
        assert_eq!(
            read("a", &[("txtvers", "1"), ("proto", "1.3"), ("fp", "abc")]),
            Err(AdvertisementError::Invalid("fp"))
        );
        assert_eq!(
            read(
                "a",
                &[
                    ("txtvers", "1"),
                    ("proto", "1.3"),
                    ("fp", fp),
                    ("udp", "-1")
                ]
            ),
            Err(AdvertisementError::Invalid("udp"))
        );
    }

    #[test]
    fn long_names_are_cut_at_a_character_boundary() {
        let mut long = advertisement();
        long.name = "é".repeat(200);
        assert_eq!(long.instance_name().len(), 62);
        let txt = long.txt();
        assert_eq!(txt[1].1.len(), 250);
    }

    proptest! {
        #[test]
        fn txt_round_trips(
            name in "[^\\p{Cc}]{1,60}",
            major: u16,
            minor: u16,
            fingerprint: [u8; 16],
            udp_port: Option<u16>,
        ) {
            let sent = Advertisement {
                name,
                version: ProtocolVersion { major, minor },
                fingerprint: Fingerprint(fingerprint),
                udp_port,
            };
            let txt: HashMap<_, _> = sent.txt().into_iter().collect();
            let received = Advertisement::from_txt(sent.instance_name(), |key| {
                txt.get(key).map(String::as_str)
            });
            prop_assert_eq!(received, Ok(sent));
        }
    }
}
