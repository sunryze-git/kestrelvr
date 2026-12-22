//! Finds servers on the local network by their mDNS advertisement
//! (protocol.md section 10). A [`Browser`] lists them as they appear and
//! go; a server entered by address needs none of this.
//!
//! The browser binds UDP port 5353 with `SO_REUSEPORT`, so it runs next to
//! Avahi or another responder on the same machine.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, SocketAddr, SocketAddrV6};
use std::time::{Duration, Instant};

use kestrel_proto::PROTOCOL_MAJOR;
use kestrel_proto::discovery::{
    Advertisement, Fingerprint, MAX_INSTANCE_NAME_BYTES, SERVICE_TYPE, printable,
};
use kestrel_transport::keys::KeyStoreError;
use kestrel_transport::{ClientKeys, PublicKey};
use mdns_sd::{IfKind, ResolvedService, ScopedIp, ServiceDaemon, ServiceEvent};

/// The mDNS port.
pub const MDNS_PORT: u16 = 5353;

/// Most servers [`Browser::collect`] keeps, so that a host that floods the
/// network with advertisements cannot exhaust memory.
pub const MAX_SERVERS: usize = 64;

/// How long [`Browser::find`] waits for a server with a known key after a
/// server with the name but an unknown key answered.
const KNOWN_KEY_GRACE: Duration = Duration::from_secs(1);

/// An address a server advertised.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundAddress {
    pub address: SocketAddr,
    /// The network interface of this device that found it, such as `wlan0`.
    pub interface: String,
}

/// A server that advertised itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredServer {
    /// The DNS-SD instance name, unique on the network. It is the server
    /// name, cut to 63 bytes, with ` (2)` and so on appended when another
    /// server took the name first.
    pub instance: String,
    pub advertisement: Advertisement,
    /// TCP addresses of the control channel, the most likely to work
    /// first: IPv4, then routable IPv6, then link-local and loopback.
    pub addresses: Vec<FoundAddress>,
}

impl DiscoveredServer {
    /// The address to connect to.
    #[must_use]
    pub fn address(&self) -> Option<SocketAddr> {
        self.addresses.first().map(|found| found.address)
    }

    /// Whether this client can connect: the major versions match.
    #[must_use]
    pub fn is_compatible(&self) -> bool {
        self.advertisement.version.major == PROTOCOL_MAJOR
    }

    /// The stored key of a paired server whose fingerprint this server
    /// advertises. The handshake still proves that the server holds it.
    ///
    /// # Errors
    ///
    /// Fails if the list of paired servers cannot be read.
    pub fn paired_key(&self, keys: &ClientKeys) -> Result<Option<PublicKey>, KeyStoreError> {
        Ok(keys
            .servers()?
            .into_iter()
            .map(|server| server.public_key)
            .find(|key| key.fingerprint() == self.advertisement.fingerprint))
    }

    /// Whether the user's `name` names this server: its instance name or
    /// its server name, ignoring ASCII case as DNS does.
    #[must_use]
    pub fn is_named(&self, name: &str) -> bool {
        self.instance.eq_ignore_ascii_case(name)
            || self.advertisement.name.eq_ignore_ascii_case(name)
    }

    fn from_resolved(service: &ResolvedService) -> Option<Self> {
        let instance = instance_name(service.get_fullname());
        let advertisement =
            match Advertisement::from_txt(&instance, |key| service.get_property_val_str(key)) {
                Ok(advertisement) => advertisement,
                Err(error) => {
                    tracing::debug!("ignoring the advertisement of {instance}: {error}");
                    return None;
                }
            };
        let port = service.get_port();
        let mut addresses: Vec<FoundAddress> = service
            .get_addresses()
            .iter()
            .map(|address| FoundAddress {
                address: socket_address(address, port),
                interface: interface(address),
            })
            .collect();
        addresses.sort_by_key(|found| (Reverse(preference(found.address.ip())), found.address));
        addresses.dedup_by_key(|found| found.address);
        Some(Self {
            instance,
            advertisement,
            addresses,
        })
    }
}

/// The instance name of a DNS-SD full name, safe to print.
fn instance_name(fullname: &str) -> String {
    printable(
        &mdns_sd::instance_name_unescaped(fullname),
        MAX_INSTANCE_NAME_BYTES,
    )
}

fn socket_address(address: &ScopedIp, port: u16) -> SocketAddr {
    match address {
        ScopedIp::V6(v6) if v6.addr().is_unicast_link_local() => {
            SocketAddrV6::new(*v6.addr(), port, 0, v6.scope_id().index).into()
        }
        address => SocketAddr::new(address.to_ip_addr(), port),
    }
}

/// The network interface that found `address`.
fn interface(address: &ScopedIp) -> String {
    match address {
        ScopedIp::V4(v4) => v4.interface_ids().first().map(|id| id.name.clone()),
        ScopedIp::V6(v6) => Some(v6.scope_id().name.clone()),
        _ => None,
    }
    .unwrap_or_default()
}

/// Higher for addresses more likely to reach the server from a headset.
fn preference(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(ip) if ip.is_loopback() => 1,
        IpAddr::V4(ip) if ip.is_link_local() => 3,
        IpAddr::V4(_) => 5,
        IpAddr::V6(ip) if ip.is_loopback() => 0,
        IpAddr::V6(ip) if ip.is_unicast_link_local() => 2,
        IpAddr::V6(_) => 4,
    }
}

