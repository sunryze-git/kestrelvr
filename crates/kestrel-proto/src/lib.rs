//! KestrelVR wire protocol v0, as specified in `docs/protocol.md`: types and
//! their encoding, without I/O.
//!
//! Encoders append to a caller-owned `Vec<u8>`, so a reused buffer does not
//! allocate. Datagram and frame decoders borrow payloads from the input.

pub mod clock;
mod codec;
pub mod control;
pub mod datagram;
mod error;
pub mod feedback;
pub mod frame;
pub mod input;
mod types;

pub use error::{DecodeError, EncodeError};
pub use types::{Fov, Hand, Pose, PoseFlags, Velocity, ViewSize};

/// Peers with different major versions refuse to connect.
pub const PROTOCOL_MAJOR: u16 = 0;
/// Peers with the same major version use the lower minor version's features.
pub const PROTOCOL_MINOR: u16 = 0;

/// TCP port the server listens on unless configured otherwise.
pub const DEFAULT_PORT: u16 = 9770;
