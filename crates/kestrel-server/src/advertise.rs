//! The mDNS advertisement (protocol.md section 10). `mdns-sd` answers
//! queries on a thread of its own. It binds UDP port 5353 with
//! `SO_REUSEPORT`, so it runs next to Avahi, and publishes its own host
//! name, so it does not contest the one Avahi publishes.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use kestrel_proto::discovery::{Advertisement, SERVICE_TYPE};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use tracing::{info, warn};

/// How long stopping waits for the goodbye packets to go out.
const GOODBYE_TIMEOUT: Duration = Duration::from_secs(1);

/// What is advertised, to skip registrations that would change nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Registration {
    advertisement: Advertisement,
    address: SocketAddr,
}

pub struct Advertiser {
    port: u16,
    responder: Option<ServiceDaemon>,
    registered: Option<(Registration, String)>,
}

impl fmt::Debug for Advertiser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Advertiser")
            .field("port", &self.port)
            .field("registered", &self.registered)
            .finish_non_exhaustive()
    }
}

impl Advertiser {
    /// An advertiser that answers on UDP `port`, 5353 but in tests.
    pub fn new(port: u16) -> Self {
        Self {
            port,
            responder: None,
            registered: None,
        }
    }

    /// Advertises the server listening on `address`, replacing what was
    /// advertised before. `None` withdraws the advertisement.
    pub fn set(&mut self, advertisement: Option<(Advertisement, SocketAddr)>) {
        let wanted = advertisement.map(|(advertisement, address)| Registration {
            advertisement,
            address,
        });
        if self
            .registered
            .as_ref()
            .map(|(registration, _)| registration)
            == wanted.as_ref()
        {
            return;
        }
        self.withdraw();
        let Some(registration) = wanted else { return };
        match self.register(&registration) {
            Ok(fullname) => {
                info!("advertising {fullname} over mDNS");
                self.registered = Some((registration, fullname));
            }
            Err(error) => {
                warn!("cannot advertise over mDNS: {error}; headsets can still connect by address");
            }
        }
    }

    fn register(&mut self, registration: &Registration) -> Result<String, mdns_sd::Error> {
        let responder = match &self.responder {
            Some(responder) => responder,
            None => self
                .responder
                .insert(ServiceDaemon::new_with_port(self.port)?),
        };
        let Registration {
            advertisement,
            address,
        } = registration;
        let ip = address.ip();
        let addresses: Vec<IpAddr> = if ip.is_unspecified() {
            Vec::new()
        } else {
            vec![ip]
        };
        let mut service = ServiceInfo::new(
            SERVICE_TYPE,
            advertisement.instance_name(),
            &advertisement.host_name(),
            addresses.as_slice(),
            address.port(),
            advertisement.txt().as_slice(),
        )?;
        service.set_interfaces(vec![match ip {
            IpAddr::V4(ip) if ip.is_unspecified() => IfKind::IPv4,
            ip if ip.is_unspecified() => IfKind::All,
            ip => IfKind::Addr(ip),
        }]);
        if ip.is_unspecified() {
            service = service.enable_addr_auto();
        }
        let fullname = service.get_fullname().to_owned();
        responder.register(service)?;
        Ok(fullname)
    }

    /// Withdraws the advertisement with goodbye packets.
    fn withdraw(&mut self) -> Option<mdns_sd::Receiver<mdns_sd::UnregisterStatus>> {
        let (_, fullname) = self.registered.take()?;
        let responder = self.responder.as_ref()?;
        info!("withdrawing {fullname} from mDNS");
        responder.unregister(&fullname).ok()
    }

    /// Withdraws the advertisement and stops the responder. Waits up to a
    /// second for the goodbye packets.
    pub fn stop(&mut self) {
        if let Some(done) = self.withdraw() {
            let _ = done.recv_timeout(GOODBYE_TIMEOUT);
        }
        if let Some(responder) = self.responder.take()
            && let Ok(done) = responder.shutdown()
        {
            let _ = done.recv_timeout(GOODBYE_TIMEOUT);
        }
    }
}
