//! Text and JSON for the commands that print state.

use std::collections::HashMap;
use std::fmt::Write;

use kestrel_dbus::{
    App, AppSource, Device, Headset, OpenXrRuntime, PairingRequest, SessionState, SlimeVr,
    SlimeVrState, stream_settings, telemetry,
};
use serde_json::{Value, json};

/// What `kestrel status` shows.
#[derive(Debug)]
pub struct Status {
    pub version: String,
    pub address: String,
    /// The fingerprint of this PC's key, as headsets see it in discovery.
    pub fingerprint: String,
    pub state: String,
    pub headset: Headset,
    /// OpenXR apps connected to the session.
    pub apps: u32,
    pub last_error: String,
    pub pairing: bool,
    pub pairing_requests: Vec<PairingRequest>,
    pub paired_devices: usize,
    /// Whether the `microphone` setting is on.
    pub microphone: bool,
    /// Always enabled unless an older daemon explicitly disables trackers.
    pub slimevr_enabled: bool,
    /// The `SlimeVR` property.
    pub slimevr: SlimeVr,
    /// The `Telemetry` property.
    pub telemetry: HashMap<String, f64>,
    /// The `StreamSettings` property.
    pub stream_settings: HashMap<String, String>,
}

/// A headset's name for messages.
pub fn device_name(name: &str) -> &str {
    if name.is_empty() { "a headset" } else { name }
}

pub fn status(status: &Status, json: bool) -> String {
    if json {
        status_json(status)
    } else {
        status_text(status)
    }
}

pub fn status_text(status: &Status) -> String {
    let headset = &status.headset;
    let session = match status.state.parse() {
        Ok(SessionState::Idle) => "not running".into(),
        Ok(SessionState::Starting) => "starting".into(),
        Ok(SessionState::Waiting) => "waiting for a headset".into(),
        Ok(SessionState::Streaming) => format!(
            "streaming to {} at {}",
            device_name(&headset.name),
            headset.address
        ),
        Ok(SessionState::LinkLost) => format!(
            "link to {} lost; waiting for it to reconnect",
            device_name(&headset.name)
        ),
        Err(_) => status.state.clone(),
    };
    let listening = if status.address.is_empty() {
        "not listening"
    } else {
        &status.address
    };
    let pairing = match (status.pairing, status.pairing_requests.len()) {
        (false, _) => "off".to_owned(),
        (true, 0) => "on".to_owned(),
        (true, 1) => "on, 1 request waits for its code".to_owned(),
        (true, count) => format!("on, {count} requests wait for their codes"),
    };
    let paired = match status.paired_devices {
        1 => "1 headset".to_owned(),
        count => format!("{count} headsets"),
    };
    let apps = match status.apps {
        0 => "none".to_owned(),
        count => count.to_string(),
    };
    let mut rows = vec![
        ("Session".to_owned(), session),
        ("Apps".to_owned(), apps),
        ("Listening".to_owned(), listening.to_owned()),
        ("Fingerprint".to_owned(), status.fingerprint.clone()),
        ("Pairing".to_owned(), pairing),
    ];
    for request in &status.pairing_requests {
        rows.push((
            format!("Request {}", request.id),
            format!("{} at {}", device_name(&request.name), request.address),
        ));
    }
    rows.push(("Paired".to_owned(), paired));
    rows.push((
        "Microphone".to_owned(),
        if status.microphone { "on" } else { "off" }.to_owned(),
    ));
    rows.push(("SlimeVR".to_owned(), slimevr_text(status)));
    if !status.last_error.is_empty() {
        rows.push(("Last error".to_owned(), status.last_error.clone()));
    }
    let mut text = table(&rows);
    if !status.telemetry.is_empty() || !status.stream_settings.is_empty() {
        text.push('\n');
        text.push_str(&stream_text(&status.stream_settings, &status.telemetry));
    }
    text
}

/// The SlimeVR row: the setting, and the session's client while one runs.
/// The session keeps its client until it starts again, so a client can run
/// while the setting is already off.
fn slimevr_text(status: &Status) -> String {
    match (status.slimevr_enabled, slimevr_client_text(status)) {
        (false, None) => "off".to_owned(),
        (false, Some(client)) => format!("{client}; off when the session starts again"),
        (true, None) => "on, waiting for the session".to_owned(),
        (true, Some(client)) => client,
    }
}

