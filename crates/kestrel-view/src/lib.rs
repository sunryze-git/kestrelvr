//! The VR View's PipeWire video node, `kestrelvr.view`
//! ([docs/view.md](../../../docs/view.md)).
//!
//! The session runs a [`Publisher`]: a `Video/Source` node that offers
//! `BGRx` frames and sends one only while a consumer streams from it. The
//! dashboard and the `kestrel` CLI run a [`Viewer`], which links to the node
//! and hands each frame to a callback. Other PipeWire clients can record the
//! node too.
//!
//! Frames are `BGRx`: 4 bytes per pixel in the order B, G, R, X with X = 255,
//! sRGB-encoded, rows `width * 4` bytes apart.

mod format;
mod publisher;
mod thread;
mod viewer;

pub use publisher::{Publisher, PublisherConfig, Request};
pub use viewer::{Viewer, ViewerEvent};

/// The node's `node.name`, for `pw-link` and `target-object`.
pub const NODE_NAME: &str = "kestrelvr.view";

/// What PipeWire shows for the node.
pub const NODE_DESCRIPTION: &str = "KestrelVR view";

/// The size the node proposes when the consumer does not ask for one.
pub const DEFAULT_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};

/// The smallest size the node offers.
const MIN_SIZE: Size = Size {
    width: 16,
    height: 16,
};

/// A frame size in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Size {
    /// Bytes from one row to the next: 4 per pixel.
    #[must_use]
    pub const fn stride(self) -> u32 {
        self.width * 4
    }

    /// Bytes of a frame of this size.
    #[must_use]
    pub const fn bytes(self) -> usize {
        self.stride() as usize * self.height as usize
    }

    /// This size, no wider and no taller than `max`, and no smaller than
    /// [`MIN_SIZE`].
    #[must_use]
    pub(crate) fn clamp(self, max: Self) -> Self {
        Self {
            width: self.width.min(max.width).max(MIN_SIZE.width),
            height: self.height.min(max.height).max(MIN_SIZE.height),
        }
    }
}

/// One `BGRx` frame.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Its size.
    pub size: Size,
    /// `size.bytes()` bytes of pixels, rows `size.stride()` bytes apart, top
    /// row first.
    pub data: Vec<u8>,
}

/// Why the VR View's node or a viewer of it could not start.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// PipeWire refused the connection or the stream.
    #[error(
        "PipeWire failed: {0}; check that PipeWire runs for this user \
         (`systemctl --user status pipewire`)"
    )]
    PipeWire(String),
    /// The thread that runs the PipeWire loop did not start.
    #[error("cannot start the VR View's PipeWire thread: {0}")]
    Thread(#[source] std::io::Error),
    /// A publisher was given fewer than two slots.
    #[error("the VR View needs at least 2 frame slots, got {0}")]
    TooFewSlots(usize),
}

impl From<pipewire::Error> for Error {
    fn from(error: pipewire::Error) -> Self {
        Self::PipeWire(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_counts_four_bytes_per_pixel() {
        let size = Size {
            width: 1920,
            height: 1080,
        };
        assert_eq!(size.stride(), 7680);
        assert_eq!(size.bytes(), 7680 * 1080);
    }

    #[test]
    fn a_size_clamps_to_the_maximum_and_the_minimum() {
        let max = Size {
            width: 1440,
            height: 1600,
        };
        assert_eq!(
            DEFAULT_SIZE.clamp(max),
            Size {
                width: 1440,
                height: 1080
            }
        );
        assert_eq!(
            Size {
                width: 4,
                height: 2000
            }
            .clamp(max),
            Size {
                width: 16,
                height: 1600
            }
        );
    }
}
