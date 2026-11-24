use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use kestrel_netsim::{BurstLoss, Impairment, Profile, RateLimit, Stall, TcpProxy, UdpProxy};

const TIMEOUT: Duration = Duration::from_secs(2);

struct Pair {
    proxy: UdpProxy,
    client: UdpSocket,
    server: UdpSocket,
}

fn pair(seed: u64) -> Pair {
    let proxy = UdpProxy::new(seed).expect("proxy binds");
    let client = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("client binds");
    let server = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("server binds");
    for socket in [&client, &server] {
        socket.set_read_timeout(Some(TIMEOUT)).expect("timeout");
    }
    proxy.set_client(client.local_addr().expect("addr"));
    proxy.set_server(server.local_addr().expect("addr"));
    Pair {
        proxy,
        client,
        server,
    }
}

/// Sends `count` numbered datagrams from the client and returns which
/// arrived at the server, waiting until the proxy has handled them all.
fn upstream_arrivals(pair: &Pair, count: u32) -> Vec<bool> {
    let server = pair.server.try_clone().expect("clone");
    server
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("timeout");
    let receiver = std::thread::spawn(move || {
        let mut arrived = vec![false; usize::try_from(count).expect("fits")];
        let mut buf = [0; 4];
        while let Ok(len) = server.recv(&mut buf) {
            assert_eq!(len, 4);
            arrived[usize::try_from(u32::from_le_bytes(buf)).expect("fits")] = true;
        }
        arrived
    });
    for n in 0..count {
        pair.client
            .send_to(&n.to_le_bytes(), pair.proxy.client_side())
            .expect("send");
        // Stay well below the socket buffers.
        if n % 64 == 63 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let arrived = receiver.join().expect("receiver");
    let stats = pair.proxy.upstream_stats();
    assert_eq!(stats.forwarded + stats.dropped, u64::from(count));
    arrived
}

#[test]
fn udp_relays_both_directions() {
    let pair = pair(1);
    pair.client
        .send_to(b"up", pair.proxy.client_side())
        .expect("send");
    let mut buf = [0; 8];
    let (len, from) = pair.server.recv_from(&mut buf).expect("upstream arrives");
    assert_eq!(&buf[..len], b"up");
    assert_eq!(from, pair.proxy.server_side());

    pair.server
        .send_to(b"down", pair.proxy.server_side())
        .expect("send");
    let (len, from) = pair.client.recv_from(&mut buf).expect("downstream arrives");
    assert_eq!(&buf[..len], b"down");
    assert_eq!(from, pair.proxy.client_side());
}

#[test]
fn random_loss_drops_about_the_configured_share() {
    let pair = pair(2);
    pair.proxy.set_upstream(Impairment {
        loss: 0.25,
        ..Impairment::default()
    });
    let lost = upstream_arrivals(&pair, 4000)
        .into_iter()
        .filter(|arrived| !arrived)
        .count();
    assert!((850..=1150).contains(&lost), "{lost} of 4000 lost");
}

#[test]
fn burst_loss_drops_runs_of_datagrams() {
    let pair = pair(3);
    pair.proxy.set_upstream(Impairment {
        burst: Some(BurstLoss {
            enter: 0.02,
            exit: 0.2,
            loss: 1.0,
        }),
        ..Impairment::default()
    });
    let arrived = upstream_arrivals(&pair, 5000);
    let lost = arrived.iter().filter(|arrived| !**arrived).count();
    let longest_run = arrived
        .split(|arrived| *arrived)
        .map(<[bool]>::len)
        .max()
        .unwrap_or(0);
    // The link spends enter / (enter + exit) of the time in a burst.
    assert!((250..=750).contains(&lost), "{lost} of 5000 lost");
    assert!(longest_run >= 5, "longest loss run is {longest_run}");
}

#[test]
fn the_same_seed_drops_the_same_datagrams() {
    let impairment = Profile::LOSS_AND_BURSTS.upstream;
    let arrivals = [7, 7, 8].map(|seed| {
        let pair = pair(seed);
        pair.proxy.set_upstream(impairment);
        upstream_arrivals(&pair, 3000)
    });
    assert_eq!(arrivals[0], arrivals[1]);
    assert_ne!(arrivals[0], arrivals[2]);
}

#[test]
fn a_rate_limit_spaces_datagrams_and_drops_what_overflows_its_queue() {
    let pair = pair(9);
    // 1000-byte datagrams take 1 ms each at 8 Mbit/s.
    pair.proxy.set_downstream(Impairment {
        rate_limit: Some(RateLimit {
            bits_per_second: 8_000_000,
            queue: Duration::from_millis(10),
        }),
        ..Impairment::default()
    });
    let sent = Instant::now();
    for _ in 0..40 {
        pair.server
            .send_to(&[0; 1000], pair.proxy.server_side())
            .expect("send");
    }
    pair.client
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("timeout");
    let mut buf = [0; 1000];
    let mut arrivals = Vec::new();
    while pair.client.recv(&mut buf).is_ok() {
        arrivals.push(sent.elapsed());
    }
    let stats = pair.proxy.downstream_stats();
    assert!((10..=13).contains(&arrivals.len()), "{arrivals:?}");
    assert_eq!(
        stats.queue_full,
        40 - u64::try_from(arrivals.len()).expect("fits")
    );
    assert_eq!(stats.dropped, stats.queue_full);
    let spread = arrivals[arrivals.len() - 1].saturating_sub(arrivals[0]);
    assert!(spread >= Duration::from_millis(8), "{arrivals:?}");
}

#[test]
fn profiles_are_found_by_name() {
    for profile in Profile::ALL {
        assert_eq!(Profile::named(profile.name), Some(profile));
    }
    assert_eq!(Profile::named("lossy"), None);
}

#[test]
fn delay_and_jitter_hold_datagrams_back() {
    let pair = pair(4);
    pair.proxy.set_downstream(Impairment {
        delay: Duration::from_millis(30),
        jitter: Duration::from_millis(10),
        ..Impairment::default()
    });
    let mut buf = [0; 8];
    for _ in 0..5 {
        let sent = Instant::now();
        pair.server
            .send_to(b"late", pair.proxy.server_side())
            .expect("send");
        pair.client.recv(&mut buf).expect("arrives");
        let elapsed = sent.elapsed();
        assert!(
            (Duration::from_millis(30)..Duration::from_millis(60)).contains(&elapsed),
            "took {elapsed:?}"
        );
    }
}

#[test]
fn a_stall_releases_held_datagrams_together_and_in_order() {
    let pair = pair(6);
    pair.proxy.set_downstream(Impairment {
        stall: Some(Stall {
            period: Duration::from_secs(60),
            length: Duration::from_millis(100),
        }),
        ..Impairment::default()
    });
    let stalled = Instant::now();
    for n in 0_u32..50 {
        pair.server
            .send_to(&n.to_le_bytes(), pair.proxy.server_side())
            .expect("send");
    }
    let mut buf = [0; 4];
    for n in 0_u32..50 {
        pair.client.recv(&mut buf).expect("arrives");
        assert_eq!(u32::from_le_bytes(buf), n);
    }
    let elapsed = stalled.elapsed();
    assert!(elapsed >= Duration::from_millis(100), "took {elapsed:?}");
    // After the stall the link is clear until the next period.
    let sent = Instant::now();
    pair.server
        .send_to(b"next", pair.proxy.server_side())
        .expect("send");
    pair.client.recv(&mut buf).expect("arrives");
    assert!(sent.elapsed() < Duration::from_millis(500));
}

#[test]
fn blackhole_drops_everything_until_lifted() {
    let pair = pair(5);
    pair.proxy.set_blackhole(true);
    pair.client
        .send_to(b"lost", pair.proxy.client_side())
        .expect("send");
    pair.server
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("timeout");
    let mut buf = [0; 8];
    assert!(pair.server.recv(&mut buf).is_err());
    pair.proxy.set_blackhole(false);
    pair.client
        .send_to(b"kept", pair.proxy.client_side())
        .expect("send");
    let len = pair.server.recv(&mut buf).expect("arrives");
    assert_eq!(&buf[..len], b"kept");
}

fn tcp_pair() -> (TcpProxy, TcpStream, TcpStream) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("listener binds");
    let proxy = TcpProxy::new(listener.local_addr().expect("addr")).expect("proxy binds");
    let client = TcpStream::connect(proxy.addr()).expect("connects");
    let (server, _) = listener.accept().expect("proxy connects upstream");
    for stream in [&client, &server] {
        stream.set_read_timeout(Some(TIMEOUT)).expect("timeout");
    }
    (proxy, client, server)
}

#[test]
fn tcp_relays_until_stalled() {
    let (proxy, mut client, mut server) = tcp_pair();
    let mut buf = [0; 5];
    client.write_all(b"hello").expect("write");
    server.read_exact(&mut buf).expect("relayed");
    assert_eq!(&buf, b"hello");

    proxy.set_stalled(true);
    server.write_all(b"quiet").expect("write");
    server
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("timeout");
    client
        .set_read_timeout(Some(Duration::from_millis(100)))
        .expect("timeout");
    let error = client.read(&mut buf).expect_err("nothing arrives");
    assert!(matches!(
        error.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut
    ));

    proxy.set_stalled(false);
    client.write_all(b"again").expect("write");
    server.read_exact(&mut buf).expect("relayed");
    assert_eq!(&buf, b"again");
}

#[test]
fn tcp_cut_closes_both_ends() {
    let (proxy, mut client, mut server) = tcp_pair();
    let mut buf = [0; 1];
    // A relayed byte shows the proxy has registered the connection.
    client.write_all(b"x").expect("write");
    server.read_exact(&mut buf).expect("relayed");
    proxy.cut();
    assert_eq!(client.read(&mut buf).ok(), Some(0));
    assert_eq!(server.read(&mut buf).ok(), Some(0));
}
