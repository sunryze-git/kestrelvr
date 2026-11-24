//! Text the pages show, kept apart from the widgets so it can be tested.

use std::collections::HashMap;
use std::net::SocketAddr;

use kestrel_dbus::{OpenXrRuntime, SessionState, telemetry};

use crate::bridge::Snapshot;

/// A headset's name, or what to call one that sent none.
pub fn device_name(name: &str) -> &str {
    if name.is_empty() {
        "Unnamed headset"
    } else {
        name
    }
}

/// The default OpenXR runtime and the manifest that selects it.
pub fn openxr_runtime(runtime: &OpenXrRuntime) -> String {
    let name = if runtime.kestrel {
        "KestrelVR"
    } else if runtime.name.is_empty() {
        "Unnamed runtime"
    } else {
        &runtime.name
    };
    if runtime.manifest.is_empty() {
        "None, so OpenXR apps find no runtime".to_owned()
    } else {
        format!("{name}, from {}", runtime.manifest)
    }
}

/// The IP address of `address`, or `address` itself if it is not a socket
/// address.
pub fn ip(address: &str) -> String {
    address
        .parse::<SocketAddr>()
        .map_or_else(|_| address.to_owned(), |address| address.ip().to_string())
}

/// The port of `address`, if it is a socket address.
pub fn port(address: &str) -> Option<u16> {
    address
        .parse::<SocketAddr>()
        .ok()
        .map(|address| address.port())
}