/// A change in the servers on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryEvent {
    /// A server appeared or changed its advertisement.
    Found(DiscoveredServer),
    /// The server with this instance name withdrew its advertisement.
    Lost { instance: String },
}

/// Why browsing could not start.
#[derive(Debug, thiserror::Error)]
#[error("cannot look for PCs on the network over mDNS: {0}")]
pub struct DiscoveryError(#[from] mdns_sd::Error);

/// Browses for servers until it is dropped.
pub struct Browser {
    responder: ServiceDaemon,
    events: mdns_sd::Receiver<ServiceEvent>,
}

impl fmt::Debug for Browser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Browser").finish_non_exhaustive()
    }
}

impl Browser {
    /// Starts browsing on the mDNS port.
    ///
    /// # Errors
    ///
    /// Fails if neither an IPv4 nor an IPv6 socket can be bound.
    pub fn start() -> Result<Self, DiscoveryError> {
        Self::new(MDNS_PORT, None)
    }

    /// Starts browsing on the network interface named `interface` only,
    /// such as `wlan0`.
    ///
    /// # Errors
    ///
    /// As [`start`](Self::start).
    pub fn on_interface(interface: &str) -> Result<Self, DiscoveryError> {
        Self::new(MDNS_PORT, Some(interface))
    }

    /// Starts browsing on UDP `port`, which the server must advertise on.
    /// Only tests use another port than [`MDNS_PORT`].
    ///
    /// # Errors
    ///
    /// As [`start`](Self::start).
    pub fn on_port(port: u16) -> Result<Self, DiscoveryError> {
        Self::new(port, None)
    }

    fn new(port: u16, interface: Option<&str>) -> Result<Self, DiscoveryError> {
        let responder = ServiceDaemon::new_with_port(port)?;
        if let Some(interface) = interface {
            responder.disable_interface(IfKind::All)?;
            responder.enable_interface(IfKind::Name(interface.to_owned()))?;
        }
        let events = responder.browse(SERVICE_TYPE)?;
        Ok(Self { responder, events })
    }

    /// The next change, or `None` if there is none within `timeout`.
    #[must_use]
    pub fn next_event(&self, timeout: Duration) -> Option<DiscoveryEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.events.recv_timeout(left).ok()?;
            match event {
                ServiceEvent::ServiceResolved(service) => {
                    if let Some(server) = DiscoveredServer::from_resolved(&service) {
                        return Some(DiscoveryEvent::Found(server));
                    }
                }
                ServiceEvent::ServiceRemoved(_, fullname) => {
                    return Some(DiscoveryEvent::Lost {
                        instance: instance_name(&fullname),
                    });
                }
                _ => {}
            }
        }
    }

    /// The servers found within `duration`, by instance name, at most
    /// [`MAX_SERVERS`].
    #[must_use]
    pub fn collect(&self, duration: Duration) -> Vec<DiscoveredServer> {
        let deadline = Instant::now() + duration;
        let mut servers = HashMap::new();
        while let Some(event) = self.next_event(deadline.saturating_duration_since(Instant::now()))
        {
            match event {
                DiscoveryEvent::Found(server) => {
                    if servers.len() < MAX_SERVERS || servers.contains_key(&server.instance) {
                        servers.insert(server.instance.clone(), server);
                    }
                }
                DiscoveryEvent::Lost { instance } => {
                    servers.remove(&instance);
                }
            }
        }
        let mut servers: Vec<_> = servers.into_values().collect();
        servers.sort_by(|a, b| a.instance.cmp(&b.instance));
        servers
    }

    /// A server named `name` ([`DiscoveredServer::is_named`]) that answers
    /// within `timeout`. Any host can advertise any name, so a server whose
    /// fingerprint is in `known` wins: after a server with an unknown
    /// fingerprint answers, `find` waits up to 1 s more for one with a known
    /// fingerprint. With `known` empty it returns the first to answer.
    #[must_use]
    pub fn find(
        &self,
        name: &str,
        known: &[Fingerprint],
        timeout: Duration,
    ) -> Option<DiscoveredServer> {
        let mut deadline = Instant::now() + timeout;
        let mut unknown = None;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(event) = self.next_event(left) else {
                return unknown;
            };
            let DiscoveryEvent::Found(server) = event else {
                continue;
            };
            if !server.is_named(name) {
                continue;
            }
            if known.is_empty() || known.contains(&server.advertisement.fingerprint) {
                return Some(server);
            }
            if unknown.is_none() {
                deadline = deadline.min(Instant::now() + KNOWN_KEY_GRACE);
                unknown = Some(server);
            }
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = self.responder.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn ipv4_addresses_come_first_and_loopback_last() {
        let mut addresses: Vec<IpAddr> = vec![
            Ipv6Addr::LOCALHOST.into(),
            Ipv4Addr::LOCALHOST.into(),
            "fe80::1".parse().unwrap(),
            "2001:db8::1".parse().unwrap(),
            "169.254.0.1".parse().unwrap(),
            "10.26.0.56".parse().unwrap(),
        ];
        addresses.sort_by_key(|ip| Reverse(preference(*ip)));
        assert_eq!(
            addresses,
            [
                IpAddr::from([10, 26, 0, 56]),
                "2001:db8::1".parse().unwrap(),
                "169.254.0.1".parse().unwrap(),
                "fe80::1".parse().unwrap(),
                Ipv4Addr::LOCALHOST.into(),
                Ipv6Addr::LOCALHOST.into(),
            ]
        );
    }
}
