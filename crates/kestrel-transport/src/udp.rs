//! The datagram socket (protocol.md section 5).

use std::cell::RefCell;
use std::io;
use std::net::{SocketAddr, UdpSocket};

use kestrel_proto::EncodeError;
use kestrel_proto::datagram::{AudioHeader, PacketHeader, StreamId, TAG_LEN};
use nix::sys::socket::{setsockopt, sockopt};

use crate::seal::DatagramSealer;
use crate::{Error, MAX_DATAGRAM};

/// Requested receive buffer. A 500 KB frame arrives as a burst of about 450
/// datagrams, and the usual 208 KiB default drops part of it before the
/// receiver thread runs. The kernel caps the request at
/// `net.core.rmem_max`.
const RECEIVE_BUFFER: usize = 8 << 20;

/// Requested send buffer so bursty frame sends do not drop in the local
/// socket queue. Capped by the kernel at `net.core.wmem_max`; failure falls
/// back to the OS default.
const SEND_BUFFER: usize = 4 << 20;

/// Initial capacity of the per-thread send scratch buffer, sized for an
/// MTU-length datagram so steady-state non-media sends do not reallocate.
const INITIAL_SEND_BUF: usize = 1500;

thread_local! {
    static SEND_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_send_buf<T>(min_cap: usize, f: impl FnOnce(&mut Vec<u8>) -> T) -> T {
    let target = min_cap.max(INITIAL_SEND_BUF);
    SEND_BUF.with(|cell| {
        if let Ok(mut buf) = cell.try_borrow_mut() {
            buf.clear();
            if buf.capacity() < target {
                buf.reserve(target);
            }
            f(&mut buf)
        } else {
            let mut buf = Vec::with_capacity(target);
            f(&mut buf)
        }
    })
}

pub(crate) fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    setsockopt(&socket, sockopt::RcvBuf, &RECEIVE_BUFFER).map_err(io::Error::from)?;
    if let Err(error) = setsockopt(&socket, sockopt::SndBuf, &SEND_BUFFER) {
        tracing::debug!("could not resize UDP send buffer: {error}");
    }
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
    with_send_buf(256, |datagram| {
        PacketHeader {
            stream,
            counter: reserved.counter,
        }
        .encode(datagram);
        write_body(datagram)?;
        reserved.seal(datagram, usize::from(PacketHeader::LEN));
        socket.send_to(datagram, to)?;
        Ok(())
    })
}

