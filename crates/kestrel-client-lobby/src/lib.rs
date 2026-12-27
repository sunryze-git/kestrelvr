//! The headset lobby ([docs/lobby.md]): the screens the client shows
//! before and around a stream. It lists the PCs on the network, pairs,
//! connects, holds the stream settings and, during a stream, opens a menu
//! with the left menu button.
//!
//! [`Lobby`] is the state: what the user chose and where the connection
//! stands. It does no I/O; the application carries out its [`Command`]s.
//! [`LobbyUi`] runs egui over it with controller input and hands back the
//! panel's tessellated image when it changed. [`kestrel_client_xr::panel`]
//! shows it as a quad layer. The [`driver`] runs the lobby in the headset
//! and carries out its commands.
//!
//! [docs/lobby.md]: ../../../docs/lobby.md

pub mod address;
pub mod driver;
mod fonts;
// An Android session needs the app's activity, which a test does not have.
#[cfg(all(test, not(target_os = "android")))]
mod headset;
mod input;
mod kit;
mod meter;
mod model;
mod pc;
mod prefs;
#[cfg(test)]
mod raster;
#[cfg(test)]
mod scenes;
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
