//! The TCP control connection (protocol.md section 4): framing, sealed
//! frames, heartbeats and link loss detection, on a reader and a writer
//! thread.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Instant;

use kestrel_proto::control::{
    self, Close, CloseReason, ControlMessage, ProtocolVersion, Received, Sealed,
};
use kestrel_proto::{DecodeError, PROTOCOL_MAJOR};

use crate::noise::ConnectionKeys;
use crate::seal::{ControlOpener, ControlSealer};
use crate::{HEARTBEAT_INTERVAL, LINK_TIMEOUT};

/// Which end of the connection this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Client,
    Server,
}

/// What the reader thread reports.
#[derive(Debug)]
pub(crate) enum LinkEvent {
    Message(ControlMessage),
    /// `Hello` or `Welcome`, with the frame as it arrived, for the
    /// handshake transcript.
    Greeting(ControlMessage, Vec<u8>),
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
    /// After `AuthResponse`, a frame was not `Sealed` or did not decrypt.
    /// The connection ends without `Close` (protocol.md section 9.5).
    Unauthenticated,
}

#[derive(Debug)]
enum Outgoing {
    Message(ControlMessage),
    /// Writes `Close`, then closes the connection.
    Close(Close),
    /// Seals every later frame.
    Seal(ControlSealer),
    /// Writes what is queued, then closes the connection.
    Finish,
}

/// Handle to one control connection. Dropping it sends what is queued and
/// closes the connection.
#[derive(Debug)]
pub(crate) struct ControlLink {
    outgoing: Sender<Outgoing>,
    openers: Sender<ControlOpener>,
    role: Role,
    peer: SocketAddr,
}

impl ControlLink {
    /// Starts the reader and writer threads.
    pub(crate) fn open(stream: TcpStream, role: Role) -> io::Result<(Self, Receiver<LinkEvent>)> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(LINK_TIMEOUT))?;
        stream.set_write_timeout(Some(LINK_TIMEOUT))?;
        let peer = stream.peer_addr()?;
        let (outgoing, queued) = mpsc::channel();
        let (events, received) = mpsc::channel();
        let (openers, opener) = mpsc::channel();
        let writer_stream = stream.try_clone()?;
        let writer_events = events.clone();
        thread::Builder::new()
            .name("kestrel-control-writer".into())
            .spawn(move || write_loop(writer_stream, &queued, &writer_events))?;
        let reader = Reader {
            role,
            events,
            outgoing: outgoing.clone(),
            opener,
            sealed: None,
            peer_has_sealed: false,
        };
        thread::Builder::new()
            .name("kestrel-control-reader".into())
            .spawn(move || reader.run(stream))?;
        Ok((
            Self {
                outgoing,
                openers,
                role,
                peer,
            },
            received,
        ))
    }

    pub(crate) fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// Queues a message. A failed write shows up as [`LinkEvent::Lost`].
    pub(crate) fn send(&self, message: ControlMessage) {
        let _ = self.outgoing.send(Outgoing::Message(message));
    }

    /// Seals every frame queued after this call and every frame read after
    /// the one that ended the handshake: `AuthInit` on the server,
    /// `AuthResponse` on the client.
    pub(crate) fn seal(&self, keys: &ConnectionKeys) {
        let (send, receive) = match self.role {
            Role::Client => (&keys.control_c2s, &keys.control_s2c),
            Role::Server => (&keys.control_s2c, &keys.control_c2s),
        };
        let _ = self.openers.send(ControlOpener::new(receive.clone()));
        let _ = self
            .outgoing
            .send(Outgoing::Seal(ControlSealer::new(send.clone())));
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
    next_event(events, deadline).map(|(message, _)| message)
}

/// Like [`next_message`], and also returns the frame of a `Hello` or
/// `Welcome`.
pub(crate) fn next_event(
    events: &Receiver<LinkEvent>,
    deadline: Instant,
) -> Result<(ControlMessage, Option<Vec<u8>>), Interrupted> {
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        match events.recv_timeout(timeout) {
            Ok(LinkEvent::Message(ControlMessage::Heartbeat)) => {}
            Ok(LinkEvent::Message(message)) => return Ok((message, None)),
            Ok(LinkEvent::Greeting(message, frame)) => return Ok((message, Some(frame))),
            Ok(LinkEvent::Lost(loss)) => return Err(Interrupted::Lost(loss)),
            Err(RecvTimeoutError::Timeout) => return Err(Interrupted::Timeout),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Interrupted::Lost(LinkLoss::Closed));
            }
        }
    }
}