/// Sends one sealed Opus packet on an audio stream (protocol.md section
/// 5.4).
pub(crate) fn send_audio(
    socket: &UdpSocket,
    to: SocketAddr,
    sealer: &DatagramSealer,
    stream: StreamId,
    sequence: u32,
    timestamp: u32,
    opus: &[u8],
) -> Result<(), Error> {
    let reserved = sealer.reserve().map_err(|_| Error::CountersExhausted)?;
    let needed = usize::from(AudioHeader::LEN) + opus.len() + TAG_LEN;
    with_send_buf(needed, |datagram| {
        AudioHeader {
            stream,
            counter: reserved.counter,
            sequence,
            timestamp,
        }
        .encode(datagram);
        datagram.extend_from_slice(opus);
        reserved.seal(datagram, usize::from(AudioHeader::LEN));
        socket.send_to(datagram, to)?;
        Ok(())
    })
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod batch {
    use std::io::{self, ErrorKind};
    use std::mem::{self, size_of};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
    use std::os::fd::AsRawFd;

    use nix::libc;

    use super::MAX_DATAGRAM;

    /// Stride between receive slots: fits `MAX_DATAGRAM` (65,507) with a
    /// 64-byte offset past 64 KiB so consecutive slots do not alias the same
    /// L1 cache set.
    const SLOT_STRIDE: usize = MAX_DATAGRAM.next_multiple_of(64) + 64;

    /// Maximum datagrams sent in a single `sendmmsg` syscall.
    pub(crate) const SEND_BATCH_SIZE: usize = 64;

    /// Reusable batch receive buffers for `recvmmsg(MSG_WAITFORONE)`.
    pub(crate) struct RecvBatch {
        capacity: usize,
        storage: Box<[u8]>,
        addrs: Box<[libc::sockaddr_storage]>,
        iovs: Box<[libc::iovec]>,
        msgs: Box<[libc::mmsghdr]>,
        received: usize,
    }

    impl RecvBatch {
        pub(crate) fn new(capacity: usize) -> Self {
            assert!(capacity > 0, "batch capacity must be non-zero");
            // SAFETY: `sockaddr_storage`, `iovec`, and `mmsghdr` are C POD structs
            // where all-zero bit patterns are valid.
            let zero_addr: libc::sockaddr_storage = unsafe { mem::zeroed() };
            // SAFETY: see above.
            let zero_iov: libc::iovec = unsafe { mem::zeroed() };
            // SAFETY: see above.
            let zero_msg: libc::mmsghdr = unsafe { mem::zeroed() };
            Self {
                capacity,
                storage: vec![0u8; capacity * SLOT_STRIDE].into_boxed_slice(),
                addrs: vec![zero_addr; capacity].into_boxed_slice(),
                iovs: vec![zero_iov; capacity].into_boxed_slice(),
                msgs: vec![zero_msg; capacity].into_boxed_slice(),
                received: 0,
            }
        }

        /// Blocks for the first datagram (respecting the socket's read timeout)
        /// and drains any further queued datagrams up to `capacity` in one
        /// `recvmmsg` syscall.
        pub(crate) fn recv(&mut self, socket: &UdpSocket) -> io::Result<usize> {
            let storage_base = self.storage.as_mut_ptr();
            for i in 0..self.capacity {
                // SAFETY: `i < self.capacity`, so `i * SLOT_STRIDE` is within `self.storage`.
                let slot_ptr = unsafe { storage_base.add(i * SLOT_STRIDE) };
                self.iovs[i].iov_base = slot_ptr.cast::<libc::c_void>();
                self.iovs[i].iov_len = MAX_DATAGRAM;
            }
            let addrs_base = self.addrs.as_mut_ptr();
            let iovs_base = self.iovs.as_mut_ptr();
            let addr_len =
                libc::socklen_t::try_from(size_of::<libc::sockaddr_storage>()).expect("fits");
            for i in 0..self.capacity {
                let hdr = &mut self.msgs[i].msg_hdr;
                // SAFETY: `i < self.capacity`, so `addrs_base.add(i)` is within `self.addrs`.
                hdr.msg_name = unsafe { addrs_base.add(i) }.cast::<libc::c_void>();
                hdr.msg_namelen = addr_len;
                // SAFETY: `i < self.capacity`, so `iovs_base.add(i)` is within `self.iovs`;
                // `self.iovs` is not mutated again before the syscall completes.
                hdr.msg_iov = unsafe { iovs_base.add(i) };
                hdr.msg_iovlen = 1;
                hdr.msg_control = std::ptr::null_mut();
                hdr.msg_controllen = 0;
                hdr.msg_flags = 0;
                self.msgs[i].msg_len = 0;
            }
            let vlen = libc::c_uint::try_from(self.capacity).expect("batch fits c_uint");
            #[cfg(target_os = "android")]
            let timeout: *const libc::timespec = std::ptr::null();
            #[cfg(not(target_os = "android"))]
            let timeout: *mut libc::timespec = std::ptr::null_mut();
            loop {
                // SAFETY: `socket` is a valid open UDP file descriptor; `self.msgs` holds `vlen`
                // initialized `mmsghdr` entries pointing into `self.storage`, `self.addrs`, and
                // `self.iovs`, which remain live and unaliased for the duration of this syscall.
                let ret = unsafe {
                    libc::recvmmsg(
                        socket.as_raw_fd(),
                        self.msgs.as_mut_ptr(),
                        vlen,
                        waitforone_flags(),
                        timeout,
                    )
                };
                if ret >= 0 {
                    let count = usize::try_from(ret).expect("non-negative");
                    self.received = count;
                    return Ok(count);
                }
                let err = io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                self.received = 0;
                return Err(err);
            }
        }

        /// Visits each datagram received by the preceding [`recv`](Self::recv).
        pub(crate) fn for_each(&mut self, mut visit: impl FnMut(&mut [u8], SocketAddr)) {
            let count = self.received;
            self.received = 0;
            for i in 0..count {
                let len = usize::try_from(self.msgs[i].msg_len).unwrap_or(0);
                let Some(from) =
                    raw_to_socket_addr(&self.addrs[i], self.msgs[i].msg_hdr.msg_namelen)
                else {
                    continue;
                };
                let start = i * SLOT_STRIDE;
                let end = start + len.min(MAX_DATAGRAM);
                visit(&mut self.storage[start..end], from);
            }
        }
    }

    #[cfg(target_env = "musl")]
    fn waitforone_flags() -> libc::c_uint {
        libc::MSG_WAITFORONE.cast_unsigned()
    }

    #[cfg(not(target_env = "musl"))]
    fn waitforone_flags() -> libc::c_int {
        libc::MSG_WAITFORONE
    }

    /// Sends every slice in `ranges` (offsets into `buf`) to `to` using `sendmmsg`.
    pub(crate) fn send_batch(
        socket: &UdpSocket,
        to: SocketAddr,
        buf: &[u8],
        ranges: &[(usize, usize)],
    ) -> io::Result<()> {
        if ranges.is_empty() {
            return Ok(());
        }
        if ranges.len() == 1 {
            let (start, end) = ranges[0];
            socket.send_to(&buf[start..end], to)?;
            return Ok(());
        }
        let (mut raw_addr, raw_len) = socket_addr_to_raw(to);
        let addr_ptr = (&raw mut raw_addr).cast::<libc::c_void>();
        // SAFETY: `iovec` and `mmsghdr` are C POD structs where all-zero is valid.
        let mut iovs: [libc::iovec; SEND_BATCH_SIZE] = unsafe { mem::zeroed() };
        // SAFETY: see above.
        let mut msgs: [libc::mmsghdr; SEND_BATCH_SIZE] = unsafe { mem::zeroed() };
        let fd = socket.as_raw_fd();
        let mut first_error = None;

        for chunk in ranges.chunks(SEND_BATCH_SIZE) {
            for (i, &(start, end)) in chunk.iter().enumerate() {
                let slice = &buf[start..end];
                iovs[i].iov_base = slice.as_ptr().cast_mut().cast::<libc::c_void>();
                iovs[i].iov_len = slice.len();
            }
            let iovs_ptr = iovs.as_mut_ptr();
            for (i, msg) in msgs[..chunk.len()].iter_mut().enumerate() {
                let hdr = &mut msg.msg_hdr;
                hdr.msg_name = addr_ptr;
                hdr.msg_namelen = raw_len;
                // SAFETY: `i < chunk.len() <= SEND_BATCH_SIZE`, so `iovs_ptr.add(i)` is in bounds
                // and `iovs` is not accessed through another reference before `sendmmsg` returns.
                hdr.msg_iov = unsafe { iovs_ptr.add(i) };
                hdr.msg_iovlen = 1;
                hdr.msg_control = std::ptr::null_mut();
                hdr.msg_controllen = 0;
                hdr.msg_flags = 0;
                msg.msg_len = 0;
            }
            let result = send_chunk(chunk.len(), |sent| {
                let vlen =
                    libc::c_uint::try_from(chunk.len() - sent).expect("chunk fits in c_uint");
                // SAFETY: `fd` is a valid open UDP socket; `msgs[sent..chunk.len()]` are
                // initialized `mmsghdr` entries pointing into `buf` (read-only by kernel),
                // `raw_addr`, and `iovs`, all alive for the duration of this syscall.
                let ret = unsafe { libc::sendmmsg(fd, msgs[sent..].as_mut_ptr(), vlen, 0) };
                match ret.cmp(&0) {
                    std::cmp::Ordering::Greater => Ok(usize::try_from(ret).expect("positive")),
                    std::cmp::Ordering::Equal => Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "sendmmsg sent zero datagrams",
                    )),
                    std::cmp::Ordering::Less => Err(io::Error::last_os_error()),
                }
            });
            if let Err(err) = result {
                first_error.get_or_insert(err);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Drives `deliver(sent)` until `count` messages are consumed. `deliver` returns how many
    /// messages from index `sent` it delivered. A failed message is skipped so one transient
    /// error does not drop the rest of the chunk; the first error is returned at the end.
    pub(super) fn send_chunk(
        count: usize,
        mut deliver: impl FnMut(usize) -> io::Result<usize>,
    ) -> io::Result<()> {
        let mut sent = 0usize;
        let mut first_error = None;
        while sent < count {
            match deliver(sent) {
                Ok(n) => sent += n,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => {
                    first_error.get_or_insert(err);
                    sent += 1;
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn socket_addr_to_raw(addr: SocketAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
        // SAFETY: `sockaddr_storage` is a C POD struct where all-zero is valid.
        let mut storage: libc::sockaddr_storage = unsafe { mem::zeroed() };
        match addr {
            SocketAddr::V4(v4) => {
                // SAFETY: `sockaddr_in` is a C POD struct where all-zero is valid.
                let mut sin: libc::sockaddr_in = unsafe { mem::zeroed() };
                sin.sin_family = libc::sa_family_t::try_from(libc::AF_INET).expect("AF_INET fits");
                sin.sin_port = v4.port().to_be();
                sin.sin_addr = libc::in_addr {
                    s_addr: u32::from_ne_bytes(v4.ip().octets()),
                };
                // SAFETY: `sockaddr_storage` is at least as large and aligned as `sockaddr_in`.
                unsafe {
                    std::ptr::from_mut(&mut storage)
                        .cast::<libc::sockaddr_in>()
                        .write(sin);
                }
                let len = libc::socklen_t::try_from(size_of::<libc::sockaddr_in>()).expect("fits");
                (storage, len)
            }
            SocketAddr::V6(v6) => {
                // SAFETY: `sockaddr_in6` is a C POD struct where all-zero is valid.
                let mut sin6: libc::sockaddr_in6 = unsafe { mem::zeroed() };
                sin6.sin6_family =
                    libc::sa_family_t::try_from(libc::AF_INET6).expect("AF_INET6 fits");
                sin6.sin6_port = v6.port().to_be();
                sin6.sin6_flowinfo = v6.flowinfo();
                sin6.sin6_addr = libc::in6_addr {
                    s6_addr: v6.ip().octets(),
                };
                sin6.sin6_scope_id = v6.scope_id();
                // SAFETY: `sockaddr_storage` is at least as large and aligned as `sockaddr_in6`.
                unsafe {
                    std::ptr::from_mut(&mut storage)
                        .cast::<libc::sockaddr_in6>()
                        .write(sin6);
                }
                let len = libc::socklen_t::try_from(size_of::<libc::sockaddr_in6>()).expect("fits");
                (storage, len)
            }
        }
    }

    fn raw_to_socket_addr(
        storage: &libc::sockaddr_storage,
        len: libc::socklen_t,
    ) -> Option<SocketAddr> {
        let len = usize::try_from(len).ok()?;
        if len < size_of::<libc::sa_family_t>() {
            return None;
        }
        match i32::from(storage.ss_family) {
            libc::AF_INET => {
                if len < size_of::<libc::sockaddr_in>() {
                    return None;
                }
                // SAFETY: `ss_family == AF_INET`, `len >= size_of::<sockaddr_in>()`, and
                // `sockaddr_storage` has alignment at least as strict as `sockaddr_in`.
                let sin = unsafe { *std::ptr::from_ref(storage).cast::<libc::sockaddr_in>() };
                let ip = Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes());
                let port = u16::from_be(sin.sin_port);
                Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
            }
            libc::AF_INET6 => {
                if len < size_of::<libc::sockaddr_in6>() {
                    return None;
                }
                // SAFETY: `ss_family == AF_INET6`, `len >= size_of::<sockaddr_in6>()`, and
                // `sockaddr_storage` has alignment at least as strict as `sockaddr_in6`.
                let sin6 = unsafe { *std::ptr::from_ref(storage).cast::<libc::sockaddr_in6>() };
                let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                let port = u16::from_be(sin6.sin6_port);
                Some(SocketAddr::V6(SocketAddrV6::new(
                    ip,
                    port,
                    sin6.sin6_flowinfo,
                    sin6.sin6_scope_id,
                )))
            }
            _ => None,
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod batch {
    use std::io;
    use std::net::{SocketAddr, UdpSocket};

    use super::MAX_DATAGRAM;

    pub(crate) const SEND_BATCH_SIZE: usize = 64;

    pub(crate) fn send_batch(
        socket: &UdpSocket,
        to: SocketAddr,
        buf: &[u8],
        ranges: &[(usize, usize)],
    ) -> io::Result<()> {
        for &(start, end) in ranges {
            socket.send_to(&buf[start..end], to)?;
        }
        Ok(())
    }

    pub(crate) struct RecvBatch {
        buf: Vec<u8>,
        received: Option<(usize, SocketAddr)>,
    }

    impl RecvBatch {
        pub(crate) fn new(_capacity: usize) -> Self {
            Self {
                buf: vec![0u8; MAX_DATAGRAM],
                received: None,
            }
        }

        pub(crate) fn recv(&mut self, socket: &UdpSocket) -> io::Result<usize> {
            let (len, from) = socket.recv_from(&mut self.buf)?;
            self.received = Some((len, from));
            Ok(1)
        }

        pub(crate) fn for_each(&mut self, mut visit: impl FnMut(&mut [u8], SocketAddr)) {
            if let Some((len, from)) = self.received.take() {
                visit(&mut self.buf[..len], from);
            }
        }
    }
}

pub(crate) use batch::{RecvBatch, SEND_BATCH_SIZE, send_batch};

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use kestrel_proto::input::{
        Buttons, ControllerInput, ControllerPose, EyeGaze, HAND_JOINT_COUNT, HandJoint,
        HandJointFlags, HandJoints, HeadPose, InputRecord,
    };
    use kestrel_proto::{Hand, Pose, PoseFlags, Velocity};
    use zeroize::Zeroizing;

    use super::*;
    use crate::MAX_SHARD_PAYLOAD;
    use crate::seal::Direction;

    #[test]
    fn recv_batch_drains_burst_and_preserves_addresses() {
        let receiver = bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).expect("receiver");
        receiver
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("timeout");
        let sender = bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).expect("sender");
        let sender_addr = sender.local_addr().expect("sender addr");
        let to = receiver.local_addr().expect("receiver addr");

        for i in 0..40u8 {
            sender.send_to(&[i; 1200], to).expect("sent");
        }
        let mut batch = RecvBatch::new(64);
        let mut got = Vec::new();
        while got.len() < 40 {
            let n = batch.recv(&receiver).expect("received");
            assert!(n >= 1);
            batch.for_each(|pkt, from| {
                assert_eq!(from, sender_addr);
                assert_eq!(pkt.len(), 1200);
                got.push(pkt[0]);
            });
        }
        let expected: Vec<u8> = (0..40).collect();
        assert_eq!(got, expected);

        // Timeout when no further datagrams arrive.
        let err = batch.recv(&receiver).expect_err("times out");
        assert!(matches!(
            err.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
    }

    #[test]
    fn recv_batch_supports_ipv6_when_available() {
        let Ok(receiver) = bind(SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), 0)) else {
            return;
        };
        receiver
            .set_read_timeout(Some(Duration::from_millis(200)))
            .expect("timeout");
        let sender =
            bind(SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), 0)).expect("sender");
        let sender_addr = sender.local_addr().expect("sender addr");
        let to = receiver.local_addr().expect("receiver addr");
        sender.send_to(b"hello-v6", to).expect("sent");
        let mut batch = RecvBatch::new(8);
        let n = batch.recv(&receiver).expect("received");
        assert_eq!(n, 1);
        let mut seen = None;
        batch.for_each(|pkt, from| seen = Some((pkt.to_vec(), from)));
        assert_eq!(seen, Some((b"hello-v6".to_vec(), sender_addr)));
    }

    #[test]
    fn send_batch_delivers_single_and_multi_chunk_bursts() {
        let receiver = bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).expect("receiver");
        receiver
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("timeout");
        let sender = bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)).expect("sender");
        let to = receiver.local_addr().expect("receiver addr");

        let mut buf = Vec::new();
        let mut ranges = Vec::new();
        // 80 packets exercises > SEND_BATCH_SIZE (64) multi-chunk sendmmsg.
        for i in 0..80u8 {
            let start = buf.len();
            buf.extend_from_slice(&[i; 1200]);
            ranges.push((start, buf.len()));
        }
        send_batch(&sender, to, &buf, &ranges).expect("batch sent");

        let mut recv = RecvBatch::new(64);
        let mut got = Vec::new();
        while got.len() < 80 {
            let n = recv.recv(&receiver).expect("received");
            assert!(n >= 1);
            recv.for_each(|pkt, _| {
                assert_eq!(pkt.len(), 1200);
                got.push(pkt[0]);
            });
        }
        let expected: Vec<u8> = (0..80).collect();
        assert_eq!(got, expected);

        // Single-packet fast path and empty batch.
        send_batch(&sender, to, &buf, &[]).expect("empty batch");
        send_batch(&sender, to, &buf, &ranges[..1]).expect("single batch");
        assert_eq!(recv.recv(&receiver).expect("received single"), 1);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn send_chunk_skips_failed_message_and_reports_first_error() {
        let mut calls = Vec::new();
        let result = super::batch::send_chunk(5, |sent| {
            calls.push(sent);
            match sent {
                1 => Err(io::Error::from_raw_os_error(105)),
                3 => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                _ => Ok(1),
            }
        });
        assert_eq!(calls, [0, 1, 2, 3, 4]);
        assert_eq!(result.expect_err("first error").raw_os_error(), Some(105));
    }

    /// Every record a client sends in one input datagram, at their largest.
    fn fullest_input() -> Vec<InputRecord> {
        let mut records = vec![
            InputRecord::HeadPose(HeadPose {
                time: 0,
                flags: PoseFlags::all(),
                pose: Pose::default(),
                velocity: Velocity::default(),
            }),
            InputRecord::EyeGaze(EyeGaze {
                time: 0,
                flags: PoseFlags::all(),
                direction: [0.0, 0.0, -1.0],
            }),
        ];
        for hand in [Hand::Left, Hand::Right] {
            records.extend([
                InputRecord::ControllerPose(ControllerPose {
                    time: 0,
                    hand,
                    flags: PoseFlags::all(),
                    grip: Pose::default(),
                    aim: Pose::default(),
                    velocity: Velocity::default(),
                }),
                InputRecord::ControllerInput(ControllerInput {
                    time: 0,
                    hand,
                    buttons: Buttons::all(),
                    trigger: 0.0,
                    squeeze: 0.0,
                    thumbstick: [0.0; 2],
                }),
                InputRecord::HandJoints(HandJoints {
                    time: 0,
                    hand,
                    flags: HandJointFlags::ACTIVE,
                    joints: [HandJoint::default(); HAND_JOINT_COUNT],
                }),
            ]);
        }
        records
    }

    #[test]
    fn the_fullest_input_datagram_fits_a_shard_payload() {
        let receiver = bind("127.0.0.1:0".parse().expect("an address")).expect("socket binds");
        let sender = bind("127.0.0.1:0".parse().expect("an address")).expect("socket binds");
        let sealer = DatagramSealer::new(Direction::ClientToServer, &Zeroizing::new([1; 32]));
        let records = fullest_input();
        send_message(
            &sender,
            receiver.local_addr().expect("bound"),
            &sealer,
            StreamId::INPUT,
            |body| records.iter().try_for_each(|record| record.encode(body)),
        )
        .expect("datagram sent");
        let mut buf = [0; MAX_SHARD_PAYLOAD + 1];
        let (len, _) = receiver.recv_from(&mut buf).expect("datagram received");
        // Header 11, records 1152, tag 16.
        assert_eq!(len, 1179);
        assert!(len <= MAX_SHARD_PAYLOAD);
    }
}
