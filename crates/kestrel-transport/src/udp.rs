//! The datagram socket and the packet counter (protocol.md section 5.1).

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};

use kestrel_proto::EncodeError;
use kestrel_proto::datagram::{PacketHeader, StreamId};
use nix::sys::socket::{setsockopt, sockopt};

use crate::Error;

/// Requested receive buffer. A 500 KB frame arrives as a burst of about 450
/// datagrams, and the usual 208 KiB default drops part of it before the
/// receiver thread runs. The kernel caps the request at
/// `net.core.rmem_max`.
const RECEIVE_BUFFER: usize = 8 << 20;

pub(crate) fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    setsockopt(&socket, sockopt::RcvBuf, &RECEIVE_BUFFER).map_err(io::Error::from)?;
    Ok(socket)
}

/// Counts the datagrams one side sends in a session. Both sides restart it
/// after each `SessionAccept`.
#[derive(Debug, Default)]
pub(crate) struct PacketCounter(AtomicU64);

impl PacketCounter {
    pub(crate) fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }

    pub(crate) fn reset(&self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

/// Sends one datagram on a non-media stream with a body from `write_body`.
pub(crate) fn send_message(
    socket: &UdpSocket,
    to: SocketAddr,
    counter: &PacketCounter,
    stream: StreamId,
    write_body: impl FnOnce(&mut Vec<u8>) -> Result<(), EncodeError>,
) -> Result<(), Error> {
    let mut datagram = Vec::with_capacity(256);
    PacketHeader {
        stream,
        counter: counter.next(),
    }
    .encode(&mut datagram);
    write_body(&mut datagram)?;
    socket.send_to(&datagram, to)?;
    Ok(())
}