/// The first 16 digits of a public key in groups of four, enough to tell
/// keys apart at a glance.
pub fn short_key(key: &str) -> String {
    let digits: Vec<char> = key.chars().take(16).collect();
    digits
        .chunks(4)
        .map(|group| group.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A pairing time in RFC 3339 as local time, such as "23 November 2026,
/// 10:00", or the text itself if it does not parse.
pub fn paired_at(rfc3339: &str) -> String {
    gtk::glib::DateTime::from_iso8601(rfc3339, None)
        .and_then(|time| time.to_local())
        .and_then(|time| time.format("%-d %B %Y, %H:%M"))
        .map_or_else(|_| rfc3339.to_owned(), |text| text.to_string())
}

/// The six digits of a pairing code typed with or without spaces.
pub fn pairing_code(text: &str) -> Option<String> {
    let digits: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    (digits.len() == 6 && digits.chars().all(|c| c.is_ascii_digit())).then_some(digits)
}

/// The headline of the status page and the line under it.
pub fn session_headline(snapshot: &Snapshot) -> (String, String) {
    let headset = device_name(&snapshot.headset.name);
    let listening = match port(&snapshot.address) {
        Some(port) => format!("Headsets connect to this PC on port {port}."),
        None => "kestrel-server cannot listen for headsets. See the error below.".to_owned(),
    };
    match snapshot.state.parse() {
        Ok(SessionState::Streaming) => (
            format!("Streaming to {headset}"),
            format!("Connected from {}.", ip(&snapshot.headset.address)),
        ),
        Ok(SessionState::LinkLost) => (
            format!("Lost the link to {headset}"),
            "The session waits for the headset to come back.".to_owned(),
        ),
        Ok(SessionState::Starting) => ("Starting a session".to_owned(), listening),
        Ok(SessionState::Waiting) => ("Waiting for a headset".to_owned(), listening),
        Ok(SessionState::Idle) if snapshot.devices.is_empty() => (
            "No headset paired".to_owned(),
            "Pair a headset to stream to it from this PC.".to_owned(),
        ),
        Ok(SessionState::Idle) => (
            "Ready".to_owned(),
            format!("{listening} A session starts when one does."),
        ),
        Err(_) => (snapshot.state.clone(), listening),
    }
}

pub fn milliseconds(value: f64) -> String {
    format!("{value:.1} ms")
}

pub fn mbps(value: f64) -> String {
    format!("{value:.1} Mbit/s")
}

pub fn count(value: f64) -> String {
    format!("{value:.0}")
}

/// A stage of the `Telemetry` property and its label.
pub const STAGE_LABELS: [(&str, &str); 11] = [
    ("commit-to-encode", "Wait for the encoder"),
    ("encode", "Encode"),
    ("gpu-encode", "GPU encode"),
    ("send", "Send"),
    ("commit-to-sent", "Commit to sent"),
    ("commit-to-received", "Commit to received"),
    ("decode", "Decode"),
    ("commit-to-decoded", "Commit to decoded"),
    ("commit-to-presented", "Commit to composited"),
    ("audio", "Audio, sink to playback"),
    ("microphone", "Microphone, capture to source"),
];

/// p50 and p99 of `stage` in milliseconds, if the last second measured it.
pub fn latency(values: &HashMap<String, f64>, stage: &str) -> Option<(f64, f64)> {
    Some((
        *values.get(&telemetry::p50_key(stage))?,
        *values.get(&telemetry::p99_key(stage))?,
    ))
}

/// Where a frame's median time goes, from Monado handing it to the session
/// to the headset compositing it.
#[derive(Debug, Clone, PartialEq)]
pub struct Breakdown {
    /// Commit to composited, median.
    pub total_ms: f64,
    pub segments: [(&'static str, f64); 4],
}

/// The breakdown of the median frame, from the medians of the commit-to
/// stages. Medians do not add up exactly, so a segment is the difference of
/// two medians, at least 0.
pub fn breakdown(values: &HashMap<String, f64>) -> Option<Breakdown> {
    let median = |stage| values.get(&telemetry::p50_key(stage)).copied();
    let sent = median("commit-to-sent")?;
    let received = median("commit-to-received")?;
    let decoded = median("commit-to-decoded")?;
    let composited = median("commit-to-presented")?;
    Some(Breakdown {
        total_ms: composited,
        segments: [
            ("Encode and send", sent),
            ("Network", (received - sent).max(0.0)),
            ("Decode", (decoded - received).max(0.0)),
            ("Wait and composite", (composited - decoded).max(0.0)),
        ],
    })
}

#[cfg(test)]
mod tests {
    use kestrel_dbus::{Device, Headset};

    use super::*;

    fn snapshot(state: &str) -> Snapshot {
        Snapshot {
            address: "0.0.0.0:9770".into(),
            state: state.into(),
            headset: Headset {
                name: "Steam Frame".into(),
                address: "10.26.0.80:41000".into(),
                public_key: "ab".repeat(32),
            },
            devices: vec![Device {
                public_key: "ab".repeat(32),
                name: "Steam Frame".into(),
                paired_at: "2026-11-23T10:00:00Z".into(),
            }],
            ..Snapshot::default()
        }
    }

    #[test]
    fn headlines_follow_the_session() {
        let headline = |snapshot: &Snapshot| session_headline(snapshot);
        assert_eq!(
            headline(&snapshot("streaming")),
            (
                "Streaming to Steam Frame".into(),
                "Connected from 10.26.0.80.".into()
            )
        );
        assert_eq!(
            headline(&snapshot("idle")),
            (
                "Ready".into(),
                "Headsets connect to this PC on port 9770. A session starts when one does.".into()
            )
        );
        let unpaired = Snapshot {
            devices: Vec::new(),
            ..snapshot("idle")
        };
        assert_eq!(headline(&unpaired).0, "No headset paired");
        let unbound = Snapshot {
            address: String::new(),
            ..snapshot("waiting")
        };
        assert_eq!(
            headline(&unbound).1,
            "kestrel-server cannot listen for headsets. See the error below."
        );
    }

    #[test]
    fn codes_take_six_digits_with_or_without_spaces() {
        assert_eq!(pairing_code("483 920"), Some("483920".into()));
        assert_eq!(pairing_code(" 483920 "), Some("483920".into()));
        assert_eq!(pairing_code("48392"), None);
        assert_eq!(pairing_code("48392a"), None);
        assert_eq!(pairing_code("4839201"), None);
    }

    #[test]
    fn keys_and_addresses_are_shortened() {
        assert_eq!(short_key(&"0f1e".repeat(16)), "0f1e 0f1e 0f1e 0f1e");
        assert_eq!(ip("10.26.0.80:41000"), "10.26.0.80");
        assert_eq!(ip("headset"), "headset");
        assert_eq!(port("[::]:9770"), Some(9770));
        assert_eq!(device_name(""), "Unnamed headset");
        assert_eq!(paired_at("yesterday"), "yesterday");
        assert!(paired_at("2026-11-23T10:00:00Z").contains("November 2026"));
    }

    #[test]
    fn the_breakdown_splits_the_median_frame() {
        let values: HashMap<String, f64> = [
            ("commit-to-sent-p50-ms", 3.0),
            ("commit-to-received-p50-ms", 4.5),
            ("commit-to-decoded-p50-ms", 4.25),
            ("commit-to-presented-p50-ms", 9.0),
        ]
        .map(|(key, value)| (key.to_owned(), value))
        .into();
        assert_eq!(
            breakdown(&values),
            Some(Breakdown {
                total_ms: 9.0,
                segments: [
                    ("Encode and send", 3.0),
                    ("Network", 1.5),
                    ("Decode", 0.0),
                    ("Wait and composite", 4.75),
                ],
            })
        );
        let mut partial = values;
        partial.remove("commit-to-presented-p50-ms");
        assert_eq!(breakdown(&partial), None);
    }

    #[test]
    fn every_stage_has_a_label() {
        let labelled: Vec<&str> = STAGE_LABELS.iter().map(|(stage, _)| *stage).collect();
        assert_eq!(labelled, telemetry::STAGES);
    }

    #[test]
    fn the_runtime_is_named_with_its_manifest() {
        let mut runtime = OpenXrRuntime {
            name: "SteamVR".into(),
            manifest: "/home/u/.config/openxr/1/active_runtime.json".into(),
            ..OpenXrRuntime::default()
        };
        assert_eq!(
            openxr_runtime(&runtime),
            "SteamVR, from /home/u/.config/openxr/1/active_runtime.json"
        );
        runtime.kestrel = true;
        assert!(openxr_runtime(&runtime).starts_with("KestrelVR, from "));
        runtime.manifest.clear();
        assert_eq!(
            openxr_runtime(&runtime),
            "None, so OpenXR apps find no runtime"
        );
    }
}