fn write_loop(mut stream: TcpStream, queued: &Receiver<Outgoing>, events: &Sender<LinkEvent>) {
    let mut sealer: Option<ControlSealer> = None;
    let mut inner = Vec::new();
    let mut buf = Vec::new();
    loop {
        let (message, last) = match queued.recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(Outgoing::Message(message)) => (message, false),
            Ok(Outgoing::Close(close)) => (ControlMessage::Close(close), true),
            Ok(Outgoing::Seal(new)) => {
                sealer = Some(new);
                continue;
            }
            Ok(Outgoing::Finish) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => (ControlMessage::Heartbeat, false),
        };
        buf.clear();
        let encoded = match &mut sealer {
            None => message.encode(&mut buf),
            Some(sealer) => {
                inner.clear();
                message.encode_inner(&mut inner).and_then(|()| {
                    sealer.seal(&mut inner);
                    ControlMessage::Sealed(Sealed {
                        ciphertext: std::mem::take(&mut inner),
                    })
                    .encode(&mut buf)
                })
            }
        };
        if let Err(error) = encoded {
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

/// The reader thread's state.
struct Reader {
    role: Role,
    events: Sender<LinkEvent>,
    outgoing: Sender<Outgoing>,
    /// Delivers the opener once the handshake has derived the keys.
    opener: Receiver<ControlOpener>,
    sealed: Option<ControlOpener>,
    /// A `Sealed` frame has arrived. Until then the server also accepts
    /// plaintext `Heartbeat` frames (protocol.md section 4.4).
    peer_has_sealed: bool,
}

impl Reader {
    fn run(mut self, mut stream: TcpStream) {
        let mut chunk = vec![0; 64 * 1024];
        let mut buf = Vec::new();
        let loss = loop {
            match stream.read(&mut chunk) {
                Ok(0) => break LinkLoss::Closed,
                Ok(len) => buf.extend_from_slice(&chunk[..len]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    break LinkLoss::Silent;
                }
                Err(error) => break LinkLoss::Io(error.kind()),
            }
            if let Err(loss) = self.drain(&mut buf) {
                if let LinkLoss::Malformed(error) = &loss {
                    let _ = self.outgoing.send(Outgoing::Close(Close {
                        reason: CloseReason::PROTOCOL_ERROR,
                        version: None,
                        message: Some(error.to_string()),
                    }));
                }
                break loss;
            }
        };
        let _ = self.events.send(LinkEvent::Lost(loss));
    }

    /// Passes every whole frame at the front of `buf` on and removes it.
    fn drain(&mut self, buf: &mut Vec<u8>) -> Result<(), LinkLoss> {
        let mut consumed = 0;
        let result = loop {
            let rest = &buf[consumed..];
            let (received, len) = match control::decode_frame(rest) {
                Ok(Some(decoded)) => decoded,
                Ok(None) => break Ok(()),
                Err(_) if self.sealed.is_some() => break Err(LinkLoss::Unauthenticated),
                Err(error) => {
                    break Err(match control::peek_version(rest) {
                        Ok(Some(version)) if version.major != PROTOCOL_MAJOR => {
                            LinkLoss::ForeignVersion(version)
                        }
                        _ => LinkLoss::Malformed(error),
                    });
                }
            };
            let frame = &rest[..len];
            consumed += len;
            let delivered = if self.sealed.is_some() {
                self.deliver_sealed(received)
            } else {
                self.deliver_plain(received, frame)
            };
            if let Err(loss) = delivered {
                break Err(loss);
            }
        };
        buf.drain(..consumed);
        result
    }

    fn deliver_plain(&mut self, received: Received, frame: &[u8]) -> Result<(), LinkLoss> {
        let Received::Message(message) = received else {
            return Ok(());
        };
        let ends_handshake = matches!(
            (&message, self.role),
            (ControlMessage::AuthInit(_), Role::Server)
                | (ControlMessage::AuthResponse(_), Role::Client)
        );
        let event = match message {
            ControlMessage::Hello(_) | ControlMessage::Welcome(_) => {
                LinkEvent::Greeting(message, frame.to_vec())
            }
            message => LinkEvent::Message(message),
        };
        let _ = self.events.send(event);
        if ends_handshake {
            // Frames after this one are sealed, so wait for the keys. A
            // handshake that fails drops the link and with it the sender.
            self.sealed = Some(self.opener.recv().map_err(|_| LinkLoss::Closed)?);
        }
        Ok(())
    }

    fn deliver_sealed(&mut self, received: Received) -> Result<(), LinkLoss> {
        let opener = self.sealed.as_mut().expect("only called once sealed");
        let mut sealed = match received {
            Received::Message(ControlMessage::Sealed(sealed)) => sealed,
            Received::Message(ControlMessage::Heartbeat)
                if self.role == Role::Server && !self.peer_has_sealed =>
            {
                return Ok(());
            }
            _ => return Err(LinkLoss::Unauthenticated),
        };
        let inner = opener
            .open(&mut sealed.ciphertext)
            .ok_or(LinkLoss::Unauthenticated)?;
        self.peer_has_sealed = true;
        match ControlMessage::decode_inner(inner).map_err(LinkLoss::Malformed)? {
            Received::Message(message) => {
                let _ = self.events.send(LinkEvent::Message(message));
            }
            Received::Unknown(_) => {}
        }
        Ok(())
    }
}
