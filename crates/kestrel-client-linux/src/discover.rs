//! The server to connect to, by address or by the name it advertises over
//! mDNS, and `--discover`, which lists the advertised servers.

use std::fmt::Write as _;
use std::net::{SocketAddr, ToSocketAddrs};
use std::time::Duration;

use anyhow::{Context, bail};
use kestrel_client_core::discovery::{Browser, DiscoveredServer, DiscoveryError};
use kestrel_proto::{PROTOCOL_MAJOR, PROTOCOL_MINOR};
use kestrel_transport::{ClientKeys, PublicKey};

/// How long `--discover` listens for answers. Responders answer a query
/// within 120 ms (RFC 6762 section 6); the browser asks again after 1 s.
const LIST_TIME: Duration = Duration::from_secs(3);

/// How long connecting by name waits for the server to answer.
const FIND_TIMEOUT: Duration = Duration::from_secs(5);

/// The server the user named.
#[derive(Debug)]
pub struct Target {
    /// As the user entered it.
    pub entered: String,
    pub address: SocketAddr,
    /// What the server's key is stored under.
    pub server_address: String,
    /// The key of a paired server found by its advertised fingerprint.
    pub key: Option<PublicKey>,
}

impl Target {
    /// `server` as HOST:PORT, or without a port as the name of an
    /// advertised server, looked for on `interface` or on every interface.
    pub fn resolve(
        server: &str,
        interface: Option<&str>,
        keys: &ClientKeys,
    ) -> anyhow::Result<Self> {
        if server.contains(':') {
            let address = server
                .to_socket_addrs()
                .with_context(|| {
                    format!("cannot resolve {server:?}; give the server as HOST:PORT")
                })?
                .next()
                .with_context(|| format!("{server:?} resolves to no address"))?;
            return Ok(Self {
                entered: server.to_owned(),
                address,
                server_address: server.to_owned(),
                key: None,
            });
        }
        let known: Vec<_> = keys
            .servers()?
            .iter()
            .map(|server| server.public_key.fingerprint())
            .collect();
        let found = browser(interface)?
            .find(server, &known, FIND_TIMEOUT)
            .with_context(|| {
                format!(
                    "no PC named {server:?} answered on the network within {} s; check that \
                 kestrel-server runs on it with `kestrel config set advertise on`, or connect by \
                 address as HOST:PORT",
                    FIND_TIMEOUT.as_secs()
                )
            })?;
        if !found.is_compatible() {
            let version = found.advertisement.version;
            bail!(
                "{server} speaks protocol {}.{} and this client {PROTOCOL_MAJOR}.{PROTOCOL_MINOR}; \
                 update the side with the older major version",
                version.major,
                version.minor
            );
        }
        let address = found
            .address()
            .with_context(|| format!("{server} advertised no address"))?;
        tracing::info!("found {} at {address}", found.instance);
        let key = found.paired_key(keys)?;
        if key.is_none() {
            println!(
                "Found {} at {address} with key fingerprint {}. Any PC can advertise a name; \
                 check that `kestrel status` on the PC shows this fingerprint before entering \
                 the code.",
                found.instance, found.advertisement.fingerprint
            );
        }
        Ok(Self {
            entered: server.to_owned(),
            address,
            server_address: address.to_string(),
            key,
        })
    }
}

/// Prints the servers that answer on `interface`, or on every interface,
/// within a few seconds.
pub fn list(interface: Option<&str>, keys: &ClientKeys) -> anyhow::Result<()> {
    let servers = browser(interface)?.collect(LIST_TIME);
    let paired = servers
        .iter()
        .map(|server| server.paired_key(keys).map(|key| key.is_some()))
        .collect::<Result<Vec<_>, _>>()?;
    print!("{}", table(&servers, &paired));
    Ok(())
}

fn browser(interface: Option<&str>) -> Result<Browser, DiscoveryError> {
    match interface {
        Some(interface) => Browser::on_interface(interface),
        None => Browser::start(),
    }
}

fn table(servers: &[DiscoveredServer], paired: &[bool]) -> String {
    if servers.is_empty() {
        return "No PCs found. Check that kestrel-server runs on the PC with `kestrel config set \
                advertise on` and that its firewall lets in UDP port 5353, or connect by address \
                as HOST:PORT.\n"
            .to_owned();
    }
    let rows: Vec<[String; 5]> = servers
        .iter()
        .zip(paired)
        .map(|(server, paired)| {
            let version = server.advertisement.version;
            let mut protocol = format!("{}.{}", version.major, version.minor);
            if !server.is_compatible() {
                protocol.push_str(" (incompatible)");
            }
            [
                server.instance.clone(),
                server
                    .address()
                    .map_or_else(|| "none".to_owned(), |address| address.to_string()),
                protocol,
                if *paired { "yes" } else { "no" }.to_owned(),
                server.advertisement.fingerprint.to_string(),
            ]
        })
        .collect();
    let header = ["NAME", "ADDRESS", "PROTOCOL", "PAIRED", "FINGERPRINT"].map(str::to_owned);
    let widths: Vec<usize> = (0..4)
        .map(|column| {
            rows.iter()
                .chain([&header])
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut text = String::new();
    for row in [&header].into_iter().chain(&rows) {
        for (cell, width) in row.iter().zip(&widths) {
            let _ = write!(text, "{cell:width$}  ");
        }
        let _ = writeln!(text, "{}", row[4]);
    }
    text
}

#[cfg(test)]
mod tests {
    use kestrel_client_core::discovery::FoundAddress;
    use kestrel_proto::control::ProtocolVersion;
    use kestrel_proto::discovery::{Advertisement, Fingerprint};

    use super::*;

    fn server(instance: &str, major: u16) -> DiscoveredServer {
        DiscoveredServer {
            instance: instance.into(),
            advertisement: Advertisement {
                name: instance.into(),
                version: ProtocolVersion { major, minor: 3 },
                fingerprint: Fingerprint([0xc6; 16]),
                udp_port: None,
            },
            addresses: vec![FoundAddress {
                address: "10.26.0.56:9770".parse().expect("an address"),
                interface: "wlan0".to_owned(),
            }],
        }
    }

    #[test]
    fn servers_are_listed_in_aligned_columns() {
        let servers = [server("polaris", 1), server("Desk PC (2)", 2)];
        assert_eq!(
            table(&servers, &[true, false]),
            format!(
                "NAME         ADDRESS          PROTOCOL            PAIRED  FINGERPRINT\n\
                 polaris      10.26.0.56:9770  1.3                 yes     {fp}\n\
                 Desk PC (2)  10.26.0.56:9770  2.3 (incompatible)  no      {fp}\n",
                fp = "c6".repeat(16)
            )
        );
        assert!(table(&[], &[]).starts_with("No PCs found."));
    }
}
