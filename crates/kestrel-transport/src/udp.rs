//! The datagram socket (protocol.md section 5).

use std::io;
use std::net::{SocketAddr, UdpSocket};

use kestrel_proto::EncodeError;
use kestrel_proto::datagram::{PacketHeader, StreamId};
use nix::sys::socket::{setsockopt, sockopt};

use crate::Error;
use crate::seal::DatagramSealer;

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

/// Sends one sealed datagram on a non-media stream with a body from
/// `write_body`.
pub(crate) fn send_message(
    socket: &UdpSocket,
    to: SocketAddr,
    sealer: &DatagramSealer,
    stream: StreamId,
    write_body: impl FnOnce(&mut Vec<u8>) -> Result<(), EncodeError>,
) -> Result<(), Error> {
    let reserved = sealer.reserve().map_err(|_| Error::CountersExhausted)?;
    let mut datagram = Vec::with_capacity(256);
    PacketHeader {
        stream,
        counter: reserved.counter,
    }
    .encode(&mut datagram);
    write_body(&mut datagram)?;
    reserved.seal(&mut datagram, usize::from(PacketHeader::LEN));
    socket.send_to(&datagram, to)?;
    Ok(())
}
