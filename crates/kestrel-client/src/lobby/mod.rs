//! The headset lobby ([docs/lobby.md]): the screens the client shows
//! before and around a stream. It lists the PCs on the network, pairs,
//! connects, holds the stream settings and, during a stream, opens a menu
//! with the left menu button.
//!
//! [`Lobby`] is the state: what the user chose and where the connection
//! stands. It does no I/O; the application carries out its [`Command`]s.
//! [`LobbyUi`] runs egui over it with controller input and hands back the
//! panel's tessellated image when it changed, which the OpenXR panel
//! ([`xr::panel`](crate::xr::panel)) shows as a quad layer. With the
//! `openxr` feature, `driver` runs both in the headset and carries out the
//! commands.
//!
//! [docs/lobby.md]: ../../../../docs/lobby.md

pub mod address;
#[cfg(feature = "openxr")]
pub mod driver;
mod fonts;
mod input;
mod kit;
#[cfg(feature = "openxr")]
mod meter;
mod model;
mod pc;
mod prefs;
#[cfg(test)]
pub(crate) mod raster;
#[cfg(test)]
pub(crate) mod scenes;
mod screens;
mod ui;

pub use fonts::{DEFAULT_FONT_DIR, FONT_DIR_VAR, FontError, Fonts};
pub use input::{ControllerState, HandInput, PointerRouter, QuadPlacement, Routed, ray_quad};
pub use model::{
    Command, Connection, Failure, HeadsetInfo, Lobby, PAIRING_TIME, Page, Retry, Screen,
    StreamStats, TenBit,
};
pub use pc::{Link, Pc};
pub use prefs::Prefs;
pub use ui::{Drawn, LobbyUi, UiFrame};