/// The session's client, or `None` while no session runs one.
fn slimevr_client_text(status: &Status) -> Option<String> {
    Some(match status.slimevr.state.parse() {
        Ok(SlimeVrState::Off) => return None,
        Ok(SlimeVrState::NoServer) => "no SlimeVR server found".to_owned(),
        Ok(SlimeVrState::UnsupportedServer) => {
            "the SlimeVR server speaks a protocol KestrelVR does not support".to_owned()
        }
        Ok(SlimeVrState::DriverOff) => "the SlimeVR server's driver setting is off; \
            in SlimeVR, turn on Enable under Settings, SteamVR / Monado"
            .to_owned(),
        Ok(SlimeVrState::DriverTaken) => {
            "another driver named KestrelVR is connected to SlimeVR".to_owned()
        }
        Ok(SlimeVrState::Connected) => match status.slimevr.trackers {
            0 => "connected, no trackers".to_owned(),
            1 => "connected, 1 tracker".to_owned(),
            count => format!("connected, {count} trackers"),
        },
        Err(_) => status.slimevr.state.clone(),
    })
}

/// The rows of the settings the stream runs with, as far as the daemon
/// names them.
fn stream_setting_rows(settings: &HashMap<String, String>) -> Vec<(String, String)> {
    let value = |key: &str| settings.get(key).map(String::as_str);
    let mut rows = Vec::new();
    if let (Some(codec), Some(size), Some(refresh)) = (
        value(stream_settings::CODEC),
        value(stream_settings::EYE_SIZE),
        value(stream_settings::REFRESH_RATE),
    ) {
        rows.push((
            "Stream".to_owned(),
            format!("{}, {size} per eye at {refresh} Hz", codec_name(codec)),
        ));
    }
    match (
        value(stream_settings::BITRATE_MODE),
        value(stream_settings::BITRATE),
        value(stream_settings::MIN_BITRATE),
    ) {
        (Some(stream_settings::ADAPTIVE), Some(most), Some(least)) => rows.push((
            "Bitrate".to_owned(),
            format!("adaptive, {least} to {most} Mbit/s per eye"),
        )),
        (Some(_), Some(bitrate), _) => rows.push((
            "Bitrate".to_owned(),
            format!("fixed at {bitrate} Mbit/s per eye"),
        )),
        _ => {}
    }
    if let Some(pacing) = value(stream_settings::PACING) {
        rows.push((
            "Pacing".to_owned(),
            if pacing == "0" {
                "off, each frame sent at once".to_owned()
            } else {
                format!("{pacing} of the frame interval")
            },
        ));
    }
    if let (Some(least), Some(most)) = (
        value(stream_settings::MIN_PARITY),
        value(stream_settings::MAX_PARITY),
    ) {
        let range = if least == most {
            least.to_owned()
        } else {
            format!("{least} to {most}")
        };
        rows.push(("Parity".to_owned(), format!("{range} per data shard")));
    }
    if let Some(foveation) = foveation_text(settings) {
        rows.push(("Foveation".to_owned(), foveation));
    }
    rows
}

/// The foveation row: off, or the share encoded, where the band looks and
/// how wide it is.
fn foveation_text(settings: &HashMap<String, String>) -> Option<String> {
    let value = |key: &str| settings.get(key).map(String::as_str);
    let share = value(stream_settings::FOVEATION)?;
    if share == "1" {
        return Some("off".to_owned());
    }
    let center = match value(stream_settings::FOVEATION_CENTER) {
        Some(stream_settings::EYE_TRACKED) => "eye-tracked",
        _ => "fixed center",
    };
    let band = value(stream_settings::FOVEA)
        .and_then(|fovea| fovea.parse::<f64>().ok())
        .map_or_else(String::new, |fovea| {
            format!(
                ", full detail over {} of its width and height",
                round(2.0 * fovea)
            )
        });
    Some(format!("{center}, {share} of each eye{band}"))
}

