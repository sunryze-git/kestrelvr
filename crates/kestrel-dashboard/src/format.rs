//! Text the pages show, kept apart from the widgets so it can be tested.

use std::collections::HashMap;
use std::net::SocketAddr;

use kestrel_dbus::{OpenXrRuntime, SessionState, SlimeVrState, stream_settings, telemetry};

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

/// The SlimeVR row of the status page: the setting, and the session's
/// client while one runs. The session keeps its client until it starts
/// again, so a client can run while the setting is already off.
pub fn slimevr(snapshot: &Snapshot) -> String {
    let enabled = snapshot.settings.get("slimevr").map(String::as_str) != Some("off");
    let state = snapshot.slimevr.state.parse();
    match (enabled, state) {
        (false, Ok(SlimeVrState::Off)) => "Off".to_owned(),
        (false, _) => "Off when the session starts again".to_owned(),
        (true, Ok(SlimeVrState::Off)) => "Waiting for the session".to_owned(),
        (true, Ok(SlimeVrState::NoServer)) => "No server found".to_owned(),
        (true, Ok(SlimeVrState::UnsupportedServer)) => "Unsupported server".to_owned(),
        (true, Ok(SlimeVrState::DriverOff)) => "Driver setting off".to_owned(),
        (true, Ok(SlimeVrState::DriverTaken)) => "Another KestrelVR is connected".to_owned(),
        (true, Ok(SlimeVrState::Connected)) => match snapshot.slimevr.trackers {
            0 => "Connected, no trackers".to_owned(),
            1 => "1 tracker".to_owned(),
            count => format!("{count} trackers"),
        },
        (true, Err(_)) => snapshot.slimevr.state.clone(),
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

/// What stopping the server interrupts, or `None` if neither a headset nor
/// an app uses the session.
pub fn stop_interrupts(snapshot: &Snapshot) -> Option<String> {
    let headset = matches!(
        snapshot.state.parse(),
        Ok(SessionState::Streaming | SessionState::LinkLost)
    )
    .then(|| format!("{} disconnects.", device_name(&snapshot.headset.name)));
    let apps = match snapshot.apps {
        0 => None,
        1 => Some("1 running app loses its VR session.".to_owned()),
        count => Some(format!("{count} running apps lose their VR session.")),
    };
    let parts: Vec<_> = headset.into_iter().chain(apps).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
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
            headset.to_owned(),
            format!("Streaming · {}", ip(&snapshot.headset.address)),
        ),
        Ok(SessionState::LinkLost) => (
            format!("Lost the link to {headset}"),
            "The session waits for the headset to come back.".to_owned(),
        ),
        Ok(SessionState::Starting) => ("Starting the session".to_owned(), listening),
        Ok(SessionState::Waiting) if snapshot.devices.is_empty() => (
            "No headset paired".to_owned(),
            if snapshot.takes_requests {
                "Open KestrelVR on the headset and choose this PC.".to_owned()
            } else {
                "Pair a headset to stream to it from this PC.".to_owned()
            },
        ),
        Ok(SessionState::Waiting) => {
            let apps = match snapshot.apps {
                0 => String::new(),
                1 => " 1 app runs and streams once one does.".to_owned(),
                count => format!(" {count} apps run and stream once one does."),
            };
            (
                "Waiting for a headset".to_owned(),
                format!("{listening}{apps}"),
            )
        }
        Ok(SessionState::Idle) if snapshot.last_error.is_empty() => {
            ("Starting the session".to_owned(), listening)
        }
        Ok(SessionState::Idle) => (
            "Session not running".to_owned(),
            "See the error below.".to_owned(),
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

/// The rows of the `StreamSettings` property, in order, as titles and
/// values. A row is left out when the daemon does not name its values.
pub fn stream_settings(values: &HashMap<String, String>) -> Vec<(&'static str, String)> {
    let text = |key: &str| values.get(key).map(String::as_str);
    let number = |key: &str| text(key).and_then(|value| value.parse::<f64>().ok());
    let mut rows = Vec::new();
    if let Some(codec) = text(stream_settings::CODEC) {
        rows.push(("Codec", codec_name(codec).to_owned()));
    }
    if let Some((width, height)) =
        text(stream_settings::EYE_SIZE).and_then(|size| size.split_once('x'))
    {
        rows.push(("Eye size", format!("{width} × {height} pixels")));
    }
    if let Some(refresh) = text(stream_settings::REFRESH_RATE) {
        rows.push(("Refresh rate", format!("{refresh} Hz")));
    }
    match (
        text(stream_settings::BITRATE_MODE),
        text(stream_settings::BITRATE),
        text(stream_settings::MIN_BITRATE),
    ) {
        (Some(stream_settings::ADAPTIVE), Some(most), Some(least)) => {
            rows.push((
                "Bitrate",
                format!("Adaptive, {least} to {most} Mbit/s per eye"),
            ));
        }
        (Some(_), Some(bitrate), _) => {
            rows.push(("Bitrate", format!("Fixed at {bitrate} Mbit/s per eye")));
        }
        _ => {}
    }
    if let Some(pacing) = number(stream_settings::PACING) {
        rows.push((
            "Pacing",
            if pacing == 0.0 {
                "Off, each frame is sent at once".to_owned()
            } else {
                format!("Over {}% of the frame interval", percent(pacing))
            },
        ));
    }
    if let (Some(least), Some(most)) = (
        number(stream_settings::MIN_PARITY),
        number(stream_settings::MAX_PARITY),
    ) {
        let (least, most) = (percent(least), percent(most));
        let range = if least == most {
            least
        } else {
            format!("{least} to {most}")
        };
        rows.push(("Parity", format!("{range}% of data shards")));
    }
    if let Some(share) = number(stream_settings::FOVEATION) {
        rows.push(("Foveation", foveation(share, values)));
    }
    rows
}

/// The foveation row for a stream that encodes `share` of each eye: off, or
/// where the full-detail band looks and how wide it is.
fn foveation(share: f64, values: &HashMap<String, String>) -> String {
    if share >= 1.0 {
        return "Off".to_owned();
    }
    let center = match values
        .get(stream_settings::FOVEATION_CENTER)
        .map(String::as_str)
    {
        Some(stream_settings::EYE_TRACKED) => "Follows the eyes",
        _ => "Fixed center",
    };
    let band = values
        .get(stream_settings::FOVEA)
        .and_then(|fovea| fovea.parse::<f64>().ok())
        .map_or_else(String::new, |fovea| {
            format!(", full detail over {}% of the view", percent(2.0 * fovea))
        });
    format!("{center}, {}% of each eye encoded{band}", percent(share))
}

fn codec_name(codec: &str) -> &str {
    match codec {
        "h264" => "H.264 8-bit",
        "h265" => "H.265 8-bit",
        "h265-10bit" => "H.265 10-bit",
        "av1" => "AV1 8-bit",
        "av1-10bit" => "AV1 10-bit",
        other => other,
    }
}

/// `share` in percent, with a decimal only where it has one.
fn percent(share: f64) -> String {
    let text = format!("{:.1}", share * 100.0);
    text.strip_suffix(".0").unwrap_or(&text).to_owned()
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
    use kestrel_dbus::{Device, Headset, SlimeVr};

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
    fn stopping_names_the_headset_and_apps_it_interrupts() {
        let mut snapshot = Snapshot {
            state: "waiting".into(),
            ..Snapshot::default()
        };
        assert_eq!(stop_interrupts(&snapshot), None);
        snapshot.apps = 2;
        assert_eq!(
            stop_interrupts(&snapshot).as_deref(),
            Some("2 running apps lose their VR session.")
        );
        snapshot.apps = 1;
        snapshot.headset.name = "Frame".into();
        for state in ["streaming", "link-lost"] {
            snapshot.state = state.into();
            assert_eq!(
                stop_interrupts(&snapshot).as_deref(),
                Some("Frame disconnects. 1 running app loses its VR session.")
            );
        }
    }

    #[test]
    fn headlines_follow_the_session() {
        let headline = |snapshot: &Snapshot| session_headline(snapshot);
        assert_eq!(
            headline(&snapshot("streaming")),
            ("Steam Frame".into(), "Streaming · 10.26.0.80".into())
        );
        assert_eq!(
            headline(&Snapshot {
                apps: 2,
                ..snapshot("waiting")
            }),
            (
                "Waiting for a headset".into(),
                "Headsets connect to this PC on port 9770. 2 apps run and stream once one does."
                    .into()
            )
        );
        assert_eq!(
            headline(&Snapshot {
                last_error: "kestrel-session exited with status 1".into(),
                ..snapshot("idle")
            }),
            ("Session not running".into(), "See the error below.".into())
        );
        let unpaired = Snapshot {
            devices: Vec::new(),
            ..snapshot("waiting")
        };
        assert_eq!(
            headline(&unpaired),
            (
                "No headset paired".into(),
                "Pair a headset to stream to it from this PC.".into()
            )
        );
        assert_eq!(
            headline(&Snapshot {
                takes_requests: true,
                ..unpaired
            })
            .1,
            "Open KestrelVR on the headset and choose this PC."
        );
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
    fn stream_settings_read_as_rows() {
        let values = |pairs: &[(&str, &str)]| -> HashMap<String, String> {
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect()
        };
        let adaptive = values(&[
            ("codec", "h265"),
            ("eye-size", "2160x2160"),
            ("refresh-rate", "90"),
            ("bitrate", "60"),
            ("bitrate-mode", "adaptive"),
            ("min-bitrate", "10"),
            ("pacing", "0.125"),
            ("min-parity", "0.1"),
            ("max-parity", "0.3"),
            ("foveation", "0.7"),
            ("fovea", "0.15"),
            ("foveation-center", "eye-tracked"),
        ]);
        assert_eq!(
            stream_settings(&adaptive),
            [
                ("Codec", "H.265 8-bit".to_owned()),
                ("Eye size", "2160 × 2160 pixels".to_owned()),
                ("Refresh rate", "90 Hz".to_owned()),
                ("Bitrate", "Adaptive, 10 to 60 Mbit/s per eye".to_owned()),
                ("Pacing", "Over 12.5% of the frame interval".to_owned()),
                ("Parity", "10 to 30% of data shards".to_owned()),
                (
                    "Foveation",
                    "Follows the eyes, 70% of each eye encoded, full detail over 30% of the view"
                        .to_owned()
                ),
            ]
        );
        let fixed = values(&[
            ("bitrate", "30"),
            ("bitrate-mode", "fixed"),
            ("pacing", "0"),
            ("min-parity", "0.1"),
            ("max-parity", "0.1"),
            ("foveation", "1"),
        ]);
        assert_eq!(
            stream_settings(&fixed),
            [
                ("Bitrate", "Fixed at 30 Mbit/s per eye".to_owned()),
                ("Pacing", "Off, each frame is sent at once".to_owned()),
                ("Parity", "10% of data shards".to_owned()),
                ("Foveation", "Off".to_owned()),
            ]
        );
        let fixed_center = values(&[
            ("foveation", "0.8"),
            ("fovea", "0.2"),
            ("foveation-center", "fixed"),
        ]);
        assert_eq!(
            stream_settings(&fixed_center),
            [(
                "Foveation",
                "Fixed center, 80% of each eye encoded, full detail over 40% of the view"
                    .to_owned()
            )]
        );
        assert_eq!(stream_settings(&HashMap::new()), Vec::new());
    }

    #[test]
    fn every_stage_has_a_label() {
        let labelled: Vec<&str> = STAGE_LABELS.iter().map(|(stage, _)| *stage).collect();
        assert_eq!(labelled, telemetry::STAGES);
    }

    #[test]
    fn slimevr_shows_the_setting_and_the_sessions_client() {
        let row = |setting: &str, state: &str, trackers: u32| {
            slimevr(&Snapshot {
                settings: [("slimevr".to_owned(), setting.to_owned())].into(),
                slimevr: SlimeVr {
                    state: state.into(),
                    trackers,
                },
                ..snapshot("waiting")
            })
        };
        assert_eq!(slimevr(&snapshot("waiting")), "Waiting for the session");
        assert_eq!(row("off", "off", 0), "Off");
        assert_eq!(
            row("off", "connected", 6),
            "Off when the session starts again"
        );
        assert_eq!(row("on", "off", 0), "Waiting for the session");
        assert_eq!(row("on", "no-server", 0), "No server found");
        assert_eq!(row("on", "unsupported-server", 0), "Unsupported server");
        assert_eq!(row("on", "driver-off", 0), "Driver setting off");
        assert_eq!(
            row("on", "driver-taken", 0),
            "Another KestrelVR is connected"
        );
        assert_eq!(row("on", "connected", 6), "6 trackers");
        assert_eq!(row("on", "connected", 1), "1 tracker");
        assert_eq!(row("on", "connected", 0), "Connected, no trackers");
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
