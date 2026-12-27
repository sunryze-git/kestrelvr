//! Browsing finds an advertisement on loopback, on an mDNS port of its own
//! so the test stays off the network's mDNS.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

use kestrel_client_core::discovery::{Browser, DiscoveryEvent};
use kestrel_proto::control::ProtocolVersion;
use kestrel_proto::discovery::{Advertisement, SERVICE_TYPE};
use kestrel_transport::{ClientKeys, PublicKey};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};

const TIMEOUT: Duration = Duration::from_secs(15);

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .and_then(|socket| socket.local_addr())
        .expect("a free UDP port")
        .port()
}

fn advertise(responder: &ServiceDaemon, advertisement: &Advertisement, port: u16) -> String {
    advertise_as(
        responder,
        advertisement.instance_name(),
        advertisement,
        port,
    )
}

fn advertise_as(
    responder: &ServiceDaemon,
    instance: &str,
    advertisement: &Advertisement,
    port: u16,
) -> String {
    let mut service = ServiceInfo::new(
        SERVICE_TYPE,
        instance,
        &advertisement.host_name(),
        IpAddr::from(Ipv4Addr::LOCALHOST),
        port,
        advertisement.txt().as_slice(),
    )
    .expect("valid service");
    service.set_interfaces(vec![IfKind::LoopbackV4]);
    let fullname = service.get_fullname().to_owned();
    responder.register(service).expect("registered");
    fullname
}

#[test]
fn a_server_is_found_by_name_and_matched_to_its_stored_key() {
    let mdns_port = free_udp_port();
    let server_key = PublicKey([0x42; 32]);
    let advertisement = Advertisement {
        name: "Loopback PC".into(),
        version: ProtocolVersion::CURRENT,
        fingerprint: server_key.fingerprint(),
        udp_port: None,
    };
    let responder = ServiceDaemon::new_with_port(mdns_port).expect("responder starts");
    let fullname = advertise(&responder, &advertisement, 9770);

    let browser = Browser::on_port(mdns_port).expect("browser starts");
    let server = browser
        .find("loopback pc", &[], TIMEOUT)
        .expect("the server is found");
    assert_eq!(server.instance, "Loopback PC");
    assert_eq!(server.advertisement, advertisement);
    assert_eq!(
        server.address(),
        Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 9770)))
    );
    assert!(server.is_compatible());

    let dir = tempfile::tempdir().expect("temporary directory");
    let keys = ClientKeys::open(dir.path()).expect("client keys");
    assert_eq!(server.paired_key(&keys).expect("readable"), None);
    keys.add_server("192.0.2.1:9770", None, server_key)
        .expect("stored");
    assert_eq!(
        server.paired_key(&keys).expect("readable"),
        Some(server_key)
    );

    responder.unregister(&fullname).expect("unregistered");
    let lost = loop {
        match browser.next_event(TIMEOUT).expect("an event") {
            DiscoveryEvent::Lost { instance } => break instance,
            DiscoveryEvent::Found(_) => {}
        }
    };
    assert_eq!(lost, "Loopback PC");
    let _ = responder.shutdown();
}

#[test]
fn a_server_with_a_known_key_wins_over_one_with_the_same_name() {
    let mdns_port = free_udp_port();
    let known = PublicKey([0x42; 32]).fingerprint();
    let advertisement = |fingerprint| Advertisement {
        name: "Loopback PC".into(),
        version: ProtocolVersion::CURRENT,
        fingerprint,
        udp_port: None,
    };
    let responder = ServiceDaemon::new_with_port(mdns_port).expect("responder starts");
    advertise_as(
        &responder,
        "Loopback PC (2)",
        &advertisement(PublicKey([0x66; 32]).fingerprint()),
        9771,
    );
    advertise(&responder, &advertisement(known), 9770);

    let browser = Browser::on_port(mdns_port).expect("browser starts");
    let server = browser
        .find("loopback pc", &[known], TIMEOUT)
        .expect("the server is found");
    assert_eq!(server.advertisement.fingerprint, known);
    assert_eq!(
        server.address(),
        Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 9770)))
    );
    let _ = responder.shutdown();
}
