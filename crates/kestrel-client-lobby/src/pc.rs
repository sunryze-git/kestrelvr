//! A PC in the lobby's list and the links that reach it. A PC on two
//! networks the headset is on, such as the router's and the headset's own
//! Wi-Fi, has one link through each.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use kestrel_client_core::discovery::DiscoveredServer;
use kestrel_proto::PROTOCOL_MAJOR;
use kestrel_proto::control::ProtocolVersion;
use kestrel_proto::discovery::Fingerprint;
use kestrel_transport::keys::{PairedServer, server_at};
use kestrel_transport::{Pair, PublicKey};

/// A link's response time is the median of this many measurements.
const MEASUREMENTS: usize = 5;

/// How many measurements in a row a link has to miss before it counts as
/// gone. One can get lost on Wi-Fi.
const MISSES: u8 = 2;

/// An address of a PC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub address: SocketAddr,
    /// The headset's network interface that found it, such as `wlan0`.
    pub interface: String,
    measured: VecDeque<Duration>,
    misses: u8,
}

impl Link {
    fn new(address: SocketAddr, interface: String) -> Self {
        Self {
            address,
            interface,
            measured: VecDeque::new(),
            misses: 0,
        }
    }

    /// How long the PC takes to answer on this link, once measured.
    #[must_use]
    pub fn response(&self) -> Option<Duration> {
        if self.is_gone() {
            return None;
        }
        let mut sorted: Vec<Duration> = self.measured.iter().copied().collect();
        sorted.sort_unstable();
        sorted.get(sorted.len() / 2).copied()
    }

    fn is_gone(&self) -> bool {
        self.misses >= MISSES
    }

    fn add(&mut self, response: Option<Duration>) {
        let Some(response) = response else {
            self.misses = self.misses.saturating_add(1);
            return;
        };
        self.misses = 0;
        if self.measured.len() == MEASUREMENTS {
            self.measured.pop_front();
        }
        self.measured.push_back(response);
    }

    /// Lower for a better link: measured ones by their response time, then
    /// ones not measured yet, then ones that are gone.
    fn rank(&self) -> (u8, Duration) {
        match self.response() {
            Some(response) => (0, response),
            None if self.is_gone() => (2, Duration::ZERO),
            None => (1, Duration::ZERO),
        }
    }
}

/// A PC in the list, found on the network or entered by address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pc {
    pub name: String,
    /// Where Connect goes.
    pub address: SocketAddr,
    /// Every address it was found at.
    addresses: Vec<Link>,
    /// The protocol version it advertises; `None` for a PC entered by
    /// address.
    pub version: Option<ProtocolVersion>,
    /// The fingerprint it advertises.
    pub fingerprint: Option<Fingerprint>,
    /// The stored key of a paired PC.
    pub key: Option<PublicKey>,
    /// The DNS-SD instance name of a PC found on the network.
    pub instance: Option<String>,
}

impl Pc {
    /// A PC from its advertisement, or `None` if it advertised no address.
    #[must_use]
    pub fn discovered(server: &DiscoveredServer) -> Option<Self> {
        Some(Self {
            name: server.instance.clone(),
            address: server.address()?,
            addresses: server
                .addresses
                .iter()
                .map(|found| Link::new(found.address, found.interface.clone()))
                .collect(),
            version: Some(server.advertisement.version),
            fingerprint: Some(server.advertisement.fingerprint),
            key: None,
            instance: Some(server.instance.clone()),
        })
    }

    /// A PC entered by address.
    #[must_use]
    pub fn manual(address: SocketAddr) -> Self {
        Self {
            name: address.ip().to_string(),
            address,
            addresses: Vec::new(),
            version: None,
            fingerprint: None,
            key: None,
            instance: None,
        }
    }

    #[must_use]
    pub fn is_paired(&self) -> bool {
        self.key.is_some()
    }

    /// Whether this client can connect: the major versions match, or the
    /// version is not known.
    #[must_use]
    pub fn is_compatible(&self) -> bool {
        self.version
            .is_none_or(|version| version.major == PROTOCOL_MAJOR)
    }

    /// Whether to pair on the way to this PC. The fingerprint of a PC found
    /// on the network says whether a stored key can be its. One entered by
    /// address may be a paired PC that moved.
    #[must_use]
    pub fn pair(&self) -> Pair {
        match (&self.instance, self.key) {
            (None, _) => Pair::IfUnknown,
            (Some(_), Some(_)) => Pair::Never,
            (Some(_), None) => Pair::Always,
        }
    }

    /// Looks up the stored key: by the advertised fingerprint for a PC
    /// found on the network, so a PC paired at another address counts, or
    /// by address.
    pub(super) fn find_key(&mut self, paired: &[PairedServer]) {
        self.key = match self.fingerprint {
            Some(fingerprint) => paired
                .iter()
                .find(|server| server.public_key.fingerprint() == fingerprint),
            None => server_at(paired, &self.address.to_string()),
        }
        .map(|server| server.public_key);
    }

    /// The links to choose from, one for each network interface. An
    /// interface can still list an address the PC no longer has, so its best
    /// address counts, and links that are gone are left out.
    #[must_use]
    pub fn links(&self) -> Vec<&Link> {
        let mut links: Vec<&Link> = Vec::new();
        for address in &self.addresses {
            match links
                .iter_mut()
                .find(|link| link.interface == address.interface)
            {
                Some(link) if address.rank() < link.rank() => *link = address,
                Some(_) => {}
                None => links.push(address),
            }
        }
        if links.iter().any(|link| !link.is_gone()) {
            links.retain(|link| !link.is_gone());
        }
        links
    }

    /// Every address to measure, for a PC that offers a choice.
    pub(super) fn addresses_to_measure(&self) -> impl Iterator<Item = SocketAddr> {
        self.addresses
            .iter()
            .filter(|_| self.addresses.len() > 1 && self.is_compatible())
            .map(|link| link.address)
    }

    /// Takes a measurement of `address`: how long it took to answer, or
    /// `None` if it did not.
    pub(super) fn measured(&mut self, address: SocketAddr, response: Option<Duration>) {
        for link in &mut self.addresses {
            if link.address == address {
                link.add(response);
            }
        }
    }

    /// Takes over the measurements of `known`, the same PC as listed before.
    pub(super) fn keep_measurements(&mut self, known: &Self) {
        for link in &mut self.addresses {
            if let Some(known) = known
                .addresses
                .iter()
                .find(|known| known.address == link.address)
            {
                link.measured.clone_from(&known.measured);
                link.misses = known.misses;
            }
        }
    }

    /// Points Connect at the link through `interface`, or without one, or
    /// while it is not there, at the fastest link.
    pub(super) fn choose(&mut self, interface: Option<&str>) {
        let links = self.links();
        let chosen = links
            .iter()
            .find(|link| Some(link.interface.as_str()) == interface)
            .or_else(|| links.iter().min_by_key(|link| link.rank()));
        if let Some(address) = chosen.map(|link| link.address) {
            self.address = address;
        }
    }
}
