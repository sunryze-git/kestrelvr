use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::sys::socket::{setsockopt, sockopt};

use crate::{Impairment, RateLimit, Stall};

/// How often blocked threads check whether the proxy was dropped.
const POLL: Duration = Duration::from_millis(20);

/// Datagram counts for one direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    pub forwarded: u64,
    /// Bytes of the forwarded datagrams.
    pub forwarded_bytes: u64,
    pub dropped: u64,
    /// Of `dropped`, those that found the rate limit's queue full.
    pub queue_full: u64,
}

/// Relays datagrams between a client and a server on loopback.
///
/// The client sends to [`client_side`](Self::client_side) and the server to
/// [`server_side`](Self::server_side); each side sees the proxy as its peer.
/// Datagrams are dropped until both ends are set with
/// [`set_client`](Self::set_client) and [`set_server`](Self::set_server).
#[derive(Debug)]
pub struct UdpProxy {
    client_side: SocketAddr,
    server_side: SocketAddr,
    upstream: Arc<Direction>,
    downstream: Arc<Direction>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl UdpProxy {
    /// Binds both sides on 127.0.0.1. `seed` makes the random loss and
    /// jitter repeatable: the nth datagram of a direction meets the same
    /// random draws in every run with the same seed and impairment.
    ///
    /// # Errors
    ///
    /// Fails if a socket cannot be bound or configured.
    pub fn new(seed: u64) -> io::Result<Self> {
        let client_socket = bind()?;
        let server_socket = bind()?;
        let upstream = Arc::new(Direction::new(seed));
        let downstream = Arc::new(Direction::new(seed.wrapping_add(1)));
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for (from, to, direction) in [
            (&client_socket, &server_socket, &upstream),
            (&server_socket, &client_socket, &downstream),
        ] {
            let (queue, pending) = mpsc::channel();
            let (from, to) = (from.try_clone()?, to.try_clone()?);
            let (direction, stop) = (Arc::clone(direction), Arc::clone(&stop));
            threads.push(thread::spawn(move || {
                receive(&from, &direction, &queue, &stop);
            }));
            threads.push(thread::spawn(move || release(&to, &pending)));
        }
        Ok(Self {
            client_side: client_socket.local_addr()?,
            server_side: server_socket.local_addr()?,
            upstream,
            downstream,
            stop,
            threads,
        })
    }

    /// Address the client sends to.
    #[must_use]
    pub fn client_side(&self) -> SocketAddr {
        self.client_side
    }

    /// Address the server sends to.
    #[must_use]
    pub fn server_side(&self) -> SocketAddr {
        self.server_side
    }

    /// Where datagrams from the server go.
    pub fn set_client(&self, addr: SocketAddr) {
        self.downstream.lock().target = Some(addr);
    }

    /// Where datagrams from the client go.
    pub fn set_server(&self, addr: SocketAddr) {
        self.upstream.lock().target = Some(addr);
    }

    /// Impairs datagrams from the client to the server.
    pub fn set_upstream(&self, impairment: Impairment) {
        self.upstream.lock().impair(impairment);
    }

    /// Impairs datagrams from the server to the client.
    pub fn set_downstream(&self, impairment: Impairment) {
        self.downstream.lock().impair(impairment);
    }

    /// Drops every datagram in both directions while `on` is set.
    pub fn set_blackhole(&self, on: bool) {
        self.upstream.lock().blackhole = on;
        self.downstream.lock().blackhole = on;
    }

    /// Counts for datagrams from the client to the server.
    #[must_use]
    pub fn upstream_stats(&self) -> Stats {
        self.upstream.lock().stats
    }

    /// Counts for datagrams from the server to the client.
    #[must_use]
    pub fn downstream_stats(&self) -> Stats {
        self.downstream.lock().stats
    }
}

impl Drop for UdpProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// Requested receive buffer, so that bursts of large frames are not dropped
/// before the relay thread reads them. The kernel caps it at
/// `net.core.rmem_max`.
const RECEIVE_BUFFER: usize = 8 << 20;

fn bind() -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    socket.set_read_timeout(Some(POLL))?;
    setsockopt(&socket, sockopt::RcvBuf, &RECEIVE_BUFFER).map_err(io::Error::from)?;
    Ok(socket)
}

#[derive(Debug)]
struct Direction(Mutex<DirectionState>);

#[derive(Debug)]
struct DirectionState {
    target: Option<SocketAddr>,
    impairment: Impairment,
    blackhole: bool,
    in_burst: bool,
    rng: fastrand::Rng,
    stats: Stats,
    /// When `impairment` was set. Stalls are counted from here.
    impaired_since: Instant,
    /// When the rate limit has sent every datagram queued so far.
    link_free_at: Instant,
}

