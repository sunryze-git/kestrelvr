//! The TCP control connection (protocol.md section 4): framing, heartbeats
//! and link loss detection, on a reader and a writer thread.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Instant;

use kestrel_proto::control::{self, Close, CloseReason, ControlMessage, ProtocolVersion, Received};
use kestrel_proto::{DecodeError, PROTOCOL_MAJOR};

use crate::{HEARTBEAT_INTERVAL, LINK_TIMEOUT};

/// What the reader thread reports.
#[derive(Debug)]
pub(crate) enum LinkEvent {
    Message(ControlMessage),
    /// The connection is unusable; no events follow.
    Lost(LinkLoss),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkLoss {
    /// Nothing arrived for [`LINK_TIMEOUT`].
    Silent,
    /// The peer closed the connection.
    Closed,
    Io(ErrorKind),
    /// The peer sent a malformed frame. The reader has answered with
    /// `Close(PROTOCOL_ERROR)`.
    Malformed(DecodeError),
    /// The peer's `Hello` or `Welcome` has another major version, so the
    /// rest of it may not decode.
    ForeignVersion(ProtocolVersion),
}

#[derive(Debug)]
enum Outgoing {
    Message(ControlMessage),
    /// Writes `Close`, then closes the connection.
    Close(Close),
    /// Writes what is queued, then closes the connection.
    Finish,
}

/// Handle to one control connection. Dropping it sends what is queued and
/// closes the connection.
#[derive(Debug)]
pub(crate) struct ControlLink {
    outgoing: Sender<Outgoing>,
    peer: SocketAddr,
}

impl ControlLink {
    /// Starts the reader and writer threads.
    pub(crate) fn open(stream: TcpStream) -> io::Result<(Self, Receiver<LinkEvent>)> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(LINK_TIMEOUT))?;
        stream.set_write_timeout(Some(LINK_TIMEOUT))?;
        let peer = stream.peer_addr()?;
        let (outgoing, queued) = mpsc::channel();
        let (events, received) = mpsc::channel();
        let writer_stream = stream.try_clone()?;
        let writer_events = events.clone();
        thread::Builder::new()
            .name("kestrel-control-writer".into())
            .spawn(move || write_loop(writer_stream, &queued, &writer_events))?;
        let reader_outgoing = outgoing.clone();
        thread::Builder::new()
            .name("kestrel-control-reader".into())
            .spawn(move || read_loop(stream, &events, &reader_outgoing))?;
        Ok((Self { outgoing, peer }, received))
    }

    pub(crate) fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Queues a message. A failed write shows up as [`LinkEvent::Lost`].
    pub(crate) fn send(&self, message: ControlMessage) {
        let _ = self.outgoing.send(Outgoing::Message(message));
    }

    /// Queues `Close`; the connection closes once it is written.
    pub(crate) fn close(&self, reason: CloseReason, detail: Option<&str>) {
        let _ = self.outgoing.send(Outgoing::Close(Close {
            reason,
            version: (reason == CloseReason::VERSION_MISMATCH).then_some(ProtocolVersion::CURRENT),
            message: detail.map(str::to_owned),
        }));
    }
}

impl Drop for ControlLink {
    fn drop(&mut self) {
        let _ = self.outgoing.send(Outgoing::Finish);
    }
}

/// Why waiting for a message ended without one.
#[derive(Debug)]
pub(crate) enum Interrupted {
    Lost(LinkLoss),
    Timeout,
}

/// Waits until `deadline` for the next message other than `Heartbeat`.
pub(crate) fn next_message(
    events: &Receiver<LinkEvent>,
    deadline: Instant,
) -> Result<ControlMessage, Interrupted> {
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(timeout) {
            Ok(LinkEvent::Message(ControlMessage::Heartbeat)) => {}
            Ok(LinkEvent::Message(message)) => return Ok(message),
            Ok(LinkEvent::Lost(loss)) => return Err(Interrupted::Lost(loss)),
            Err(RecvTimeoutError::Timeout) => return Err(Interrupted::Timeout),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Interrupted::Lost(LinkLoss::Closed));
            }
        }
    }
}

fn write_loop(mut stream: TcpStream, queued: &Receiver<Outgoing>, events: &Sender<LinkEvent>) {
    let mut buf = Vec::new();
    loop {
        let (message, last) = match queued.recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(Outgoing::Message(message)) => (message, false),
            Ok(Outgoing::Close(close)) => (ControlMessage::Close(close), true),
            Ok(Outgoing::Finish) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => (ControlMessage::Heartbeat, false),
        };
        buf.clear();
        if let Err(error) = message.encode(&mut buf) {
            tracing::warn!("dropping a control message that cannot be encoded: {error}");
            continue;
        }
        if let Err(error) = stream.write_all(&buf) {
            let _ = events.send(LinkEvent::Lost(LinkLoss::Io(error.kind())));
            break;
        }
        if last {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Both);
}

fn read_loop(mut stream: TcpStream, events: &Sender<LinkEvent>, outgoing: &Sender<Outgoing>) {
    let mut chunk = vec![0; 64 * 1024];
    let mut buf = Vec::new();
    let loss = loop {
        match stream.read(&mut chunk) {
            Ok(0) => break LinkLoss::Closed,
            Ok(len) => buf.extend_from_slice(&chunk[..len]),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break LinkLoss::Silent;
            }
            Err(error) => break LinkLoss::Io(error.kind()),
        }
        if let Err(loss) = drain_frames(&mut buf, events) {
            if let LinkLoss::Malformed(error) = &loss {
                let _ = outgoing.send(Outgoing::Close(Close {
                    reason: CloseReason::PROTOCOL_ERROR,
                    version: None,
                    message: Some(error.to_string()),
                }));
            }
            break loss;
        }
    };
    let _ = events.send(LinkEvent::Lost(loss));
}

/// Passes every whole frame at the front of `buf` on and removes it.
fn drain_frames(buf: &mut Vec<u8>, events: &Sender<LinkEvent>) -> Result<(), LinkLoss> {
    let mut consumed = 0;
    loop {
        let rest = &buf[consumed..];
        match control::decode_frame(rest) {
            Ok(Some((received, len))) => {
                consumed += len;
                if let Received::Message(message) = received {
                    let _ = events.send(LinkEvent::Message(message));
                }
            }
            Ok(None) => break,
            Err(error) => {
                return Err(match control::peek_version(rest) {
                    Ok(Some(version)) if version.major != PROTOCOL_MAJOR => {
                        LinkLoss::ForeignVersion(version)
                    }
                    _ => LinkLoss::Malformed(error),
                });
            }
        }
    }
    buf.drain(..consumed);
    Ok(())
}
