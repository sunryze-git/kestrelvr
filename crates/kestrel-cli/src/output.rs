//! Text and JSON for the commands that print state.

use std::collections::HashMap;
use std::fmt::Write;

use kestrel_dbus::{Device, Headset, PairingRequest, SessionState};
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
    pub last_error: String,
    pub pairing: bool,
    pub pairing_requests: Vec<PairingRequest>,
    pub paired_devices: usize,
}

/// A headset's name for messages.
pub fn device_name(name: &str) -> &str {
    if name.is_empty() { "a headset" } else { name }
}

pub fn status_text(status: &Status) -> String {
    let headset = &status.headset;
    let session = match status.state.parse() {
        Ok(SessionState::Idle) => "none; one starts when a headset connects".into(),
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
    let mut rows = vec![
        ("Session", session),
        ("Listening", listening.to_owned()),
        ("Fingerprint", status.fingerprint.clone()),
        ("Pairing", pairing),
        ("Paired", paired),
    ];
    if !status.last_error.is_empty() {
        rows.push(("Last error", status.last_error.clone()));
    }
    table(&rows)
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
        "pairing": status.pairing,
        "pairing_requests": requests,
        "paired_devices": status.paired_devices,
        "last_error": status.last_error,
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

pub fn settings_text(settings: &HashMap<String, String>) -> String {
    let mut rows: Vec<(&str, String)> = settings
        .iter()
        .map(|(key, value)| (key.as_str(), value.clone()))
        .collect();
    rows.sort_unstable();
    table(&rows)
}

pub fn settings_json(settings: &HashMap<String, String>) -> String {
    let sorted: std::collections::BTreeMap<_, _> = settings.iter().collect();
    line(&json!(sorted))
}

/// Rows of a label and a value, the values aligned.
fn table(rows: &[(&str, String)]) -> String {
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
            last_error: String::new(),
            pairing: true,
            pairing_requests: vec![PairingRequest {
                id: 4,
                name: String::new(),
                address: "10.26.0.81:5000".into(),
            }],
            paired_devices: 1,
        }
    }

    #[test]
    fn status_reads_as_aligned_rows() {
        assert_eq!(
            status_text(&status()),
            "Session:     streaming to Steam Frame at 10.26.0.80:41000\n\
             Listening:   0.0.0.0:9770\n\
             Fingerprint: c6380a4426eaac917ecd5106ff622781\n\
             Pairing:     on, 1 request waits for its code\n\
             Paired:      1 headset\n"
        );
        let idle = Status {
            state: "idle".into(),
            address: String::new(),
            pairing: false,
            last_error: "kestrel-session exited with status 1".into(),
            ..status()
        };
        assert_eq!(
            status_text(&idle),
            "Session:     none; one starts when a headset connects\n\
             Listening:   not listening\n\
             Fingerprint: c6380a4426eaac917ecd5106ff622781\n\
             Pairing:     off\n\
             Paired:      1 headset\n\
             Last error:  kestrel-session exited with status 1\n"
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
}