/// `value` with at most three decimals and no trailing zeros.
fn round(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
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

/// The settings the stream runs with and its statistics: rates and
/// counts, then a latency table.
fn stream_text(settings: &HashMap<String, String>, values: &HashMap<String, f64>) -> String {
    let value = |key: &str| values.get(key).copied();
    let parts = |parts: &[Option<String>]| parts.iter().flatten().cloned().collect::<Vec<_>>();
    let video = parts(&[
        value(telemetry::FRAME_RATE).map(|fps| format!("{fps:.1} fps per eye")),
        value(telemetry::VIDEO_MBPS).map(|mbps| format!("{mbps:.1} Mbit/s")),
        value(telemetry::ENCODER_MBPS).map(|mbps| format!("encoder at {mbps:.1} Mbit/s per eye")),
    ]);
    let network = parts(&[
        value(telemetry::RECEIVED_MBPS).map(|mbps| format!("{mbps:.1} Mbit/s received")),
        value(telemetry::SEND_RATE_MBPS).map(|mbps| format!("{mbps:.1} Mbit/s allowed")),
        value(telemetry::LOSS_PERCENT).map(|loss| format!("{loss:.2}% loss")),
        value(telemetry::PARITY).map(|parity| format!("parity {parity:.2}")),
        value(telemetry::RATE_DECREASES).map(|count| times("rate lowered", count)),
    ]);
    let recovery = parts(&[
        value(telemetry::RECOVERY_REQUESTS).map(|count| plural(count, "request", "requests")),
        value(telemetry::RECOVERY_FRAMES)
            .map(|count| plural(count, "recovery frame", "recovery frames")),
        value(telemetry::KEYFRAMES).map(|count| plural(count, "keyframe", "keyframes")),
    ]);
    let mut rows = stream_setting_rows(settings);
    rows.extend(
        [
            ("Video", video),
            ("Network", network),
            ("Recovery", recovery),
        ]
        .into_iter()
        .filter(|(_, parts)| !parts.is_empty())
        .map(|(label, parts)| (label.to_owned(), parts.join(", "))),
    );
    let mut text = table(&rows);
    let latencies: Vec<(String, f64, f64)> = telemetry::STAGES
        .iter()
        .filter_map(|stage| {
            let p50 = value(&telemetry::p50_key(stage))?;
            let p99 = value(&telemetry::p99_key(stage))?;
            Some((stage.replace('-', " "), p50, p99))
        })
        .collect();
    if !latencies.is_empty() {
        let width = latencies
            .iter()
            .map(|(stage, ..)| stage.len())
            .max()
            .unwrap_or(0)
            .max("Latency".len());
        let _ = writeln!(
            text,
            "\n{:width$}  {:>8}  {:>8}",
            "Latency", "p50 ms", "p99 ms"
        );
        for (stage, p50, p99) in latencies {
            let _ = writeln!(text, "{stage:width$}  {p50:>8.2}  {p99:>8.2}");
        }
    }
    text
}

/// Counts arrive as whole numbers in an `f64`.
fn plural(count: f64, one: &str, many: &str) -> String {
    if (count - 1.0).abs() < 0.5 {
        format!("1 {one}")
    } else {
        format!("{count:.0} {many}")
    }
}

fn times(what: &str, count: f64) -> String {
    match count {
        count if count < 0.5 => format!("{what} never"),
        count if count < 1.5 => format!("{what} once"),
        count => format!("{what} {count:.0} times"),
    }
}

pub fn status_json(status: &Status) -> String {
    let headset = &status.headset;
    let headset = if headset.public_key.is_empty() {
        Value::Null
    } else {
        json!({
            "name": headset.name,
            "address": headset.address,
            "public_key": headset.public_key,
        })
    };
    let requests: Vec<Value> = status.pairing_requests.iter().map(request_json).collect();
    line(&json!({
        "version": status.version,
        "address": status.address,
        "fingerprint": status.fingerprint,
        "state": status.state,
        "headset": headset,
        "apps": status.apps,
        "pairing": status.pairing,
        "pairing_requests": requests,
        "paired_devices": status.paired_devices,
        "microphone": status.microphone,
        "slimevr": {
            "enabled": status.slimevr_enabled,
            "state": status.slimevr.state,
            "trackers": status.slimevr.trackers,
        },
        "last_error": status.last_error,
        "telemetry": status.telemetry.iter().collect::<std::collections::BTreeMap<_, _>>(),
        "stream_settings": status
            .stream_settings
            .iter()
            .collect::<std::collections::BTreeMap<_, _>>(),
    }))
}

fn request_json(request: &PairingRequest) -> Value {
    json!({ "id": request.id, "name": request.name, "address": request.address })
}

pub fn devices_text(devices: &[Device]) -> String {
    if devices.is_empty() {
        return "No paired headsets. Run kestrel pair to pair one.\n".into();
    }
    let names: Vec<&str> = devices
        .iter()
        .map(|device| {
            if device.name.is_empty() {
                "(no name)"
            } else {
                &device.name
            }
        })
        .collect();
    let width = names
        .iter()
        .map(|name| name.chars().count())
        .max()
        .unwrap_or(0)
        .max("NAME".len());
    let mut text = format!("{:width$}  {:20}  KEY\n", "NAME", "PAIRED");
    for (device, name) in devices.iter().zip(names) {
        let _ = writeln!(
            text,
            "{name:width$}  {:20}  {}",
            device.paired_at, device.public_key
        );
    }
    text
}

pub fn devices_json(devices: &[Device]) -> String {
    let devices: Vec<Value> = devices
        .iter()
        .map(|device| {
            json!({
                "name": device.name,
                "public_key": device.public_key,
                "paired_at": device.paired_at,
            })
        })
        .collect();
    line(&Value::Array(devices))
}

/// The apps the headset can start.
pub fn apps(apps: &[App], json: bool) -> String {
    if json {
        apps_json(apps)
    } else {
        apps_text(apps)
    }
}

fn apps_text(apps: &[App]) -> String {
    if apps.is_empty() {
        return "No VR apps found. Install one, or add one with kestrel apps add NAME COMMAND.\n"
            .into();
    }
    let source = |app: &App| match app.source.parse() {
        Ok(AppSource::Steam) => "Steam".to_owned(),
        Ok(AppSource::Installed) => "Installed".to_owned(),
        Ok(AppSource::Added) => "Added".to_owned(),
        Err(_) => app.source.clone(),
    };
    let width = apps
        .iter()
        .map(|app| app.name.chars().count())
        .max()
        .unwrap_or(0)
        .max("NAME".len());
    let mut text = format!("{:width$}  {:9}  AUTOSTART  ID\n", "NAME", "SOURCE");
    for app in apps {
        let _ = writeln!(
            text,
            "{:width$}  {:9}  {:9}  {}{}",
            app.name,
            source(app),
            if app.autostart { "on" } else { "off" },
            app.id,
            if app.starting { " (starting)" } else { "" },
        );
    }
    text
}

fn apps_json(apps: &[App]) -> String {
    let apps: Vec<Value> = apps
        .iter()
        .map(|app| {
            json!({
                "id": app.id,
                "name": app.name,
                "source": app.source,
                "autostart": app.autostart,
                "starting": app.starting,
            })
        })
        .collect();
    line(&Value::Array(apps))
}

pub fn settings_text(settings: &HashMap<String, String>) -> String {
    let mut rows: Vec<(String, String)> = settings
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    rows.sort_unstable();
    table(&rows)
}

pub fn settings_json(settings: &HashMap<String, String>) -> String {
    let sorted: std::collections::BTreeMap<_, _> = settings.iter().collect();
    line(&json!(sorted))
}

/// The default OpenXR runtime's name for messages.
pub fn runtime_name(runtime: &OpenXrRuntime) -> &str {
    if runtime.kestrel {
        "KestrelVR"
    } else if runtime.manifest.is_empty() {
        "none"
    } else if runtime.name.is_empty() {
        "an unnamed runtime"
    } else {
        &runtime.name
    }
}

pub fn runtime(runtime: &OpenXrRuntime, json: bool) -> String {
    if json {
        return line(&json!({
            "kestrel": runtime.kestrel,
            "name": runtime.name,
            "manifest": runtime.manifest,
            "kestrel_manifest": runtime.kestrel_manifest,
            "can_restore": runtime.can_restore,
        }));
    }
    let default = if runtime.manifest.is_empty() {
        "none, so OpenXR apps find no runtime".to_owned()
    } else {
        format!("{}, from {}", runtime_name(runtime), runtime.manifest)
    };
    let kestrel = if runtime.kestrel_manifest.is_empty() {
        "not found; build the session or start kestrel-server with --runtime-manifest".to_owned()
    } else {
        runtime.kestrel_manifest.clone()
    };
    let earlier = if runtime.can_restore {
        "saved; kestrel runtime restore returns to it"
    } else {
        "none saved"
    };
    let mut text = table(&[
        ("OpenXR runtime".to_owned(), default),
        ("KestrelVR's manifest".to_owned(), kestrel),
        ("Earlier runtime".to_owned(), earlier.to_owned()),
    ]);
    if !runtime.kestrel {
        text.push_str("\nkestrel runtime make-default makes KestrelVR the default.\n");
    }
    text
}

/// Rows of a label and a value, the values aligned.
fn table(rows: &[(String, String)]) -> String {
    let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0) + 2;
    let mut text = String::new();
    for (label, value) in rows {
        let _ = writeln!(text, "{:width$}{value}", format!("{label}:"));
    }
    text
}

