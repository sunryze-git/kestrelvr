use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// How often blocked threads check whether the proxy was dropped.
const POLL: Duration = Duration::from_millis(20);

/// Relays TCP connections from a local port to a target address.
#[derive(Debug)]
pub struct TcpProxy {
    addr: SocketAddr,
    shared: Arc<Shared>,
    acceptor: Option<JoinHandle<()>>,
}

#[derive(Debug, Default)]
struct Shared {
    stop: AtomicBool,
    stalled: AtomicBool,
    /// Both streams of every relayed connection, for [`TcpProxy::cut`].
    connections: Mutex<Vec<[TcpStream; 2]>>,
    pumps: Mutex<Vec<JoinHandle<()>>>,
}

impl TcpProxy {
    /// Listens on 127.0.0.1 and relays each accepted connection to `target`.
    ///
    /// # Errors
    ///
    /// Fails if the listener cannot be bound.
    pub fn new(target: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared::default());
        let acceptor = {
            let shared = Arc::clone(&shared);
            thread::spawn(move || accept(&listener, target, &shared))
        };
        Ok(Self {
            addr,
            shared,
            acceptor: Some(acceptor),
        })
    }

    /// Address clients connect to.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// While `on` is set, bytes in both directions are read and discarded,
    /// so both ends see a silent link. New connections are still accepted.
    pub fn set_stalled(&self, on: bool) {
        self.shared.stalled.store(on, Ordering::Relaxed);
    }

    /// Closes every relayed connection in both directions.
    pub fn cut(&self) {
        let connections = std::mem::take(&mut *lock(&self.shared.connections));
        for stream in connections.iter().flatten() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for TcpProxy {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        self.cut();
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
        for pump in lock(&self.shared.pumps).drain(..) {
            let _ = pump.join();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn accept(listener: &TcpListener, target: SocketAddr, shared: &Arc<Shared>) {
    while !shared.stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((client, _)) => {
                if let Err(error) = relay(client, target, shared) {
                    tracing::warn!("tcp proxy cannot relay to {target}: {error}");
                }
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(error) => {
                tracing::warn!("tcp proxy stopped accepting: {error}");
                return;
            }
        }
    }
}

fn relay(client: TcpStream, target: SocketAddr, shared: &Arc<Shared>) -> io::Result<()> {
    client.set_nonblocking(false)?;
    let server = TcpStream::connect(target)?;
    for stream in [&client, &server] {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(POLL))?;
    }
    let streams = [
        (client.try_clone()?, server.try_clone()?),
        (server.try_clone()?, client.try_clone()?),
    ];
    lock(&shared.connections).push([client, server]);
    for (from, to) in streams {
        let shared_by_pump = Arc::clone(shared);
        let pump = thread::spawn(move || pump(from, to, &shared_by_pump));
        lock(&shared.pumps).push(pump);
    }
    Ok(())
}

fn pump(mut from: TcpStream, mut to: TcpStream, shared: &Shared) {
    let mut buf = vec![0; 16_384];
    while !shared.stop.load(Ordering::Relaxed) {
        let len = match from.read(&mut buf) {
            Ok(0) => break,
            Ok(len) => len,
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(_) => break,
        };
        if !shared.stalled.load(Ordering::Relaxed) && to.write_all(&buf[..len]).is_err() {
            break;
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}
