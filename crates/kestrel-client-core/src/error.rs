use std::io;

use kestrel_decode::DecodeError;
use kestrel_proto::control::CloseReason;
use kestrel_transport::CloseCause;

use crate::sink::SinkError;

/// Why the client stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("cannot start the connection: {0}")]
    Transport(#[from] kestrel_transport::Error),
    #[error("cannot start a decoder thread: {0}")]
    Thread(#[from] io::Error),
    #[error("the {eye:?} eye decoder failed: {source}")]
    Decoder {
        eye: kestrel_transport::Eye,
        source: DecodeError,
    },
    #[error("cannot present: {0}")]
    Sink(SinkError),
    #[error("the session ended: {}", describe(.0))]
    Closed(CloseCause),
}

/// A one-line explanation of `cause` for logs and the user.
fn describe(cause: &CloseCause) -> String {
    match cause {
        CloseCause::Peer { reason, detail } if *reason == CloseReason::AUTH_FAILED => format!(
            "the PC refused this client's key ({}); pair again",
            detail.as_deref().unwrap_or("no detail")
        ),
        CloseCause::Peer { reason, detail } => match detail {
            Some(detail) => format!("the server closed it ({detail})"),
            None => format!("the server closed it with reason {}", reason.0),
        },
        CloseCause::VersionMismatch { local, peer } => format!(
            "the server speaks protocol {}.{} and this client {}.{}; update the side with the \
             older major version",
            peer.major, peer.minor, local.major, local.minor
        ),
        CloseCause::LinkLost => "the server could not be reached".to_owned(),
        CloseCause::UdpBlocked { port } => {
            format!("UDP port {port} is blocked, most likely by the PC's firewall; allow it there")
        }
        CloseCause::Replaced => "another headset took over the session".to_owned(),
        CloseCause::PairingFailed(detail) => format!("pairing failed: {detail}"),
        CloseCause::AuthFailed => {
            "the PC did not prove it holds the key this client paired with; pair again".to_owned()
        }
        CloseCause::KeyStore(error) => format!("cannot store the PC's key: {error}"),
    }
}
