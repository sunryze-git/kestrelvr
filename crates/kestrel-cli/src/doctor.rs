//! `kestrel doctor`: runs the checks of `kestrel-doctor` in this process,
//! so it works while `kestrel-server` is down, and asks the daemon for its
//! address, key fingerprint and settings when it runs.

use std::fmt::Write as _;

use kestrel_dbus::ServerProxy;
use kestrel_doctor::{Check, Environment, Options, Server, Status};
use zbus::Connection;
use zbus::proxy::CacheProperties;

use crate::Failure;

/// UDP port the daemon advertises on, unless the user's environment names
/// another, as tests do.
fn mdns_port() -> u16 {
    std::env::var("KESTREL_MDNS_PORT")
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(5353)
}

pub async fn run(json: bool) -> Result<(), Failure> {
    let options = Options {
        environment: Environment::current(),
        server: server().await,
        mdns_port: mdns_port(),
    };
    let checks = tokio::task::spawn_blocking(move || kestrel_doctor::run(&options))
        .await
        .map_err(|error| Failure::Failed(format!("The checks stopped: {error}")))?;
    if json {
        println!(
            "{}",
            serde_json::to_string(&checks).map_err(|error| Failure::Failed(error.to_string()))?
        );
    } else {
        print!("{}", text(&checks));
    }
    match checks
        .iter()
        .filter(|check| check.status == Status::Fail)
        .count()
    {
        0 => Ok(()),
        1 => Err(Failure::Failed("1 check failed.".into())),
        failed => Err(Failure::Failed(format!("{failed} checks failed."))),
    }
}

/// The daemon's state, or a short reason it cannot be read.
async fn server() -> Result<Server, String> {
    let connection = Connection::session()
        .await
        .map_err(|error| format!("cannot connect to the session bus: {error}"))?;
    let proxy = ServerProxy::builder(&connection)
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|error| error.to_string())?;
    let unreachable = |error: zbus::Error| match Failure::from(error) {
        Failure::Unreachable(_) => "kestrel-server is not running".to_owned(),
        Failure::Failed(message) => message,
    };
    Ok(Server {
        address: proxy.address().await.map_err(unreachable)?,
        fingerprint: proxy.fingerprint().await.map_err(unreachable)?,
        settings: proxy.settings().await.map_err(unreachable)?,
    })
}

/// One line per check, and a line with the fix under each that did not
/// pass.
fn text(checks: &[Check]) -> String {
    let mut text = String::new();
    for check in checks {
        let _ = writeln!(
            text,
            "{}  {}: {}",
            check.status.as_str(),
            check.title,
            check.reason
        );
        if check.status != Status::Pass {
            let _ = writeln!(text, "      fix: {}", check.fix);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixes_follow_checks_that_did_not_pass() {
        let checks = [
            Check {
                id: "pipewire",
                title: "PipeWire".into(),
                status: Status::Pass,
                reason: "answers at /run/user/1000/pipewire-0".into(),
                fix: String::new(),
            },
            Check {
                id: "mdns",
                title: "mDNS advertisement".into(),
                status: Status::Fail,
                reason: "nothing is advertised: kestrel-server is not running".into(),
                fix: "Start it: systemctl --user start kestrel-server.".into(),
            },
        ];
        assert_eq!(
            text(&checks),
            "pass  PipeWire: answers at /run/user/1000/pipewire-0\n\
             fail  mDNS advertisement: nothing is advertised: kestrel-server is not running\n      \
             fix: Start it: systemctl --user start kestrel-server.\n"
        );
    }
}