impl Direction {
    fn new(seed: u64) -> Self {
        Self(Mutex::new(DirectionState {
            target: None,
            impairment: Impairment::default(),
            blackhole: false,
            in_burst: false,
            rng: fastrand::Rng::with_seed(seed),
            stats: Stats::default(),
            impaired_since: Instant::now(),
            link_free_at: Instant::now(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, DirectionState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl DirectionState {
    fn impair(&mut self, impairment: Impairment) {
        self.impairment = impairment;
        self.impaired_since = Instant::now();
    }

    /// Decides the fate of a datagram of `len` bytes arriving at `now`:
    /// where and after how long to send it, or `None` to drop it.
    ///
    /// Every datagram takes the same three random draws, so that what one
    /// datagram meets does not depend on what happened to earlier ones.
    fn admit(&mut self, now: Instant, len: usize) -> Option<(SocketAddr, Duration)> {
        let Impairment {
            loss,
            burst,
            rate_limit,
            delay,
            jitter,
            stall,
        } = self.impairment;
        let [flip_draw, loss_draw, jitter_draw] = [(); 3].map(|()| self.rng.f64());
        let mut loss = loss;
        if let Some(burst) = burst {
            let flip = if self.in_burst {
                burst.exit
            } else {
                burst.enter
            };
            if flip_draw < flip {
                self.in_burst = !self.in_burst;
            }
            if self.in_burst {
                loss = burst.loss;
            }
        }
        let Some(target) = self.target.filter(|_| !self.blackhole) else {
            self.stats.dropped += 1;
            return None;
        };
        let queued = match rate_limit {
            Some(limit) => {
                let Some(queued) = self.enqueue(limit, now, len) else {
                    self.stats.dropped += 1;
                    self.stats.queue_full += 1;
                    return None;
                };
                queued
            }
            None => Duration::ZERO,
        };
        if loss_draw < loss {
            self.stats.dropped += 1;
            return None;
        }
        self.stats.forwarded += 1;
        self.stats.forwarded_bytes += u64::try_from(len).unwrap_or(u64::MAX);
        let held = stall.map_or(Duration::ZERO, |stall| self.held_for(stall, now));
        Some((target, queued + held + delay + jitter.mul_f64(jitter_draw)))
    }

    /// Puts a datagram of `len` bytes arriving at `now` into the rate
    /// limit's queue and returns how long until it has been sent, or `None`
    /// if the queue is full.
    fn enqueue(&mut self, limit: RateLimit, now: Instant, len: usize) -> Option<Duration> {
        let start = self.link_free_at.max(now);
        if start - now > limit.queue {
            return None;
        }
        let bits = u128::try_from(len).unwrap_or(u128::MAX) * 8;
        let nanos = bits * 1_000_000_000 / u128::from(limit.bits_per_second.max(1));
        self.link_free_at = start + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX));
        Some(self.link_free_at - now)
    }

    /// How long a datagram arriving at `now` waits for the stall to end.
    /// Every datagram held by one stall is due at the same instant, so they
    /// leave in arrival order.
    fn held_for(&self, stall: Stall, now: Instant) -> Duration {
        let period = stall.period.as_nanos().max(1);
        let phase = now
            .saturating_duration_since(self.impaired_since)
            .as_nanos()
            % period;
        let length = stall.length.as_nanos();
        Duration::from_nanos(u64::try_from(length.saturating_sub(phase)).unwrap_or(u64::MAX))
    }
}

/// A datagram waiting for its release time. The sequence number keeps
/// datagrams with the same release time in arrival order.
type Pending = Reverse<(Instant, u64, SocketAddr, Vec<u8>)>;

fn receive(socket: &UdpSocket, direction: &Direction, queue: &Sender<Pending>, stop: &AtomicBool) {
    let mut buf = vec![0; 65_536];
    let mut sequence = 0;
    while !stop.load(Ordering::Relaxed) {
        let Ok(len) = socket.recv(&mut buf) else {
            continue;
        };
        let now = Instant::now();
        let Some((target, delay)) = direction.lock().admit(now, len) else {
            continue;
        };
        sequence += 1;
        let due = now + delay;
        if queue
            .send(Reverse((due, sequence, target, buf[..len].to_vec())))
            .is_err()
        {
            return;
        }
    }
}

fn release(socket: &UdpSocket, queue: &Receiver<Pending>) {
    let mut waiting = BinaryHeap::new();
    loop {
        let timeout = waiting.peek().map_or(POLL, |Reverse((due, ..)): &Pending| {
            due.saturating_duration_since(Instant::now())
        });
        match queue.recv_timeout(timeout) {
            Ok(datagram) => waiting.push(datagram),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = Instant::now();
        while let Some(Reverse((due, ..))) = waiting.peek()
            && *due <= now
        {
            let Some(Reverse((_, _, target, bytes))) = waiting.pop() else {
                break;
            };
            let _ = socket.send_to(&bytes, target);
        }
    }
}
