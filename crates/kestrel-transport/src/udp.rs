//! The datagram socket (protocol.md section 5).

use std::io;
use std::net::{SocketAddr, UdpSocket};

use kestrel_proto::EncodeError;
use kestrel_proto::datagram::{AudioHeader, PacketHeader, StreamId, TAG_LEN};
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
    let mut datagram = Vec::with_capacity(usize::from(AudioHeader::LEN) + opus.len() + TAG_LEN);
    AudioHeader {
        stream,
        counter: reserved.counter,
        sequence,
        timestamp,
    }
    .encode(&mut datagram);
    datagram.extend_from_slice(opus);
    reserved.seal(&mut datagram, usize::from(AudioHeader::LEN));
    socket.send_to(&datagram, to)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use kestrel_proto::input::{
        Buttons, ControllerInput, ControllerPose, EyeGaze, HAND_JOINT_COUNT, HandJoint,
        HandJointFlags, HandJoints, HeadPose, InputRecord,
    };
    use kestrel_proto::{Hand, Pose, PoseFlags, Velocity};
    use zeroize::Zeroizing;

    use super::*;
    use crate::MAX_SHARD_PAYLOAD;
    use crate::seal::Direction;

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
        let sealer = DatagramSealer::new(Direction::ClientToServer, Zeroizing::new([1; 32]));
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
