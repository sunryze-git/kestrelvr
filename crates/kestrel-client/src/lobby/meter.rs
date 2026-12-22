//! Measures how fast PCs answer on each of their links while the lobby
//! lists them. It times a TCP connection to the control port, which the PC's
//! kernel answers, and closes it without sending anything (protocol.md
//! section 4.4).

use std::io;
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use super::Lobby;

/// How often each address is measured.
const INTERVAL: Duration = Duration::from_secs(2);

/// Connections for one measurement. The fastest counts, since a Wi-Fi radio
/// that was asleep delays the first.
const CONNECTIONS: usize = 3;

/// How long an address may take to answer.
const TIMEOUT: Duration = Duration::from_millis(500);

/// Measures on a thread of its own, which ends when this is dropped.
#[derive(Debug)]
pub(super) struct Meter {
    addresses: Sender<SocketAddr>,
    measured: Receiver<(SocketAddr, Option<Duration>)>,
    /// The addresses of this round that are still to be measured.
    round: Vec<SocketAddr>,
    /// The thread measures an address.
    busy: bool,
    next_round: Option<Instant>,
}

impl Meter {
    /// # Errors
    ///
    /// Fails if the thread cannot start.
    pub(super) fn start() -> io::Result<Self> {
        let (addresses, to_measure) = mpsc::channel();
        let (results, measured) = mpsc::channel();
        thread::Builder::new()
            .name("kestrel-links".to_owned())
            .spawn(move || {
                for address in to_measure {
                    if results.send((address, response(address))).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self {
            addresses,
            measured,
            round: Vec::new(),
            busy: false,
            next_round: None,
        })
    }

    /// Hands a result to `lobby` and has the next address measured. The thread
    /// gets one at a time, so it stops soon after the list closes.
    pub(super) fn follow(&mut self, lobby: &mut Lobby, now: Instant) {
        for (address, response) in self.measured.try_iter() {
            self.busy = false;
            lobby.link_measured(address, response);
        }
        let round_due = self.next_round.is_none_or(|due| now >= due);
        if self.busy || (self.round.is_empty() && !round_due) {
            return;
        }
        let shown = lobby.addresses_to_measure();
        if self.round.is_empty() {
            self.round.clone_from(&shown);
            self.next_round = Some(now + INTERVAL);
        }
        self.round.retain(|address| shown.contains(address));
        if let Some(address) = self.round.pop() {
            self.busy = self.addresses.send(address).is_ok();
        }
    }
}

/// How long `address` takes to accept a connection, or `None` if it does
/// not.
fn response(address: SocketAddr) -> Option<Duration> {
    (0..CONNECTIONS)
        .map_while(|_| {
            let start = Instant::now();
            TcpStream::connect_timeout(&address, TIMEOUT)
                .ok()
                .map(|_| start.elapsed())
        })
        .min()
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn only_an_address_that_accepts_connections_has_a_response_time() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        assert!(response(address).is_some_and(|response| response < TIMEOUT));
        drop(listener);
        assert_eq!(response(address), None);
    }
}
