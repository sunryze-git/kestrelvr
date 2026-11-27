//! KestrelVR wire protocol 1.12, as specified in `docs/protocol.md`: types
//! and their encoding, without I/O. Encryption is up to the caller:
//! [`control::Sealed`] carries an encrypted inner message, and datagram
//! bodies are encrypted after their header.
//!
//! Encoders append to a caller-owned `Vec<u8>`, so a reused buffer does not
//! allocate. Frame payload decoders borrow from the input.

pub mod clock;
mod codec;
pub mod control;
pub mod datagram;
pub mod discovery;
mod error;
pub mod feedback;
pub mod frame;
pub mod input;
mod types;

pub use error::{DecodeError, EncodeError};
pub use types::{Fov, Hand, Pose, PoseFlags, Velocity, ViewSize};

/// Peers with different major versions refuse to connect.
pub const PROTOCOL_MAJOR: u16 = 1;
/// Peers with the same major version use the lower minor version's features.
pub const PROTOCOL_MINOR: u16 = 12;

/// TCP port the server listens on unless configured otherwise.
pub const DEFAULT_PORT: u16 = 9770;