fn line(value: &Value) -> String {
    format!("{value}\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status() -> Status {
        Status {
            version: "0.1.0".into(),
            address: "0.0.0.0:9770".into(),
            fingerprint: "c6380a4426eaac917ecd5106ff622781".into(),
            state: "streaming".into(),
            headset: Headset {
                name: "Steam Frame".into(),
                address: "10.26.0.80:41000".into(),
                public_key: "ab".repeat(32),
            },
            apps: 1,
            last_error: String::new(),
            pairing: true,
            pairing_requests: vec![PairingRequest {
                id: 4,
                name: String::new(),
                address: "10.26.0.81:5000".into(),
            }],
            paired_devices: 1,
            microphone: false,
            slimevr_enabled: false,
            slimevr: SlimeVr::default(),
            telemetry: HashMap::new(),
            stream_settings: HashMap::new(),
        }
    }

    #[test]
    fn status_reads_as_aligned_rows() {
        assert_eq!(
            status_text(&status()),
            "Session:     streaming to Steam Frame at 10.26.0.80:41000\n\
             Apps:        1\n\
             Listening:   0.0.0.0:9770\n\
             Fingerprint: c6380a4426eaac917ecd5106ff622781\n\
             Pairing:     on, 1 request waits for its code\n\
             Request 4:   a headset at 10.26.0.81:5000\n\
             Paired:      1 headset\n\
             Microphone:  off\n\
             SlimeVR:     off\n"
        );
        let idle = Status {
            state: "idle".into(),
            address: String::new(),
            pairing: false,
            pairing_requests: Vec::new(),
            apps: 0,
            last_error: "kestrel-session exited with status 1".into(),
            ..status()
        };
        assert_eq!(
            status_text(&idle),
            "Session:     not running\n\
             Apps:        none\n\
             Listening:   not listening\n\
             Fingerprint: c6380a4426eaac917ecd5106ff622781\n\
             Pairing:     off\n\
             Paired:      1 headset\n\
             Microphone:  off\n\
             SlimeVR:     off\n\
             Last error:  kestrel-session exited with status 1\n"
        );
    }

    #[test]
    fn the_slimevr_row_follows_the_setting_and_the_session() {
        let slimevr = |enabled: bool, state: &str, trackers: u32| {
            let status = Status {
                slimevr_enabled: enabled,
                slimevr: SlimeVr {
                    state: state.into(),
                    trackers,
                },
                ..status()
            };
            let value: Value = serde_json::from_str(&status_json(&status)).unwrap();
            assert_eq!(
                value["slimevr"],
                json!({ "enabled": enabled, "state": state, "trackers": trackers })
            );
            slimevr_text(&status)
        };
        assert_eq!(slimevr(false, "off", 0), "off");
        assert_eq!(
            slimevr(false, "connected", 6),
            "connected, 6 trackers; off when the session starts again"
        );
        assert_eq!(slimevr(true, "off", 0), "on, waiting for the session");
        assert_eq!(slimevr(true, "no-server", 0), "no SlimeVR server found");
        assert_eq!(
            slimevr(true, "unsupported-server", 0),
            "the SlimeVR server speaks a protocol KestrelVR does not support"
        );
        assert_eq!(
            slimevr(true, "driver-off", 0),
            "the SlimeVR server's driver setting is off; \
             in SlimeVR, turn on Enable under Settings, SteamVR / Monado"
        );
        assert_eq!(
            slimevr(true, "driver-taken", 0),
            "another driver named KestrelVR is connected to SlimeVR"
        );
        assert_eq!(slimevr(true, "connected", 6), "connected, 6 trackers");
        assert_eq!(slimevr(true, "connected", 1), "connected, 1 tracker");
        assert_eq!(slimevr(true, "connected", 0), "connected, no trackers");
    }

    #[test]
    fn telemetry_follows_the_status_with_what_was_measured() {
        let telemetry = HashMap::from(
            [
                ("frame-rate", 89.96),
                ("video-mbps", 41.23),
                ("received-mbps", 43.0),
                ("loss-percent", 0.5),
                ("parity", 0.1),
                ("rate-decreases", 1.0),
                ("recovery-requests", 3.0),
                ("recovery-frames", 1.0),
                ("keyframes", 2.0),
                ("encode-p50-ms", 1.6),
                ("encode-p99-ms", 3.1),
                ("commit-to-presented-p50-ms", 9.55),
                ("commit-to-presented-p99-ms", 14.0),
            ]
            .map(|(key, value)| (key.to_owned(), value)),
        );
        let stream_settings = HashMap::from(
            [
                ("codec", "h265"),
                ("eye-size", "2160x2160"),
                ("refresh-rate", "90"),
                ("bitrate", "60"),
                ("bitrate-mode", "adaptive"),
                ("min-bitrate", "10"),
                ("pacing", "0.25"),
                ("min-parity", "0.1"),
                ("max-parity", "0.3"),
                ("foveation", "0.7"),
                ("fovea", "0.15"),
                ("foveation-center", "eye-tracked"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        let streaming = Status {
            pairing: false,
            pairing_requests: Vec::new(),
            telemetry,
            stream_settings,
            ..status()
        };
        assert_eq!(
            status_text(&streaming),
            "Session:     streaming to Steam Frame at 10.26.0.80:41000\n\
             Apps:        1\n\
             Listening:   0.0.0.0:9770\n\
             Fingerprint: c6380a4426eaac917ecd5106ff622781\n\
             Pairing:     off\n\
             Paired:      1 headset\n\
             Microphone:  off\n\
             SlimeVR:     off\n\
             \n\
             Stream:    H.265 8-bit, 2160x2160 per eye at 90 Hz\n\
             Bitrate:   adaptive, 10 to 60 Mbit/s per eye\n\
             Pacing:    0.25 of the frame interval\n\
             Parity:    0.1 to 0.3 per data shard\n\
             Foveation: eye-tracked, 0.7 of each eye, full detail over 0.3 of its width and height\n\
             Video:     90.0 fps per eye, 41.2 Mbit/s\n\
             Network:   43.0 Mbit/s received, 0.50% loss, parity 0.10, rate lowered once\n\
             Recovery:  3 requests, 1 recovery frame, 2 keyframes\n\
             \n\
             Latency                p50 ms    p99 ms\n\
             encode                   1.60      3.10\n\
             commit to presented      9.55     14.00\n"
        );
        let value: Value = serde_json::from_str(&status_json(&streaming)).unwrap();
        assert_eq!(value["telemetry"]["keyframes"], 2.0);
        assert_eq!(value["stream_settings"]["pacing"], "0.25");
    }

    #[test]
    fn the_stream_row_names_the_bit_depth() {
        let stream = |codec: &str| {
            let settings = HashMap::from(
                [
                    ("codec", codec),
                    ("eye-size", "1728x1728"),
                    ("refresh-rate", "72"),
                ]
                .map(|(key, value)| (key.to_owned(), value.to_owned())),
            );
            stream_setting_rows(&settings).remove(0).1
        };
        assert_eq!(
            stream("h265-10bit"),
            "H.265 10-bit, 1728x1728 per eye at 72 Hz"
        );
        assert_eq!(stream("h265"), "H.265 8-bit, 1728x1728 per eye at 72 Hz");
    }

    #[test]
    fn a_fixed_bitrate_and_parity_read_as_one_value() {
        let settings = HashMap::from(
            [
                ("bitrate", "30"),
                ("bitrate-mode", "fixed"),
                ("min-bitrate", "10"),
                ("pacing", "0"),
                ("min-parity", "0.1"),
                ("max-parity", "0.1"),
                ("foveation", "1"),
                ("fovea", "0.15"),
                ("foveation-center", "fixed"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        assert_eq!(
            table(&stream_setting_rows(&settings)),
            "Bitrate:   fixed at 30 Mbit/s per eye\n\
             Pacing:    off, each frame sent at once\n\
             Parity:    0.1 per data shard\n\
             Foveation: off\n"
        );
        let fixed = HashMap::from(
            [
                ("foveation", "0.8"),
                ("fovea", "0.2"),
                ("foveation-center", "fixed"),
            ]
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
        );
        assert_eq!(
            foveation_text(&fixed).unwrap(),
            "fixed center, 0.8 of each eye, full detail over 0.4 of its width and height"
        );
    }

    #[test]
    fn status_json_has_null_for_no_headset() {
        let value: Value = serde_json::from_str(&status_json(&status())).unwrap();
        assert_eq!(value["headset"]["name"], "Steam Frame");
        assert_eq!(value["pairing_requests"][0]["id"], 4);
        let idle = Status {
            headset: Headset::default(),
            ..status()
        };
        let value: Value = serde_json::from_str(&status_json(&idle)).unwrap();
        assert_eq!(value["headset"], Value::Null);
    }

    #[test]
    fn devices_list_names_times_and_keys() {
        assert_eq!(
            devices_text(&[]),
            "No paired headsets. Run kestrel pair to pair one.\n"
        );
        let devices = [Device {
            public_key: "0f".repeat(32),
            name: String::new(),
            paired_at: "2026-11-23T10:00:00Z".into(),
        }];
        assert_eq!(
            devices_text(&devices),
            format!(
                "NAME       PAIRED                KEY\n\
                 (no name)  2026-11-23T10:00:00Z  {}\n",
                "0f".repeat(32)
            )
        );
    }

    #[test]
    fn apps_list_sources_autostart_and_ids() {
        let app = |id: &str, name: &str, source: &str, autostart, starting| App {
            id: id.into(),
            name: name.into(),
            source: source.into(),
            autostart,
            starting,
        };
        let list = [
            app("steam:620980", "Beat Saber", "steam", false, true),
            app("desktop:wayvr", "WayVR", "installed", true, false),
        ];
        assert_eq!(
            apps(&list, false),
            "NAME        SOURCE     AUTOSTART  ID\n\
             Beat Saber  Steam      off        steam:620980 (starting)\n\
             WayVR       Installed  on         desktop:wayvr\n"
        );
        assert!(apps(&[], false).starts_with("No VR apps found."));
        let value: Value = serde_json::from_str(&apps(&list, true)).unwrap();
        assert_eq!(value[0]["starting"], true);
        assert_eq!(value[1]["autostart"], true);
    }

    #[test]
    fn settings_are_sorted() {
        let settings = HashMap::from([
            ("name".to_owned(), "Desk".to_owned()),
            ("listen".to_owned(), "0.0.0.0:9770".to_owned()),
        ]);
        assert_eq!(
            settings_text(&settings),
            "listen: 0.0.0.0:9770\nname:   Desk\n"
        );
        assert_eq!(
            settings_json(&settings),
            "{\"listen\":\"0.0.0.0:9770\",\"name\":\"Desk\"}\n"
        );
    }

    #[test]
    fn runtime_names_the_default_and_where_kestrel_is() {
        let mut runtime = OpenXrRuntime {
            kestrel: false,
            name: "SteamVR".into(),
            manifest: "/home/u/.config/openxr/1/active_runtime.json".into(),
            kestrel_manifest: String::new(),
            can_restore: false,
        };
        assert_eq!(
            super::runtime(&runtime, false),
            "OpenXR runtime:       SteamVR, from /home/u/.config/openxr/1/active_runtime.json\n\
             KestrelVR's manifest: not found; build the session or start kestrel-server with \
             --runtime-manifest\n\
             Earlier runtime:      none saved\n\
             \n\
             kestrel runtime make-default makes KestrelVR the default.\n"
        );
        runtime.kestrel = true;
        runtime.kestrel_manifest = "/build/openxr_kestrel-dev.json".into();
        runtime.can_restore = true;
        assert_eq!(
            super::runtime(&runtime, false),
            "OpenXR runtime:       KestrelVR, from /home/u/.config/openxr/1/active_runtime.json\n\
             KestrelVR's manifest: /build/openxr_kestrel-dev.json\n\
             Earlier runtime:      saved; kestrel runtime restore returns to it\n"
        );
        runtime.manifest = String::new();
        assert!(super::runtime(&runtime, false).starts_with("OpenXR runtime:       none, so"));
    }
}
