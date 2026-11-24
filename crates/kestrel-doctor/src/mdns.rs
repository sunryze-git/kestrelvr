//! Whether `kestrel-server`'s mDNS advertisement can be seen from this PC.

use std::net::IpAddr;
use std::time::{Duration, Instant};

use kestrel_proto::discovery::{Advertisement, MAX_INSTANCE_NAME_BYTES, SERVICE_TYPE, printable};
use mdns_sd::{ServiceDaemon, ServiceEvent};

use crate::{Check, Server};

const ID: &str = "mdns";
const TITLE: &str = "mDNS advertisement";

/// How long to wait for the advertisement.
const TIMEOUT: Duration = Duration::from_secs(3);

/// What the browse saw of the server.
struct Seen {
    instance: String,
    addresses: Vec<IpAddr>,
}

pub fn check(server: &Result<Server, String>, port: u16) -> Check {
    let server = match server {
        Ok(server) => server,
        Err(reason) => {
            return Check::fail(
                ID,
                TITLE,
                format!("nothing is advertised: {reason}"),
                "Start it: systemctl --user start kestrel-server.",
            );
        }
    };
    if server.settings.get("advertise").map(String::as_str) == Some("off") {
        return Check::warn(
            ID,
            TITLE,
            "the advertise setting is off, so headsets must enter this PC's address",
            "Run: kestrel config set advertise on.",
        );
    }
    if server.address.is_empty() {
        return Check::fail(
            ID,
            TITLE,
            "kestrel-server does not listen, so it does not advertise",
            "Run kestrel status for the reason.",
        );
    }
    match browse(&server.fingerprint, port) {
        Ok(Some(seen)) => {
            let addresses: Vec<String> = seen.addresses.iter().map(ToString::to_string).collect();
            Check::pass(
                ID,
                TITLE,
                format!(
                    "seen on this PC as {} at {}",
                    seen.instance,
                    addresses.join(", ")
                ),
            )
        }
        Ok(None) => Check::fail(
            ID,
            TITLE,
            format!(
                "no advertisement with this PC's fingerprint answered within {} s",
                TIMEOUT.as_secs()
            ),
            "Look for mDNS errors in journalctl --user -u kestrel-server.",
        ),
        Err(error) => Check::fail(
            ID,
            TITLE,
            format!("cannot browse over mDNS: {error}"),
            "Check that UDP port 5353 can be bound; another responder must allow SO_REUSEPORT.",
        ),
    }
}

/// Browses until an advertisement with `fingerprint` resolves.
fn browse(fingerprint: &str, port: u16) -> Result<Option<Seen>, mdns_sd::Error> {
    let browser = ServiceDaemon::new_with_port(port)?;
    let events = browser.browse(SERVICE_TYPE)?;
    let deadline = Instant::now() + TIMEOUT;
    let seen = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Ok(event) = events.recv_timeout(left) else {
            break None;
        };
        let ServiceEvent::ServiceResolved(service) = event else {
            continue;
        };
        let instance = printable(
            &mdns_sd::instance_name_unescaped(service.get_fullname()),
            MAX_INSTANCE_NAME_BYTES,
        );
        let advertised =
            Advertisement::from_txt(&instance, |key| service.get_property_val_str(key))
                .is_ok_and(|advertisement| advertisement.fingerprint.to_string() == fingerprint);
        if advertised {
            let mut addresses: Vec<IpAddr> = service
                .get_addresses()
                .iter()
                .map(mdns_sd::ScopedIp::to_ip_addr)
                .collect();
            addresses.sort();
            break Some(Seen {
                instance,
                addresses,
            });
        }
    };
    let _ = browser.shutdown();
    Ok(seen)
}
