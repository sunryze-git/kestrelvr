//! What the lobby shows and what it asks the application to do. The model
//! does no I/O besides reading the key store: the application feeds it the
//! PCs found on the network and the connection's state, and carries out its
//! [`Command`]s.

use std::mem;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use kestrel_client_core::State;
use kestrel_client_core::discovery::{DiscoveredServer, MAX_SERVERS};
use kestrel_client_core::display::EyeBase;
use kestrel_client_core::settings::{DEFAULT_FOVEATION, Setting, headset_defaults};
use kestrel_proto::control::{
    Apps, CloseReason, Codec, CodecSet, ProtocolVersion, Settings, Thousandths, TrackingSet,
};
use kestrel_proto::feedback;
use kestrel_proto::{PROTOCOL_MAJOR, PROTOCOL_MINOR, ViewSize};
use kestrel_transport::keys::PairedServer;
use kestrel_transport::{ClientKeys, CloseCause, Pair, SessionInfo};

use super::address::{AddressForm, Field, Key};
use super::pc::Pc;
use super::prefs::{AUDIO_BUFFER_MS, Performance, Prefs};

/// How long a pairing code stays valid on the PC (protocol.md section 9.3).
pub const PAIRING_TIME: Duration = Duration::from_secs(120);

/// The network interface of the link `prefs` hold for `pc`.
fn chosen_link<'a>(prefs: &'a Prefs, pc: &Pc) -> Option<&'a str> {
    let links = &prefs.links;
    links.get(&pc.fingerprint?.to_string()).map(String::as_str)
}

/// The paired PCs in the key store, or none if it cannot be read.
fn paired(keys: &ClientKeys) -> Vec<PairedServer> {
    keys.servers().unwrap_or_else(|error| {
        tracing::warn!("cannot read the paired PCs: {error}");
        Vec::new()
    })
}

/// What the lobby asks the application to do.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Connect to `pc`, pairing first as `pair` says. The application reports
    /// the connection's state with [`Lobby::client_state`].
    Connect { pc: Pc, pair: Pair },
    /// Drop the connection.
    Disconnect,
    /// Ask the PC for these settings during the stream.
    RequestSettings(Settings),
    /// Switch the headset's display to this refresh rate, in millihertz.
    SetRefreshRate(u32),
    /// Save the stream settings for the next connection.
    SaveChoices(Settings),
    /// Save the lobby's own choices.
    SavePrefs(Prefs),
    /// Ask the PC to start the app with this id.
    StartApp(String),
}

/// What the headset offers, for the settings pages.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is a separate capability of the headset"
)]
pub struct HeadsetInfo {
    /// The eye size that is 100%: the panel's native size, or the
    /// runtime's recommended size.
    pub eye_base: EyeBase,
    /// Display refresh rates the runtime offers, in millihertz; empty where
    /// it does not say.
    pub refresh_rates_millihertz: Vec<u32>,
    /// The OpenXR runtime's name, `XrInstanceProperties::runtimeName`.
    pub runtime_name: String,
    /// Codecs this client decodes.
    pub codecs: CodecSet,
    /// Whether the runtime can show the room behind the panel.
    pub passthrough: bool,
    /// Whether the runtime takes a performance level
    /// (`XR_EXT_performance_settings`).
    pub performance_levels: bool,
    /// Whether the runtime tracks the eyes (`XR_EXT_eye_gaze_interaction`).
    pub eye_tracking: bool,
    /// Whether 10-bit video failed on this headset during this run, after
    /// which `codecs` offers 8-bit only.
    pub ten_bit_failed: bool,
}

/// Whether the foveation band can follow the eyes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EyeTracking {
    /// The runtime does not track this headset's eyes.
    Unavailable,
    /// The headset tracks the eyes, and no stream runs.
    Available,
    /// The stream's PC takes the gaze.
    On,
    /// The stream's PC, named here, is older than protocol 1.7.
    NeedsNewerPc(String),
}

/// Why a connection failed, for the error screens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The PC did not answer within the reconnect window.
    NotAnswering,
    /// The PC has no key for this headset.
    Refused,
    Other {
        title: String,
        body: String,
        retry: Option<Retry>,
    },
}

/// What the error screen's button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    Connect,
    Pair,
}

/// Where the connection stands.
#[derive(Debug, Clone, PartialEq)]
pub enum Connection {
    Idle,
    Connecting {
        pc: Pc,
    },
    Pairing {
        pc: Pc,
        digits: [u8; 6],
        expires: Instant,
    },
    Streaming {
        pc: Pc,
        info: Box<SessionInfo>,
    },
    Reconnecting {
        pc: Pc,
        info: Box<SessionInfo>,
    },
    Failed {
        pc: Pc,
        failure: Failure,
    },
}

/// A page the user moves between. In a stream the menu is the first page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Pcs,
    AddManually,
    Settings,
    Advanced,
    /// The foveation band's size and fixed center, shown in the stream.
    Calibration,
    Menu,
    /// The apps the PC can start, shown in the stream.
    Apps,
}

/// What the panel shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Pcs,
    AddManually,
    Pairing,
    Connecting,
    Failed,
    Settings,
    Advanced,
    Calibration,
    Menu,
    /// The apps the PC can start: from the menu, or by itself while no
    /// app runs.
    Apps,
    /// The stream plays without the panel.
    Hidden,
}

/// The protocol minor version from which the PC follows the headset's
/// display rate (protocol.md section 4.9).
const DISPLAY_RATE_MINOR: u16 = 5;

/// Measured over the last second of the stream, for the in-stream menu.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StreamStats {
    /// Median of the presented frames' latency.
    pub latency: Option<Duration>,
}

/// The value the settings pages show for a setting nobody chose yet:
/// `kestrel-session`'s defaults.
pub mod defaults {
    use kestrel_proto::control::{BitrateMode, GazeOffset, Settings, Thousandths};
    use kestrel_proto::feedback;

    /// The bitrate of a stream that starts at `refresh_millihertz`, or at
    /// 90 Hz: two thirds of a megabit per frame.
    #[must_use]
    pub fn bitrate_bps(refresh_millihertz: Option<u32>) -> u64 {
        let frame_rate = feedback::frame_rate(refresh_millihertz.unwrap_or(90_000));
        u64::from(frame_rate) * 2_000_000 / 3
    }

    pub const BITRATE_MODE: BitrateMode = BitrateMode::Adaptive;
    pub const MIN_BITRATE_BPS: u64 = 10_000_000;
    pub const PACING: Thousandths = Thousandths(250);
    pub const MIN_PARITY: Thousandths = Thousandths(100);
    pub const MAX_PARITY: Thousandths = Thousandths(100);

    /// The foveation band's size and fixed gaze.
    #[must_use]
    pub fn foveation_region() -> Settings {
        Settings {
            fovea: Some(Thousandths(kestrel_foveation::DEFAULT_FOVEA)),
            fixed_gaze: Some(GazeOffset::default()),
            ..Settings::default()
        }
    }
}

/// Bitrate steps and bounds, per eye.
pub const BITRATE_STEP_BPS: u64 = 10_000_000;
pub const BITRATES_BPS: std::ops::RangeInclusive<u64> = 10_000_000..=200_000_000;
pub const MIN_BITRATE_STEP_BPS: u64 = 5_000_000;
pub const MIN_BITRATES_BPS: std::ops::RangeInclusive<u64> = 5_000_000..=100_000_000;
/// Pacing and parity move in steps of 5%.
pub const SHARE_STEP: u16 = 50;
pub const AUDIO_BUFFER_STEP_MS: u16 = 10;

/// Eye sizes offered, in percent of the base, and the step between them.
pub const EYE_PERCENTS: std::ops::RangeInclusive<u16> = 50..=200;
pub const EYE_PERCENT_STEP: u16 = 5;

/// The foveation band moves by 1% of the eye to each side, so 2% of the
/// view's width and height.
pub const FOVEA_STEP: u16 = 10;
/// The fixed gaze moves in steps of one degree.
pub const GAZE_STEP_DECIDEGREES: i16 = 10;

/// The protocol minor version from which the PC takes the gaze.
const EYE_GAZE_MINOR: u16 = 7;

/// The bit depth the next stream asks the PC for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenBit {
    On,
    Off,
}

/// An axis of the fixed gaze.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GazeAxis {
    Up,
    Right,
}

/// Eye sizes are multiples of the smallest H.265 coding block.
const EYE_ALIGNMENT: u32 = 8;

/// The eye size at `percent` of `base`: each side scaled and rounded to
/// the nearest multiple of 8 pixels.
#[must_use]
pub fn eye_size_at(base: ViewSize, percent: u16) -> ViewSize {
    let side = |value: u16| {
        let scaled = u32::from(value) * u32::from(percent);
        let blocks = (scaled + 50 * EYE_ALIGNMENT) / (100 * EYE_ALIGNMENT);
        u16::try_from(blocks.max(1) * EYE_ALIGNMENT).unwrap_or(u16::MAX)
    };
    ViewSize {
        width: side(base.width),
        height: side(base.height),
    }
}

/// The share of `base` that `size` is, to the nearest step within
/// [`EYE_PERCENTS`].
#[must_use]
pub fn eye_percent(base: ViewSize, size: ViewSize) -> u16 {
    if base.width == 0 {
        return 100;
    }
    let step = u32::from(EYE_PERCENT_STEP);
    let base_width = u32::from(base.width);
    let steps = (u32::from(size.width) * 100 / step + base_width / 2) / base_width;
    let percent = u16::try_from(steps * step).unwrap_or(u16::MAX);
    percent.clamp(*EYE_PERCENTS.start(), *EYE_PERCENTS.end())
}

/// The PC streamed from last, for the settings pages.
#[derive(Debug, Clone)]
struct LastSession {
    name: String,
    version: ProtocolVersion,
    codecs: CodecSet,
    /// The eye size the headset asked for.
    asked: ViewSize,
    /// The eye size the PC streamed.
    streamed: Option<ViewSize>,
}

/// The lobby's state.
#[derive(Debug)]
pub struct Lobby {
    connection: Connection,
    page: Page,
    menu_open: bool,
    pcs: Vec<Pc>,
    search_error: Option<String>,
    form: AddressForm,
    choices: Settings,
    prefs: Prefs,
    headset: HeadsetInfo,
    /// The display refresh rate the render loop measured last, in
    /// millihertz.
    display_millihertz: Option<u32>,
    /// The runtime's own menu has the controllers.
    runtime_has_controllers: bool,
    keys: ClientKeys,
    last_session: Option<LastSession>,
    stats: StreamStats,
    /// What the streaming PC last said about its apps.
    apps: Option<Apps>,
    commands: Vec<Command>,
    changed: bool,
}

impl Lobby {
    /// A lobby on `headset` with the saved `choices` and `prefs`. If the
    /// runtime offers the chosen refresh rate, the first command switches
    /// the display to it. A chosen eye size equal to the base is cleared, so
    /// the eye size follows the base.
    #[must_use]
    pub fn new(
        keys: ClientKeys,
        headset: HeadsetInfo,
        mut choices: Settings,
        prefs: Prefs,
    ) -> Self {
        if choices.view_size == Some(headset.eye_base.size) {
            choices.view_size = None;
        }
        let commands = choices
            .refresh_millihertz
            .filter(|rate| switchable_rates(&headset).contains(rate))
            .map(Command::SetRefreshRate)
            .into_iter()
            .collect();
        Self {
            connection: Connection::Idle,
            page: Page::Pcs,
            menu_open: false,
            pcs: Vec::new(),
            search_error: None,
            form: prefs
                .manual_address
                .map_or_else(AddressForm::default, AddressForm::with),
            choices,
            prefs,
            headset,
            display_millihertz: None,
            runtime_has_controllers: false,
            keys,
            last_session: None,
            stats: StreamStats::default(),
            apps: None,
            commands,
            changed: true,
        }
    }

    /// What the panel shows.
    #[must_use]
    pub fn screen(&self) -> Screen {
        match &self.connection {
            Connection::Connecting { .. } | Connection::Reconnecting { .. } => Screen::Connecting,
            Connection::Pairing { .. } => Screen::Pairing,
            Connection::Failed { .. } => Screen::Failed,
            Connection::Streaming { .. } if !self.menu_open => {
                if self.apps.as_ref().is_some_and(|apps| apps.running == 0) {
                    Screen::Apps
                } else {
                    Screen::Hidden
                }
            }
            Connection::Idle | Connection::Streaming { .. } => match self.page {
                Page::Pcs => Screen::Pcs,
                Page::AddManually => Screen::AddManually,
                Page::Settings => Screen::Settings,
                Page::Advanced => Screen::Advanced,
                Page::Calibration => Screen::Calibration,
                Page::Menu => Screen::Menu,
                Page::Apps => Screen::Apps,
            },
        }
    }

    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.connection
    }

    #[must_use]
    pub fn pcs(&self) -> &[Pc] {
        &self.pcs
    }

    #[must_use]
    pub fn search_error(&self) -> Option<&str> {
        self.search_error.as_deref()
    }

    #[must_use]
    pub fn form(&self) -> &AddressForm {
        &self.form
    }

    #[must_use]
    pub fn prefs(&self) -> &Prefs {
        &self.prefs
    }

    #[must_use]
    pub fn choices(&self) -> &Settings {
        &self.choices
    }

    /// What a new connection asks for: the choices with the headset's
    /// defaults, with the 8-bit form of a 10-bit codec once 10-bit video
    /// failed on this headset.
    #[must_use]
    pub fn connection_settings(&self) -> Settings {
        let settings = headset_defaults(self.choices);
        if !self.headset.ten_bit_failed {
            return settings;
        }
        Settings {
            codec: settings.codec.map(|codec| match codec {
                Codec::H265TenBit => Codec::H265,
                Codec::Av1TenBit => Codec::Av1,
                other => other,
            }),
            ..settings
        }
    }

    #[must_use]
    pub fn headset(&self) -> &HeadsetInfo {
        &self.headset
    }

    #[must_use]
    pub fn stats(&self) -> StreamStats {
        self.stats
    }

    /// Whether a stream runs, with or without the menu over it.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        matches!(self.connection, Connection::Streaming { .. })
    }

    /// The commands since the last call.
    pub fn take_commands(&mut self) -> Vec<Command> {
        mem::take(&mut self.commands)
    }

    /// Whether anything shown changed since the last call.
    pub fn take_changed(&mut self) -> bool {
        mem::replace(&mut self.changed, false)
    }

    // The network and the connection.

    /// Adds PCs that advertised themselves, or updates them. The list keeps
    /// at most [`MAX_SERVERS`], so a host that floods the network with
    /// advertisements cannot grow it without bound.
    pub fn pcs_found(&mut self, servers: &[DiscoveredServer]) {
        let paired = paired(&self.keys);
        for server in servers {
            let Some(mut pc) = Pc::discovered(server) else {
                continue;
            };
            pc.find_key(&paired);
            let known = self
                .pcs
                .iter_mut()
                .find(|known| known.instance == pc.instance);
            if let Some(known) = &known {
                pc.keep_measurements(known);
            }
            pc.choose(chosen_link(&self.prefs, &pc));
            if let Some(known) = known {
                *known = pc;
            } else if self.pcs.len() < MAX_SERVERS {
                self.pcs.push(pc);
            }
        }
        // Paired PCs first, PCs that cannot connect last.
        self.pcs
            .sort_by_key(|pc| (!pc.is_compatible(), !pc.is_paired(), pc.name.to_lowercase()));
        self.changed = true;
    }

    /// The addresses whose response time the list shows now.
    #[must_use]
    pub fn addresses_to_measure(&self) -> Vec<SocketAddr> {
        if self.screen() != Screen::Pcs || self.is_streaming() {
            return Vec::new();
        }
        self.pcs.iter().flat_map(Pc::addresses_to_measure).collect()
    }

    /// `address` answered after `response`, or did not answer.
    pub fn link_measured(&mut self, address: SocketAddr, response: Option<Duration>) {
        for pc in &mut self.pcs {
            pc.measured(address, response);
            pc.choose(chosen_link(&self.prefs, pc));
        }
        self.changed = true;
    }

    /// The network interface of the link the user chose for `pc`, or `None`
    /// for the fastest.
    #[must_use]
    pub fn chosen_link(&self, pc: &Pc) -> Option<&str> {
        chosen_link(&self.prefs, pc)
    }

    /// Connects to the listed PC at `index` through network interface
    /// `interface` from now on, or on the fastest link.
    pub fn choose_link(&mut self, index: usize, interface: Option<&str>) {
        let Some(pc) = self.pcs.get_mut(index) else {
            return;
        };
        let Some(fingerprint) = pc.fingerprint else {
            return;
        };
        let fingerprint = fingerprint.to_string();
        match interface {
            Some(interface) => {
                self.prefs.links.insert(fingerprint, interface.to_owned());
            }
            None => {
                self.prefs.links.remove(&fingerprint);
            }
        }
        pc.choose(interface);
        self.commands.push(Command::SavePrefs(self.prefs.clone()));
        self.changed = true;
    }

    /// Removes a PC that withdrew its advertisement.
    pub fn pc_lost(&mut self, instance: &str) {
        self.pcs
            .retain(|pc| pc.instance.as_deref() != Some(instance));
        self.changed = true;
    }

    /// Searching the network failed; the list says why.
    pub fn search_failed(&mut self, error: String) {
        self.search_error = Some(error);
        self.changed = true;
    }

    /// Follows the connection's state, as [`Client::state`](kestrel_client_core::Client::state)
    /// reports it, at `now`.
    pub fn client_state(&mut self, state: &State, now: Instant) {
        let connection = mem::replace(&mut self.connection, Connection::Idle);
        let (next, changed) = match (connection, state) {
            (Connection::Pairing { pc, .. }, State::Connecting) => {
                (Connection::Connecting { pc }, true)
            }
            (Connection::Connecting { pc, .. }, State::Pairing(code)) => (
                Connection::Pairing {
                    pc,
                    digits: digits(code),
                    expires: now + PAIRING_TIME,
                },
                true,
            ),
            (
                Connection::Pairing {
                    pc,
                    digits: shown,
                    expires,
                },
                State::Pairing(code),
            ) => {
                let new = digits(code);
                let expires = if new == shown {
                    expires
                } else {
                    now + PAIRING_TIME
                };
                (
                    Connection::Pairing {
                        pc,
                        digits: new,
                        expires,
                    },
                    new != shown,
                )
            }
            (
                Connection::Connecting { pc, .. } | Connection::Pairing { pc, .. },
                State::Streaming(info),
            ) => {
                self.stream_started(&pc, info);
                (
                    Connection::Streaming {
                        pc,
                        info: Box::new(info.clone()),
                    },
                    true,
                )
            }
            (
                Connection::Reconnecting { pc, info: shown }
                | Connection::Streaming { pc, info: shown },
                State::Streaming(info),
            ) => {
                let changed = *shown != *info;
                (
                    Connection::Streaming {
                        pc,
                        info: Box::new(info.clone()),
                    },
                    changed,
                )
            }
            (Connection::Streaming { pc, info }, State::Reconnecting) => {
                (Connection::Reconnecting { pc, info }, true)
            }
            (Connection::Streaming { pc, .. }, State::Closed(cause)) if is_normal_end(cause) => {
                self.page = Page::Pcs;
                self.menu_open = false;
                tracing::info!("the stream from {} ended", pc.name);
                (Connection::Idle, true)
            }
            (
                Connection::Connecting { pc, .. }
                | Connection::Pairing { pc, .. }
                | Connection::Reconnecting { pc, .. }
                | Connection::Streaming { pc, .. },
                State::Closed(cause),
            ) => {
                let failure = failure(&pc.name, cause);
                self.page = Page::Pcs;
                self.menu_open = false;
                (Connection::Failed { pc, failure }, true)
            }
            (connection, _) => (connection, false),
        };
        self.connection = next;
        if !matches!(
            self.connection,
            Connection::Streaming { .. } | Connection::Reconnecting { .. }
        ) {
            self.apps = None;
        }
        if changed {
            self.changed = true;
        }
    }

    /// Follows what the streaming PC says about its apps. Once another app
    /// connects, the menu closes if it showed the apps, so the app shows.
    pub fn apps_changed(&mut self, apps: Option<&Apps>) {
        if self.apps.as_ref() == apps {
            return;
        }
        let running = |apps: Option<&Apps>| apps.map_or(0, |apps| apps.running);
        if running(apps) > running(self.apps.as_ref()) && self.menu_open && self.page == Page::Apps
        {
            self.menu_open = false;
        }
        self.apps = apps.cloned();
        self.changed = true;
    }

    /// What the streaming PC last said about its apps, from a PC of
    /// protocol 1.12 or later.
    #[must_use]
    pub fn apps(&self) -> Option<&Apps> {
        self.apps.as_ref()
    }

    /// Start on the apps page.
    pub fn start_app(&mut self, id: &str) {
        self.commands.push(Command::StartApp(id.to_owned()));
        self.changed = true;
    }

    fn stream_started(&mut self, pc: &Pc, info: &SessionInfo) {
        self.page = Page::Menu;
        self.menu_open = false;
        self.last_session = Some(LastSession {
            name: pc.name.clone(),
            version: info.server_version,
            codecs: info.capabilities.codecs,
            asked: self.eye_size(),
            streamed: info.settings.view_size,
        });
        self.refresh_paired();
    }

    /// The connection could not start, or the stream stopped for a reason
    /// other than the session ending, such as a decoder failure.
    pub fn connection_failed(&mut self, error: &str) {
        let pc = match mem::replace(&mut self.connection, Connection::Idle) {
            Connection::Connecting { pc, .. }
            | Connection::Pairing { pc, .. }
            | Connection::Reconnecting { pc, .. }
            | Connection::Streaming { pc, .. }
            | Connection::Failed { pc, .. } => pc,
            Connection::Idle => return,
        };
        self.page = Page::Pcs;
        self.menu_open = false;
        self.apps = None;
        self.connection = Connection::Failed {
            failure: Failure::Other {
                title: format!("Cannot stream from {}", pc.name),
                body: sentence(error),
                retry: Some(Retry::Connect),
            },
            pc,
        };
        self.changed = true;
    }

    /// The display period of the render loop's latest frame.
    pub fn display_period(&mut self, period_ns: i64) {
        let Some(rate) = feedback::refresh_millihertz(period_ns) else {
            return;
        };
        if self
            .display_millihertz
            .is_none_or(|shown| !feedback::same_refresh_rate(shown, rate))
        {
            self.display_millihertz = Some(rate);
            self.changed = true;
        }
    }

    /// The rate the headset's display refreshes at, in millihertz: as the
    /// render loop measured it, or else the only rate the runtime offers.
    #[must_use]
    pub fn display_refresh_millihertz(&self) -> Option<u32> {
        self.display_millihertz
            .or(match self.headset.refresh_rates_millihertz.as_slice() {
                [only] => Some(*only),
                _ => None,
            })
    }

    /// Whether the runtime's own menu has the controllers, so that the
    /// panel takes no input: the session is visible without input focus.
    pub fn set_runtime_has_controllers(&mut self, held: bool) {
        if self.runtime_has_controllers != held {
            self.runtime_has_controllers = held;
            self.changed = true;
        }
    }

    #[must_use]
    pub fn runtime_has_controllers(&self) -> bool {
        self.runtime_has_controllers
    }

    /// 10-bit video failed on this headset: it offers 8-bit only for the
    /// rest of the run.
    pub fn ten_bit_failed(&mut self) {
        if !self.headset.ten_bit_failed {
            self.headset
                .codecs
                .remove(CodecSet::H265_10BIT | CodecSet::AV1_10BIT);
            self.headset.ten_bit_failed = true;
            self.changed = true;
        }
    }

    /// New measurements for the in-stream menu.
    pub fn stream_stats(&mut self, stats: StreamStats) {
        if self.stats != stats {
            self.stats = stats;
            self.changed = self.menu_open;
        }
    }

    // What the user does.

    /// The left menu button: opens or closes the in-stream menu.
    pub fn menu_button(&mut self) {
        if self.is_streaming() {
            self.menu_open = !self.menu_open;
            self.page = Page::Menu;
            self.changed = true;
        }
    }

    /// Closes the in-stream menu.
    pub fn resume(&mut self) {
        self.menu_open = false;
        self.changed = true;
    }

    pub fn show_page(&mut self, page: Page) {
        self.page = page;
        self.changed = true;
    }

    /// The header's back button.
    pub fn back(&mut self) {
        match (self.screen(), self.is_streaming()) {
            (Screen::Advanced, _) => self.page = Page::Settings,
            (Screen::Calibration, _) => self.page = Page::Advanced,
            (Screen::Settings, true) => self.page = Page::Menu,
            (Screen::Apps, _) => {
                self.menu_open = true;
                self.page = Page::Menu;
            }
            (Screen::AddManually, _) => self.page = Page::Pcs,
            (Screen::Pairing | Screen::Connecting | Screen::Failed, _) => self.cancel(),
            _ => {}
        }
        self.changed = true;
    }

    /// Connects to the listed PC at `index` on its chosen or fastest link,
    /// pairing first if it is not paired.
    pub fn connect(&mut self, index: usize) {
        if let Some(pc) = self.pcs.get(index).cloned()
            && pc.is_compatible()
        {
            let pair = pc.pair();
            self.start(pc, pair);
        }
    }

    fn start(&mut self, pc: Pc, pair: Pair) {
        self.commands.push(Command::Connect {
            pc: pc.clone(),
            pair,
        });
        self.connection = Connection::Connecting { pc };
        self.changed = true;
    }

    /// Cancel on the connecting and pairing screens, and Disconnect in the
    /// in-stream menu.
    pub fn cancel(&mut self) {
        if !matches!(
            self.connection,
            Connection::Idle | Connection::Failed { .. }
        ) {
            self.commands.push(Command::Disconnect);
        }
        self.connection = Connection::Idle;
        self.apps = None;
        self.page = Page::Pcs;
        self.menu_open = false;
        self.changed = true;
    }

    /// The error screen's button: Try Again or Pair Again.
    pub fn retry(&mut self) {
        let Connection::Failed { pc, failure } = &self.connection else {
            return;
        };
        let retry = match failure {
            Failure::NotAnswering => Retry::Connect,
            Failure::Refused => Retry::Pair,
            Failure::Other { retry: None, .. } => return,
            Failure::Other {
                retry: Some(retry), ..
            } => *retry,
        };
        // The network may know the PC at another address by now, or another
        // PC by its name.
        let mut pc = self
            .pcs
            .iter()
            .find(|listed| (&listed.instance, listed.fingerprint) == (&pc.instance, pc.fingerprint))
            .unwrap_or(pc)
            .clone();
        pc.find_key(&paired(&self.keys));
        let pair = match retry {
            Retry::Pair => Pair::Always,
            Retry::Connect => pc.pair(),
        };
        self.start(pc, pair);
    }

    /// A key of the Add Manually number pad.
    pub fn press_key(&mut self, key: Key) {
        self.form.press(key);
        self.changed = true;
    }

    /// Focuses a field of the Add Manually form.
    pub fn focus(&mut self, field: Field) {
        self.form.focus = field;
        self.changed = true;
    }

    /// Connect on the Add Manually form.
    pub fn connect_manually(&mut self) {
        let Some(address) = self.form.address() else {
            return;
        };
        if self.prefs.manual_address != Some(address) {
            self.prefs.manual_address = Some(address);
            self.commands.push(Command::SavePrefs(self.prefs.clone()));
        }
        let mut pc = Pc::manual(address.into());
        pc.find_key(&paired(&self.keys));
        let pair = pc.pair();
        self.page = Page::Pcs;
        self.start(pc, pair);
    }

    fn refresh_paired(&mut self) {
        let paired = paired(&self.keys);
        for pc in &mut self.pcs {
            pc.find_key(&paired);
        }
        self.changed = true;
    }

    // Settings.

    /// The PC whose support the settings pages show: the one streaming, or
    /// the one streamed from last. Its name, version and the codecs both
    /// sides share.
    #[must_use]
    pub fn settings_pc(&self) -> Option<(&str, ProtocolVersion, CodecSet)> {
        match &self.connection {
            Connection::Streaming { pc, info } | Connection::Reconnecting { pc, info } => {
                Some((&pc.name, info.server_version, info.capabilities.codecs))
            }
            _ => self
                .last_session
                .as_ref()
                .map(|last| (last.name.as_str(), last.version, last.codecs)),
        }
    }

    /// Whether the PC takes `setting`, and if not, the reason to show.
    #[must_use]
    pub fn unsupported_reason(&self, setting: Setting) -> Option<String> {
        let (name, version, _) = self.settings_pc()?;
        (!setting.is_offered_by(version)).then(|| format!("Needs a newer KestrelVR on {name}"))
    }

    /// Why the refresh rate cannot be chosen: a PC before protocol 1.5
    /// sets the display to the rate it streams at.
    #[must_use]
    pub fn refresh_rate_reason(&self) -> Option<String> {
        let (name, version, _) = self.settings_pc()?;
        (version.major != PROTOCOL_MAJOR || version.minor < DISPLAY_RATE_MINOR)
            .then(|| format!("Needs a newer KestrelVR on {name}"))
    }

    /// The settings in effect: the PC's during a stream, else the saved
    /// choices over the defaults.
    #[must_use]
    pub fn effective(&self) -> Settings {
        let defaults = Settings {
            bitrate_bps: Some(defaults::bitrate_bps(
                self.display_refresh_millihertz()
                    .or(self.choices.refresh_millihertz),
            )),
            bitrate_mode: Some(defaults::BITRATE_MODE),
            min_bitrate_bps: Some(defaults::MIN_BITRATE_BPS),
            pacing: Some(defaults::PACING),
            min_parity: Some(defaults::MIN_PARITY),
            max_parity: Some(defaults::MAX_PARITY),
            ..defaults::foveation_region()
        };
        let chosen = defaults.merged(self.choices);
        match &self.connection {
            Connection::Streaming { info, .. } | Connection::Reconnecting { info, .. } => {
                // Settings that wait for the next stream show the choice.
                let live = Settings {
                    codec: None,
                    view_size: None,
                    refresh_millihertz: None,
                    microphone: None,
                    foveation: None,
                    ..info.settings
                };
                chosen.merged(live)
            }
            _ => chosen,
        }
    }

    /// The PC streaming and the bitrate it holds this headset to, when the
    /// bitrate chosen here is above it. The PC's `bitrate` setting is the
    /// most a headset can ask for.
    #[must_use]
    pub fn bitrate_limit(&self) -> Option<(&str, u64)> {
        let (Connection::Streaming { pc, info } | Connection::Reconnecting { pc, info }) =
            &self.connection
        else {
            return None;
        };
        let applied = info.settings.bitrate_bps?;
        (self.choices.bitrate_bps? > applied).then_some((pc.name.as_str(), applied))
    }

    /// Refresh rates the headset can switch to, in millihertz. Empty when
    /// the runtime lists fewer than two.
    #[must_use]
    pub fn refresh_rates(&self) -> Vec<u32> {
        switchable_rates(&self.headset)
    }

    /// Switches the headset's display to `rate` and keeps the choice. The
    /// PC follows the display.
    pub fn choose_refresh_rate(&mut self, rate: u32) {
        self.choices.refresh_millihertz = Some(rate);
        self.commands.push(Command::SaveChoices(self.choices));
        self.commands.push(Command::SetRefreshRate(rate));
        self.changed = true;
    }

    /// Changes stream settings: saves them for the next connection and,
    /// during a stream, asks the PC for those it applies at once.
    pub fn change(&mut self, change: Settings) {
        self.choices = self.choices.merged(change);
        self.commands.push(Command::SaveChoices(self.choices));
        if self.is_streaming() {
            let live = Settings {
                codec: None,
                view_size: None,
                refresh_millihertz: None,
                microphone: None,
                foveation: None,
                ..change
            };
            if !live.is_empty() {
                self.commands.push(Command::RequestSettings(live));
            }
        }
        self.changed = true;
    }

    /// Chooses the codec: `None` lets the PC choose. A codec with a 10-bit
    /// form keeps the 10-bit choice.
    pub fn choose_codec(&mut self, codec: Option<Codec>) {
        let codec = match (codec, self.ten_bit()) {
            (Some(Codec::H265), TenBit::On) => Some(Codec::H265TenBit),
            (Some(Codec::Av1), TenBit::On) => Some(Codec::Av1TenBit),
            _ => codec,
        };
        self.choices.codec = None;
        self.change(Settings {
            codec,
            ..Settings::default()
        });
    }

    /// The bit depth the next stream asks for, from the codec chosen.
    #[must_use]
    pub fn ten_bit(&self) -> TenBit {
        match self.choices.codec {
            None | Some(Codec::H265TenBit | Codec::Av1TenBit) => TenBit::On,
            Some(_) => TenBit::Off,
        }
    }

    /// The codec the PC streams with now.
    #[must_use]
    pub fn streamed_codec(&self) -> Option<Codec> {
        match &self.connection {
            Connection::Streaming { info, .. } | Connection::Reconnecting { info, .. } => {
                info.settings.codec
            }
            _ => None,
        }
    }

    /// The foveation share the PC streams with now, during a stream with a
    /// PC of protocol 1.6 or later.
    #[must_use]
    pub fn streamed_foveation(&self) -> Option<Thousandths> {
        match &self.connection {
            Connection::Streaming { info, .. } | Connection::Reconnecting { info, .. } => {
                info.settings.foveation
            }
            _ => None,
        }
    }

    /// The foveation share of the stream, or else the one the next stream
    /// asks for.
    #[must_use]
    pub fn foveation_share(&self) -> Thousandths {
        self.streamed_foveation()
            .or(self.choices.foveation)
            .unwrap_or(DEFAULT_FOVEATION)
    }

    /// Whether the foveation band shows in the stream now: the calibration
    /// is open over a stream.
    #[must_use]
    pub fn is_calibrating(&self) -> bool {
        self.screen() == Screen::Calibration && self.is_streaming()
    }

    /// Whether the PC gets the headset's gaze: the stream is foveated, and
    /// the calibration does not hold the band at the fixed gaze.
    #[must_use]
    pub fn sends_gaze(&self) -> bool {
        self.streamed_foveation()
            .is_some_and(|share| share < Thousandths::ONE)
            && !self.is_calibrating()
    }

    /// Whether the band can follow the eyes in the stream.
    #[must_use]
    pub fn eye_tracking(&self) -> EyeTracking {
        if !self.headset.eye_tracking {
            return EyeTracking::Unavailable;
        }
        match &self.connection {
            Connection::Streaming { pc, info } | Connection::Reconnecting { pc, info } => {
                if info.server_version.minor < EYE_GAZE_MINOR {
                    EyeTracking::NeedsNewerPc(pc.name.clone())
                } else if info.capabilities.tracking.contains(TrackingSet::EYE_GAZE) {
                    EyeTracking::On
                } else {
                    EyeTracking::Unavailable
                }
            }
            _ => EyeTracking::Available,
        }
    }

    /// The most the band can reach at the share in
    /// [`foveation_share`](Self::foveation_share), if it is below one.
    #[must_use]
    pub fn fovea_limit(&self) -> Option<Thousandths> {
        Some(self.foveation_share())
            .filter(|share| *share < Thousandths::ONE)
            .map(|share| Thousandths(kestrel_foveation::fovea_limit(share.0)))
    }

    /// Moves the band's reach by 1% of the eye per step from the choice,
    /// or else from the reach in effect, within
    /// `kestrel_foveation::FOVEA_RANGE` and the share's limit. The choice
    /// counts first, so steps taken before the PC answers add up.
    pub fn step_fovea(&mut self, steps: i32) {
        let range = kestrel_foveation::FOVEA_RANGE;
        let high = self.fovea_limit().map_or(*range.end(), |limit| {
            limit.0.clamp(*range.start(), *range.end())
        });
        let current = self
            .choices
            .fovea
            .or(self.effective().fovea)
            .map_or(kestrel_foveation::DEFAULT_FOVEA, |fovea| fovea.0)
            .clamp(*range.start(), high);
        let stepped = (i32::from(current) + steps * i32::from(FOVEA_STEP))
            .clamp(i32::from(*range.start()), i32::from(high));
        self.change(Settings {
            fovea: Some(Thousandths(u16::try_from(stepped).unwrap_or(high))),
            ..Settings::default()
        });
    }

    /// Moves the fixed gaze along `axis` by `steps` degrees from the
    /// choice, or else from the gaze in effect, within
    /// `kestrel_foveation::MAX_GAZE_OFFSET`.
    pub fn step_fixed_gaze(&mut self, axis: GazeAxis, steps: i32) {
        let mut gaze = self
            .choices
            .fixed_gaze
            .or(self.effective().fixed_gaze)
            .unwrap_or_default();
        let angle = match axis {
            GazeAxis::Up => &mut gaze.up,
            GazeAxis::Right => &mut gaze.right,
        };
        let most = i32::from(kestrel_foveation::MAX_GAZE_OFFSET);
        let stepped =
            (i32::from(*angle) + steps * i32::from(GAZE_STEP_DECIDEGREES)).clamp(-most, most);
        *angle = i16::try_from(stepped).unwrap_or_default();
        self.change(Settings {
            fixed_gaze: Some(gaze),
            ..Settings::default()
        });
    }

    /// Returns the band's size and fixed gaze to their defaults, and asks
    /// the PC for them during a stream.
    pub fn reset_foveation_region(&mut self) {
        self.choices.fovea = None;
        self.choices.fixed_gaze = None;
        self.commands.push(Command::SaveChoices(self.choices));
        if self.is_streaming() {
            self.commands
                .push(Command::RequestSettings(defaults::foveation_region()));
        }
        self.changed = true;
    }

    /// Chooses the share of each eye's width and height the next stream
    /// encodes: one thousand turns foveation off.
    pub fn choose_foveation(&mut self, share: Thousandths) {
        self.choices.foveation = None;
        self.change(Settings {
            foveation: Some(share),
            ..Settings::default()
        });
    }

    /// Asks for 10-bit or 8-bit colour in the chosen codec, or in H.265
    /// when the PC chooses the codec.
    pub fn choose_ten_bit(&mut self, ten_bit: TenBit) {
        let codec = match (self.choices.codec, ten_bit) {
            (Some(Codec::Av1 | Codec::Av1TenBit), TenBit::On) => Some(Codec::Av1TenBit),
            (_, TenBit::On) => Some(Codec::H265TenBit),
            (Some(Codec::Av1 | Codec::Av1TenBit), TenBit::Off) => Some(Codec::Av1),
            (Some(Codec::H264), TenBit::Off) => Some(Codec::H264),
            (_, TenBit::Off) => Some(Codec::H265),
        };
        self.choices.codec = None;
        self.change(Settings {
            codec,
            ..Settings::default()
        });
    }

    /// The eye size the next stream asks for: the choice, or the base.
    #[must_use]
    pub fn eye_size(&self) -> ViewSize {
        self.choices.view_size.unwrap_or(self.headset.eye_base.size)
    }

    /// The share of the base the eye size is, in percent.
    #[must_use]
    pub fn eye_percent(&self) -> u16 {
        eye_percent(self.headset.eye_base.size, self.eye_size())
    }

    /// Chooses the eye size at `percent` of the base. At 100% the choice is
    /// cleared, so the eye size follows the base.
    pub fn choose_eye_percent(&mut self, percent: u16) {
        let percent = percent.clamp(*EYE_PERCENTS.start(), *EYE_PERCENTS.end());
        self.choices.view_size = None;
        self.change(Settings {
            view_size: (percent != 100).then(|| eye_size_at(self.headset.eye_base.size, percent)),
            ..Settings::default()
        });
    }

    /// Clears the bitrate choice, so streams start at the PC's bitrate.
    /// During a stream the PC is asked for more than it allows, which it
    /// answers with the bitrate its stream started with (protocol.md
    /// section 4.9).
    pub fn use_pc_bitrate(&mut self) {
        self.choices.bitrate_bps = None;
        self.commands.push(Command::SaveChoices(self.choices));
        if self.is_streaming() {
            self.commands.push(Command::RequestSettings(Settings {
                bitrate_bps: Some(u64::MAX),
                ..Settings::default()
            }));
        }
        self.changed = true;
    }

    /// The PC whose encoder streamed a smaller eye size than the headset
    /// asked for, and that size, if the eye size chosen now is larger.
    #[must_use]
    pub fn eye_size_limit(&self) -> Option<(&str, ViewSize)> {
        let last = self.last_session.as_ref()?;
        let streamed = last.streamed?;
        let above = |size: ViewSize| {
            (size.width & !1) > streamed.width || (size.height & !1) > streamed.height
        };
        (above(last.asked) && above(self.eye_size())).then_some((last.name.as_str(), streamed))
    }

    /// Moves a stepper by `steps` steps.
    pub fn step(&mut self, setting: Setting, steps: i32) {
        let effective = self.effective();
        let share = |value: Option<Thousandths>, low: u16, high: u16| {
            let value = i32::from(value.map_or(0, |share| share.0));
            let stepped =
                (value + steps * i32::from(SHARE_STEP)).clamp(i32::from(low), i32::from(high));
            Thousandths(u16::try_from(stepped).unwrap_or(high))
        };
        let rate = |value: Option<u64>, step: u64, range: &std::ops::RangeInclusive<u64>| {
            let value = value.unwrap_or(*range.start());
            let stepped = if steps >= 0 {
                value.saturating_add(step * u64::from(steps.unsigned_abs()))
            } else {
                value.saturating_sub(step * u64::from(steps.unsigned_abs()))
            };
            stepped.clamp(*range.start(), *range.end())
        };
        let change = match setting {
            Setting::Bitrate => Settings {
                bitrate_bps: Some(rate(effective.bitrate_bps, BITRATE_STEP_BPS, &BITRATES_BPS)),
                ..Settings::default()
            },
            Setting::MinBitrate => Settings {
                min_bitrate_bps: Some(rate(
                    effective.min_bitrate_bps,
                    MIN_BITRATE_STEP_BPS,
                    &MIN_BITRATES_BPS,
                )),
                ..Settings::default()
            },
            Setting::Pacing => Settings {
                pacing: Some(share(effective.pacing, 0, 1000)),
                ..Settings::default()
            },
            // Save both bounds when they meet so fixed parity survives a
            // connection to a PC with different defaults.
            Setting::MinParity => {
                let least = share(effective.min_parity, 0, 1000);
                Settings {
                    min_parity: Some(least),
                    max_parity: effective
                        .max_parity
                        .filter(|most| most.0 <= least.0)
                        .map(|_| least),
                    ..Settings::default()
                }
            }
            Setting::MaxParity => {
                let most = share(effective.max_parity, 0, 1000);
                Settings {
                    min_parity: effective
                        .min_parity
                        .filter(|least| least.0 >= most.0)
                        .map(|_| most),
                    max_parity: Some(most),
                    ..Settings::default()
                }
            }
            Setting::EyeSize => {
                let step = i32::from(EYE_PERCENT_STEP);
                let percent = i32::from(self.eye_percent()) + steps * step;
                self.choose_eye_percent(u16::try_from(percent.max(0)).unwrap_or(u16::MAX));
                return;
            }
            Setting::Fovea => {
                self.step_fovea(steps);
                return;
            }
            Setting::Codec
            | Setting::RefreshRate
            | Setting::BitrateMode
            | Setting::Foveation
            | Setting::FixedGaze => {
                return;
            }
        };
        self.change(change);
    }

    /// Moves the audio buffer by `steps` steps.
    pub fn step_audio_buffer(&mut self, steps: i32) {
        let value = i32::from(self.prefs.audio_buffer_ms) + steps * i32::from(AUDIO_BUFFER_STEP_MS);
        let value = value.clamp(
            i32::from(*AUDIO_BUFFER_MS.start()),
            i32::from(*AUDIO_BUFFER_MS.end()),
        );
        self.prefs.audio_buffer_ms = u16::try_from(value).unwrap_or(*AUDIO_BUFFER_MS.end());
        self.commands.push(Command::SavePrefs(self.prefs.clone()));
        self.changed = true;
    }

    pub fn set_microphone(&mut self, on: bool) {
        self.prefs.microphone = on;
        self.commands.push(Command::SavePrefs(self.prefs.clone()));
        self.changed = true;
    }

    pub fn set_passthrough(&mut self, on: bool) {
        self.prefs.passthrough = on;
        self.commands.push(Command::SavePrefs(self.prefs.clone()));
        self.changed = true;
    }

    pub fn set_performance(&mut self, performance: Performance) {
        self.prefs.performance = performance;
        self.commands.push(Command::SavePrefs(self.prefs.clone()));
        self.changed = true;
    }

    /// Reset Advanced Settings: the codec, eye size, foveation and its
    /// region, bitrate mode, minimum bitrate, pacing, error correction,
    /// audio buffer and performance level go back to their defaults. During
    /// a stream the PC is asked for the defaults at once.
    pub fn reset_advanced(&mut self) {
        self.choices = Settings {
            codec: None,
            view_size: None,
            foveation: None,
            fovea: None,
            fixed_gaze: None,
            bitrate_mode: None,
            min_bitrate_bps: None,
            pacing: None,
            min_parity: None,
            max_parity: None,
            ..self.choices
        };
        self.commands.push(Command::SaveChoices(self.choices));
        self.prefs.audio_buffer_ms = Prefs::default().audio_buffer_ms;
        self.prefs.performance = Prefs::default().performance;
        self.commands.push(Command::SavePrefs(self.prefs.clone()));
        if self.is_streaming() {
            self.commands.push(Command::RequestSettings(Settings {
                bitrate_mode: Some(defaults::BITRATE_MODE),
                min_bitrate_bps: Some(defaults::MIN_BITRATE_BPS),
                pacing: Some(defaults::PACING),
                min_parity: Some(defaults::MIN_PARITY),
                max_parity: Some(defaults::MAX_PARITY),
                ..defaults::foveation_region()
            }));
        }
        self.changed = true;
    }
}

/// The refresh rates the runtime offers, if it offers a choice.
fn switchable_rates(headset: &HeadsetInfo) -> Vec<u32> {
    if headset.refresh_rates_millihertz.len() >= 2 {
        headset.refresh_rates_millihertz.clone()
    } else {
        Vec::new()
    }
}

/// The six digits of a pairing code.
fn digits(code: &kestrel_transport::PairingCode) -> [u8; 6] {
    let mut digits = [0; 6];
    for (slot, digit) in digits.iter_mut().zip(
        code.to_string()
            .bytes()
            .filter(u8::is_ascii_digit)
            .map(|byte| byte - b'0'),
    ) {
        *slot = digit;
    }
    digits
}

/// Whether the PC ended the session without saying why, which returns to
/// the lobby without an error.
fn is_normal_end(cause: &CloseCause) -> bool {
    matches!(cause, CloseCause::Peer { reason, detail: None } if *reason == CloseReason::NORMAL)
}

/// `text` as a sentence: capitalised and ending with a full stop.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    let mut sentence: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !sentence.ends_with(['.', '!', '?']) {
        sentence.push('.');
    }
    sentence
}

/// The error screen for a session that ended with `cause`.
fn failure(name: &str, cause: &CloseCause) -> Failure {
    let other = |title: String, body: String, retry| Failure::Other { title, body, retry };
    match cause {
        CloseCause::LinkLost => Failure::NotAnswering,
        CloseCause::Peer { reason, .. } if *reason == CloseReason::AUTH_FAILED => Failure::Refused,
        CloseCause::Peer { reason, .. } if *reason == CloseReason::BUSY => other(
            format!("{name} is busy"),
            format!("Another headset is streaming from {name}."),
            Some(Retry::Connect),
        ),
        CloseCause::Peer { reason, detail } if *reason == CloseReason::PAIRING_FAILED => other(
            format!("Pairing with {name} failed"),
            detail.as_deref().map_or_else(
                || {
                    "The code was not entered in time, or the pairing was rejected on the PC."
                        .to_owned()
                },
                sentence,
            ),
            Some(Retry::Pair),
        ),
        CloseCause::Peer { reason, .. } if *reason == CloseReason::STOPPED => other(
            format!("KestrelVR stopped on {name}"),
            "Start it on the PC, then connect again.".to_owned(),
            Some(Retry::Connect),
        ),
        CloseCause::UdpBlocked { port } => other(
            format!("Cannot stream from {name}"),
            format!(
                "UDP port {port} is blocked, most likely by the PC\u{2019}s firewall. Allow it \
                 there, then connect again."
            ),
            Some(Retry::Connect),
        ),
        CloseCause::PairingFailed(detail) => other(
            format!("Pairing with {name} failed"),
            sentence(detail),
            Some(Retry::Pair),
        ),
        CloseCause::VersionMismatch { peer, .. } => other(
            format!("{name} runs another version"),
            format!(
                "{name} uses protocol {}.{} and this headset {PROTOCOL_MAJOR}.{PROTOCOL_MINOR}. \
                 Update KestrelVR on the one with the older version.",
                peer.major, peer.minor
            ),
            None,
        ),
        CloseCause::Replaced => other(
            format!("Another headset took over {name}"),
            "Its session replaced this one.".to_owned(),
            Some(Retry::Connect),
        ),
        CloseCause::AuthFailed => other(
            format!("{name} did not prove its key"),
            "It does not hold the key this headset paired with. Pair again if KestrelVR was \
             reinstalled on the PC."
                .to_owned(),
            Some(Retry::Pair),
        ),
        CloseCause::KeyStore(error) => other(
            format!("Cannot save the key of {name}"),
            sentence(error),
            Some(Retry::Pair),
        ),
        CloseCause::Peer { reason, detail } => other(
            format!("{name} closed the connection"),
            detail
                .as_deref()
                .map_or_else(|| format!("Reason {}.", reason.0), sentence),
            Some(Retry::Connect),
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use kestrel_client_core::discovery::FoundAddress;
    use kestrel_client_core::display::EyeBaseSource;
    use kestrel_proto::control::{AudioSet, Capabilities, FecSet, GazeOffset};
    use kestrel_proto::discovery::Advertisement;
    use kestrel_transport::PublicKey;

    use super::*;

    const DESK_PC_KEY: PublicKey = PublicKey([7; 32]);
    const WORKSHOP_KEY: PublicKey = PublicKey([8; 32]);

    fn headset() -> HeadsetInfo {
        HeadsetInfo {
            eye_base: EyeBase {
                size: ViewSize {
                    width: 2160,
                    height: 2160,
                },
                source: EyeBaseSource::Panel,
            },
            refresh_rates_millihertz: Vec::new(),
            runtime_name: "SteamVR/OpenXR".to_owned(),
            codecs: CodecSet::H264 | CodecSet::H265,
            passthrough: true,
            performance_levels: true,
            eye_tracking: true,
            ten_bit_failed: false,
        }
    }

    fn server(name: &str, address: &str, minor: u16, key: PublicKey) -> DiscoveredServer {
        DiscoveredServer {
            instance: name.to_owned(),
            advertisement: Advertisement {
                name: name.to_owned(),
                version: ProtocolVersion { major: 1, minor },
                fingerprint: key.fingerprint(),
                udp_port: None,
            },
            addresses: vec![FoundAddress {
                address: address.parse().unwrap(),
                interface: "wlan0".to_owned(),
            }],
        }
    }

    fn session(minor: u16) -> SessionInfo {
        SessionInfo {
            server_version: ProtocolVersion { major: 1, minor },
            server_name: None,
            capabilities: Capabilities {
                codecs: CodecSet::H265,
                fec: FecSet::REED_SOLOMON_GF16,
                tracking: TrackingSet::all(),
                audio: AudioSet::OUTPUT,
            },
            settings: Settings {
                codec: Some(Codec::H265),
                bitrate_bps: Some(50_000_000),
                refresh_millihertz: Some(90_000),
                ..Settings::default()
            },
        }
    }

    /// Stands in for the transport: carries out the lobby's commands and
    /// plays a script of connection states, as `Client::state` would
    /// report them. Pairing stores the PC's key, as the transport does.
    struct FakeTransport {
        keys: ClientKeys,
        connected: Option<(Pc, Pair)>,
        script: VecDeque<State>,
        requests: Vec<Settings>,
        saved: Vec<Settings>,
        /// Refresh rates the display was switched to.
        switched: Vec<u32>,
        /// Apps the lobby asked the PC to start.
        started: Vec<String>,
    }

    impl FakeTransport {
        fn new(keys: &ClientKeys) -> Self {
            Self {
                keys: keys.clone(),
                connected: None,
                script: VecDeque::new(),
                requests: Vec::new(),
                saved: Vec::new(),
                switched: Vec::new(),
                started: Vec::new(),
            }
        }

        /// Runs the lobby's commands, then reports the next scripted state.
        fn step(&mut self, lobby: &mut Lobby, now: Instant) {
            for command in lobby.take_commands() {
                match command {
                    Command::Connect { pc, pair } => self.connected = Some((pc, pair)),
                    Command::Disconnect => {
                        self.connected = None;
                        self.script.clear();
                    }
                    Command::RequestSettings(settings) => self.requests.push(settings),
                    Command::SetRefreshRate(rate) => self.switched.push(rate),
                    Command::SaveChoices(choices) => self.saved.push(choices),
                    Command::SavePrefs(_) => {}
                    Command::StartApp(id) => self.started.push(id),
                }
            }
            if let Some(state) = self.script.pop_front() {
                if matches!(state, State::Connecting)
                    && let Some((pc, Pair::Always)) = &self.connected
                {
                    self.keys
                        .add_server(&pc.address.to_string(), Some(&pc.name), WORKSHOP_KEY)
                        .unwrap();
                }
                lobby.client_state(&state, now);
            }
        }
    }

    fn lobby(dir: &std::path::Path) -> (Lobby, FakeTransport) {
        let keys = ClientKeys::open(dir).unwrap();
        keys.add_server("192.168.1.20:9770", Some("desk-pc"), DESK_PC_KEY)
            .unwrap();
        let mut lobby = Lobby::new(
            keys.clone(),
            headset(),
            Settings::default(),
            Prefs::default(),
        );
        lobby.pcs_found(&[
            server("workshop", "192.168.1.31:9770", 4, WORKSHOP_KEY),
            server("desk-pc", "192.168.1.20:9770", 4, DESK_PC_KEY),
        ]);
        lobby.take_changed();
        (lobby, FakeTransport::new(&keys))
    }

    #[test]
    fn paired_pcs_come_first_and_each_knows_whether_it_is_paired() {
        let dir = tempfile::tempdir().unwrap();
        let (lobby, _) = lobby(dir.path());
        let pcs: Vec<(&str, bool)> = lobby
            .pcs()
            .iter()
            .map(|pc| (pc.name.as_str(), pc.is_paired()))
            .collect();
        assert_eq!(pcs, [("desk-pc", true), ("workshop", false)]);
        assert_eq!(lobby.screen(), Screen::Pcs);
    }

    /// desk-pc on the router's Wi-Fi and on the headset's own.
    fn desk_pc_on_two_links(direct: &str) -> DiscoveredServer {
        let mut desk_pc = server("desk-pc", "192.168.1.20:9770", 4, DESK_PC_KEY);
        desk_pc.addresses.push(FoundAddress {
            address: direct.parse().unwrap(),
            interface: "wlanap".to_owned(),
        });
        desk_pc
    }

    fn connected_address(lobby: &mut Lobby) -> SocketAddr {
        lobby.connect(0);
        let connected = lobby.take_commands().into_iter().find_map(|command| {
            let Command::Connect { pc, pair } = command else {
                return None;
            };
            assert_eq!((pc.name.as_str(), pair), ("desk-pc", Pair::Never));
            Some(pc.address)
        });
        lobby.cancel();
        lobby.take_commands();
        connected.expect("the lobby connects")
    }

    #[test]
    fn a_pc_on_two_links_is_listed_once_and_uses_the_faster_one() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        assert_eq!(lobby.addresses_to_measure(), [], "nothing to choose from");

        let router: SocketAddr = "192.168.1.20:9770".parse().unwrap();
        let direct: SocketAddr = "10.35.78.20:9770".parse().unwrap();
        lobby.pcs_found(&[desk_pc_on_two_links("10.35.78.20:9770")]);
        assert_eq!(lobby.pcs().len(), 2, "desk-pc and workshop");
        assert_eq!(lobby.pcs()[0].links().len(), 2);
        assert_eq!(lobby.addresses_to_measure(), [router, direct]);

        let millis = |millis| Some(Duration::from_millis(millis));
        lobby.link_measured(router, millis(4));
        lobby.link_measured(direct, millis(2));
        assert_eq!(connected_address(&mut lobby), direct);
        // One slow or lost answer changes nothing.
        lobby.link_measured(direct, millis(2));
        lobby.link_measured(direct, millis(90));
        lobby.link_measured(direct, None);
        assert_eq!(connected_address(&mut lobby), direct);

        // The direct link goes away.
        lobby.link_measured(direct, None);
        assert_eq!(lobby.pcs()[0].links().len(), 1);
        assert_eq!(connected_address(&mut lobby), router);

        // Nothing is measured away from the list.
        lobby.show_page(Page::Settings);
        assert_eq!(lobby.addresses_to_measure(), []);
    }

    #[test]
    fn retry_follows_the_pc_and_not_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        let key = lobby.pcs()[0].key.expect("desk-pc is paired");
        let mut retried = |address: &str, key: PublicKey| {
            lobby.connect(0);
            lobby.connection_failed("no decoder");
            lobby.pcs_found(&[server("desk-pc", address, 4, key)]);
            lobby.take_commands();
            lobby.connection = match mem::replace(&mut lobby.connection, Connection::Idle) {
                Connection::Failed { pc, .. } => Connection::Failed {
                    pc,
                    failure: Failure::NotAnswering,
                },
                other => panic!("{other:?}"),
            };
            lobby.retry();
            let Connection::Connecting { pc } = lobby.connection() else {
                panic!("{:?}", lobby.connection());
            };
            let address = pc.address.to_string();
            lobby.cancel();
            address
        };
        assert_eq!(retried("192.168.1.99:9770", key), "192.168.1.99:9770");
        let other = PublicKey([99; 32]);
        assert_eq!(retried("10.0.0.7:9770", other), "192.168.1.99:9770");
    }

    #[test]
    fn a_chosen_link_is_kept_when_its_address_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        let millis = |millis| Some(Duration::from_millis(millis));
        let router: SocketAddr = "192.168.1.20:9770".parse().unwrap();
        let old: SocketAddr = "10.35.78.30:9770".parse().unwrap();
        let new: SocketAddr = "10.35.78.20:9770".parse().unwrap();
        lobby.pcs_found(&[desk_pc_on_two_links("10.35.78.30:9770")]);
        lobby.link_measured(router, millis(1));
        lobby.link_measured(old, millis(5));
        assert_eq!(connected_address(&mut lobby), router);

        lobby.choose_link(0, Some("wlanap"));
        let [Command::SavePrefs(prefs)] = &lobby.take_commands()[..] else {
            panic!("the choice is saved");
        };
        let prefs = prefs.clone();
        assert_eq!(connected_address(&mut lobby), old);

        // The next run finds the PC at both its old and its new address.
        let mut lobby = Lobby::new(
            ClientKeys::open(dir.path()).unwrap(),
            headset(),
            Settings::default(),
            prefs,
        );
        let mut desk_pc = desk_pc_on_two_links("10.35.78.30:9770");
        desk_pc.addresses.push(FoundAddress {
            address: new,
            interface: "wlanap".to_owned(),
        });
        lobby.pcs_found(&[desk_pc]);
        lobby.link_measured(router, millis(1));
        lobby.link_measured(old, None);
        lobby.link_measured(new, millis(5));
        assert_eq!(lobby.pcs()[0].links().len(), 2, "one for each interface");
        assert_eq!(connected_address(&mut lobby), new);

        // Without that link the other one works, and the choice stays.
        lobby.link_measured(new, None);
        lobby.link_measured(new, None);
        lobby.link_measured(old, None);
        assert_eq!(connected_address(&mut lobby), router);
        lobby.link_measured(new, millis(5));
        assert_eq!(connected_address(&mut lobby), new);

        lobby.choose_link(0, None);
        assert_eq!(connected_address(&mut lobby), router);
    }

    #[test]
    fn pairing_shows_the_code_then_streams_and_the_menu_disconnects() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let start = Instant::now();
        let code: kestrel_transport::PairingCode = "483920".parse().unwrap();
        transport.script = [
            State::Connecting,
            State::Pairing(code),
            State::Pairing("483920".parse().unwrap()),
            State::Connecting,
            State::Streaming(session(4)),
        ]
        .into();

        lobby.connect(1);
        assert_eq!(lobby.screen(), Screen::Connecting);
        transport.step(&mut lobby, start);
        let (pc, pair) = transport.connected.clone().unwrap();
        assert_eq!((pc.name.as_str(), pair), ("workshop", Pair::Always));
        assert_eq!(lobby.screen(), Screen::Connecting);

        transport.step(&mut lobby, start + Duration::from_secs(1));
        assert_eq!(lobby.screen(), Screen::Pairing);
        let Connection::Pairing {
            digits, expires, ..
        } = lobby.connection().clone()
        else {
            panic!("{:?}", lobby.connection());
        };
        assert_eq!(digits, [4, 8, 3, 9, 2, 0]);
        assert_eq!(expires, start + Duration::from_secs(1) + PAIRING_TIME);
        // The same code again keeps its expiry.
        transport.step(&mut lobby, start + Duration::from_secs(5));
        assert!(matches!(
            lobby.connection(),
            Connection::Pairing { expires: same, .. } if *same == expires
        ));

        transport.step(&mut lobby, start + Duration::from_secs(30));
        assert_eq!(lobby.screen(), Screen::Connecting);
        transport.step(&mut lobby, start + Duration::from_secs(31));
        assert_eq!(lobby.screen(), Screen::Hidden);
        assert!(lobby.pcs().iter().all(Pc::is_paired), "{:?}", lobby.pcs());

        lobby.menu_button();
        assert_eq!(lobby.screen(), Screen::Menu);
        lobby.show_page(Page::Settings);
        assert_eq!(lobby.screen(), Screen::Settings);
        lobby.back();
        assert_eq!(lobby.screen(), Screen::Menu);
        lobby.cancel();
        transport.step(&mut lobby, start + Duration::from_secs(40));
        assert_eq!(transport.connected, None);
        assert_eq!(lobby.screen(), Screen::Pcs);
    }

    #[test]
    fn a_pc_that_does_not_answer_can_be_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let now = Instant::now();
        transport.script = [State::Connecting, State::Closed(CloseCause::LinkLost)].into();
        lobby.connect(0);
        transport.step(&mut lobby, now);
        transport.step(&mut lobby, now);
        assert_eq!(lobby.screen(), Screen::Failed);
        assert!(matches!(
            lobby.connection(),
            Connection::Failed {
                failure: Failure::NotAnswering,
                ..
            }
        ));
        lobby.retry();
        transport.step(&mut lobby, now);
        let (pc, pair) = transport.connected.clone().unwrap();
        assert_eq!((pc.name.as_str(), pair), ("desk-pc", Pair::Never));
        assert_eq!(lobby.screen(), Screen::Connecting);
    }

    #[test]
    fn a_pc_that_refuses_the_headset_is_paired_again() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let now = Instant::now();
        transport.script = [State::Closed(CloseCause::Peer {
            reason: CloseReason::AUTH_FAILED,
            detail: Some("unknown key".to_owned()),
        })]
        .into();
        lobby.connect(0);
        transport.step(&mut lobby, now);
        assert!(matches!(
            lobby.connection(),
            Connection::Failed {
                failure: Failure::Refused,
                ..
            }
        ));
        lobby.retry();
        transport.step(&mut lobby, now);
        assert_eq!(
            transport.connected.clone().map(|(_, pair)| pair),
            Some(Pair::Always)
        );
    }

    #[test]
    fn a_stream_the_pc_ends_shows_why() {
        let peer = |reason, detail: &str| CloseCause::Peer {
            reason,
            detail: Some(detail.to_owned()),
        };
        for (cause, wanted_title, wanted_body) in [
            (
                peer(CloseReason::NORMAL, "the connection was ended on the PC"),
                "desk-pc closed the connection",
                "The connection was ended on the PC.",
            ),
            (
                peer(CloseReason::STOPPED, "the server is shutting down"),
                "KestrelVR stopped on desk-pc",
                "Start it on the PC, then connect again.",
            ),
            (
                CloseCause::UdpBlocked { port: 9771 },
                "Cannot stream from desk-pc",
                "UDP port 9771 is blocked, most likely by the PC\u{2019}s firewall. Allow it \
                 there, then connect again.",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (mut lobby, mut transport) = lobby(dir.path());
            transport.script = [State::Streaming(session(4)), State::Closed(cause)].into();
            lobby.connect(0);
            let now = Instant::now();
            transport.step(&mut lobby, now);
            transport.step(&mut lobby, now);
            let Connection::Failed {
                failure: Failure::Other { title, body, retry },
                ..
            } = lobby.connection()
            else {
                panic!("expected an error, got {:?}", lobby.connection());
            };
            assert_eq!(title, wanted_title);
            assert_eq!(body, wanted_body);
            assert_eq!(*retry, Some(Retry::Connect));
        }
    }

    #[test]
    fn the_end_of_a_stream_returns_to_the_list_and_a_lost_link_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let now = Instant::now();
        transport.script = [
            State::Streaming(session(4)),
            State::Reconnecting,
            State::Streaming(session(4)),
            State::Closed(CloseCause::Peer {
                reason: CloseReason::NORMAL,
                detail: None,
            }),
        ]
        .into();
        lobby.connect(0);
        transport.step(&mut lobby, now);
        lobby.menu_button();
        lobby.show_page(Page::Settings);
        transport.step(&mut lobby, now);
        assert_eq!(lobby.screen(), Screen::Connecting);
        assert!(matches!(
            lobby.connection(),
            Connection::Reconnecting { .. }
        ));
        // A resumed session keeps the page the menu was on.
        transport.step(&mut lobby, now);
        assert_eq!(lobby.screen(), Screen::Settings);
        transport.step(&mut lobby, now);
        assert_eq!(lobby.screen(), Screen::Pcs);
        assert_eq!(lobby.connection(), &Connection::Idle);
    }

    fn apps(running: u16) -> Apps {
        Apps {
            running,
            apps: vec![kestrel_proto::control::App {
                id: "wayvr".into(),
                name: "WayVR".into(),
                source: kestrel_proto::control::AppSource::Other,
                starting: false,
            }],
            error: None,
        }
    }

    #[test]
    fn the_apps_show_while_no_app_runs_and_the_menu_opens_them() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let now = Instant::now();
        transport.script = [State::Streaming(session(12))].into();
        lobby.connect(0);
        transport.step(&mut lobby, now);
        assert_eq!(lobby.screen(), Screen::Hidden, "an older PC sends no apps");

        lobby.apps_changed(Some(&apps(0)));
        assert_eq!(lobby.screen(), Screen::Apps);
        lobby.start_app("wayvr");
        transport.step(&mut lobby, now);
        assert_eq!(transport.started, ["wayvr"]);
        lobby.apps_changed(Some(&apps(1)));
        assert_eq!(lobby.screen(), Screen::Hidden, "the app shows once it runs");

        lobby.menu_button();
        lobby.show_page(Page::Apps);
        assert_eq!(lobby.screen(), Screen::Apps);
        lobby.back();
        assert_eq!(lobby.screen(), Screen::Menu);
        lobby.show_page(Page::Apps);
        lobby.apps_changed(Some(&apps(2)));
        assert_eq!(lobby.screen(), Screen::Hidden, "a new app closes the menu");

        lobby.apps_changed(Some(&apps(0)));
        assert_eq!(lobby.screen(), Screen::Apps, "the app quit");
        lobby.back();
        assert_eq!(
            lobby.screen(),
            Screen::Menu,
            "the apps' back button opens the menu"
        );
        lobby.resume();
        assert_eq!(lobby.screen(), Screen::Apps);
        lobby.cancel();
        assert_eq!(lobby.apps(), None);
    }

    #[test]
    fn other_failures_name_the_pc_and_say_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        transport.script = [State::Closed(CloseCause::PairingFailed(
            "the code did not match".to_owned(),
        ))]
        .into();
        lobby.connect(1);
        transport.step(&mut lobby, Instant::now());
        let Connection::Failed { failure, .. } = lobby.connection() else {
            panic!("{:?}", lobby.connection());
        };
        assert_eq!(
            failure,
            &Failure::Other {
                title: "Pairing with workshop failed".to_owned(),
                body: "The code did not match.".to_owned(),
                retry: Some(Retry::Pair),
            }
        );
        lobby.connection_failed("the left eye decoder failed: no decoder");
        assert!(matches!(lobby.connection(), Connection::Failed { .. }));

        let off = "Pairing is off on this PC. Run kestrel pair, then try again.";
        assert_eq!(
            super::failure(
                "workshop",
                &CloseCause::Peer {
                    reason: CloseReason::PAIRING_FAILED,
                    detail: Some(off.to_owned()),
                }
            ),
            Failure::Other {
                title: "Pairing with workshop failed".to_owned(),
                body: off.to_owned(),
                retry: Some(Retry::Pair),
            }
        );
    }

    #[test]
    fn settings_changed_in_a_stream_are_asked_for_at_once_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let now = Instant::now();

        lobby.step(Setting::Bitrate, 1);
        transport.step(&mut lobby, now);
        assert_eq!(
            transport.saved.last().unwrap().bitrate_bps,
            Some(70_000_000)
        );
        assert_eq!(transport.requests, []);
        assert_eq!(lobby.bitrate_limit(), None);

        transport.script = [State::Streaming(session(4))].into();
        lobby.connect(0);
        transport.step(&mut lobby, now);
        // The PC holds the stream to its bitrate setting, 50 Mbit/s.
        assert_eq!(lobby.effective().bitrate_bps, Some(50_000_000));
        assert_eq!(lobby.bitrate_limit(), Some(("desk-pc", 50_000_000)));
        lobby.step(Setting::Bitrate, -1);
        assert_eq!(lobby.bitrate_limit(), None);
        lobby.change(Settings {
            codec: Some(Codec::H264),
            ..Settings::default()
        });
        transport.step(&mut lobby, now);
        assert_eq!(
            transport.requests,
            [Settings {
                bitrate_bps: Some(40_000_000),
                ..Settings::default()
            }]
        );
        let saved = transport.saved.last().unwrap();
        assert_eq!(saved.bitrate_bps, Some(40_000_000));
        assert_eq!(saved.codec, Some(Codec::H264));
        // The codec waits for the next stream, so the page shows the
        // choice.
        assert_eq!(lobby.effective().codec, Some(Codec::H264));
    }

    #[test]
    fn the_foveation_region_fits_the_share_and_changes_during_a_stream() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let now = Instant::now();
        assert_eq!(lobby.eye_tracking(), EyeTracking::Available);
        // Before a stream, the default medium share holds the band.
        lobby.step(Setting::Fovea, 20);
        assert_eq!(lobby.effective().fovea, Some(Thousandths(187)));
        lobby.choose_foveation(Thousandths(700));
        assert_eq!(lobby.fovea_limit(), Some(Thousandths(175)));

        let mut strong = session(7);
        strong.settings.foveation = Some(Thousandths(700));
        strong.settings.fovea = Some(Thousandths(175));
        strong.settings.fixed_gaze = Some(GazeOffset::default());
        transport.script = [State::Streaming(strong)].into();
        lobby.connect(0);
        transport.step(&mut lobby, now);
        assert_eq!(lobby.eye_tracking(), EyeTracking::On);
        lobby.menu_button();
        assert!(lobby.sends_gaze());
        lobby.show_page(Page::Calibration);
        assert!(lobby.is_calibrating());
        assert!(!lobby.sends_gaze());
        transport.requests.clear();

        lobby.step_fovea(1);
        lobby.step_fovea(-2);
        lobby.step_fixed_gaze(GazeAxis::Up, -3);
        lobby.step_fixed_gaze(GazeAxis::Right, 40);
        transport.step(&mut lobby, now);
        assert_eq!(
            transport.requests,
            [
                Settings {
                    fovea: Some(Thousandths(175)),
                    ..Settings::default()
                },
                Settings {
                    fovea: Some(Thousandths(155)),
                    ..Settings::default()
                },
                Settings {
                    fixed_gaze: Some(GazeOffset { right: 0, up: -30 }),
                    ..Settings::default()
                },
                Settings {
                    fixed_gaze: Some(GazeOffset {
                        right: 150,
                        up: -30
                    }),
                    ..Settings::default()
                },
            ]
        );
        let saved = transport.saved.last().unwrap();
        assert_eq!(saved.fovea, Some(Thousandths(155)));
        assert_eq!(
            saved.fixed_gaze,
            Some(GazeOffset {
                right: 150,
                up: -30
            })
        );

        lobby.reset_foveation_region();
        transport.step(&mut lobby, now);
        assert_eq!(
            transport.requests.last(),
            Some(&defaults::foveation_region())
        );
        assert_eq!(transport.saved.last().unwrap().fovea, None);
        lobby.back();
        assert_eq!(lobby.screen(), Screen::Advanced);
        assert!(!lobby.is_calibrating());
    }

    #[test]
    fn eye_tracking_needs_the_headset_and_a_pc_of_protocol_1_7() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        transport.script = [State::Streaming(session(6))].into();
        lobby.connect(0);
        transport.step(&mut lobby, Instant::now());
        assert_eq!(
            lobby.eye_tracking(),
            EyeTracking::NeedsNewerPc("desk-pc".to_owned())
        );
        let keys = ClientKeys::open(dir.path()).unwrap();
        let without = Lobby::new(
            keys,
            HeadsetInfo {
                eye_tracking: false,
                ten_bit_failed: false,
                ..headset()
            },
            Settings::default(),
            Prefs::default(),
        );
        assert_eq!(without.eye_tracking(), EyeTracking::Unavailable);
    }

    #[test]
    fn a_connection_after_ten_bit_failed_asks_for_the_same_codec_in_eight_bit() {
        let dir = tempfile::tempdir().unwrap();
        for (chosen, asked) in [
            (Some(Codec::Av1TenBit), Codec::Av1),
            (Some(Codec::H265TenBit), Codec::H265),
            (None, Codec::H265),
            (Some(Codec::Av1), Codec::Av1),
        ] {
            let mut lobby = Lobby::new(
                ClientKeys::open(dir.path()).unwrap(),
                headset(),
                Settings {
                    codec: chosen,
                    ..Settings::default()
                },
                Prefs::default(),
            );
            assert_eq!(
                lobby.connection_settings().codec,
                Some(chosen.unwrap_or(Codec::H265TenBit))
            );
            lobby.ten_bit_failed();
            assert_eq!(lobby.connection_settings().codec, Some(asked), "{chosen:?}");
            assert_eq!(lobby.choices().codec, chosen);
        }
    }

    #[test]
    fn pc_default_clears_the_bitrate_choice_and_asks_for_the_pcs() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        let now = Instant::now();
        assert_eq!(lobby.choices().bitrate_bps, None);

        lobby.step(Setting::Bitrate, -1);
        assert_eq!(lobby.choices().bitrate_bps, Some(50_000_000));
        lobby.use_pc_bitrate();
        transport.step(&mut lobby, now);
        assert_eq!(lobby.choices().bitrate_bps, None);
        assert_eq!(transport.saved.last().unwrap().bitrate_bps, None);
        assert_eq!(transport.requests, []);
        assert_eq!(lobby.effective().bitrate_bps, Some(60_000_000));

        lobby.step(Setting::Bitrate, -2);
        transport.script = [State::Streaming(session(4))].into();
        lobby.connect(0);
        transport.step(&mut lobby, now);
        lobby.use_pc_bitrate();
        transport.step(&mut lobby, now);
        assert_eq!(transport.saved.last().unwrap().bitrate_bps, None);
        assert_eq!(
            transport.requests,
            [Settings {
                bitrate_bps: Some(u64::MAX),
                ..Settings::default()
            }]
        );
        assert_eq!(lobby.bitrate_limit(), None);
    }

    #[test]
    fn the_default_bitrate_follows_the_display_rate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        assert_eq!(lobby.effective().bitrate_bps, Some(60_000_000));
        lobby.display_period(8_333_333);
        assert_eq!(lobby.effective().bitrate_bps, Some(80_000_000));
        lobby.display_period(13_888_889);
        assert_eq!(lobby.effective().bitrate_bps, Some(48_000_000));
    }

    #[test]
    fn a_runtime_that_offers_rates_switches_the_display_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ClientKeys::open(dir.path()).unwrap();
        let rates = vec![72_000, 90_000, 120_000];
        let info = HeadsetInfo {
            refresh_rates_millihertz: rates.clone(),
            ..headset()
        };
        let saved = Settings {
            refresh_millihertz: Some(120_000),
            ..Settings::default()
        };
        let mut lobby = Lobby::new(keys.clone(), info.clone(), saved, Prefs::default());
        assert_eq!(lobby.refresh_rates(), rates);
        assert_eq!(lobby.take_commands(), [Command::SetRefreshRate(120_000)]);

        lobby.pcs_found(&[server("desk-pc", "192.168.1.20:9770", 5, DESK_PC_KEY)]);
        lobby.connect(0);
        lobby.client_state(&State::Streaming(session(5)), Instant::now());
        lobby.take_commands();
        lobby.choose_refresh_rate(72_000);
        assert_eq!(
            lobby.take_commands(),
            [
                Command::SaveChoices(Settings {
                    refresh_millihertz: Some(72_000),
                    ..Settings::default()
                }),
                Command::SetRefreshRate(72_000),
            ]
        );

        assert_eq!(lobby.refresh_rate_reason(), None);
        lobby.client_state(&State::Streaming(session(4)), Instant::now());
        assert_eq!(
            lobby.refresh_rate_reason().as_deref(),
            Some("Needs a newer KestrelVR on desk-pc")
        );

        // A saved rate the runtime does not offer is left alone.
        let other = Settings {
            refresh_millihertz: Some(144_000),
            ..Settings::default()
        };
        let mut lobby = Lobby::new(keys, info, other, Prefs::default());
        assert_eq!(lobby.take_commands(), []);
    }

    #[test]
    fn a_runtime_with_one_rate_offers_no_choice_and_shows_the_measured_rate() {
        let dir = tempfile::tempdir().unwrap();
        let keys = ClientKeys::open(dir.path()).unwrap();
        let info = HeadsetInfo {
            refresh_rates_millihertz: vec![120_000],
            ..headset()
        };
        let saved = Settings {
            refresh_millihertz: Some(90_000),
            ..Settings::default()
        };
        let mut lobby = Lobby::new(keys, info, saved, Prefs::default());
        assert_eq!(lobby.take_commands(), []);
        assert_eq!(lobby.refresh_rates(), Vec::<u32>::new());
        assert_eq!(lobby.display_refresh_millihertz(), Some(120_000));

        lobby.display_period(8_333_333);
        lobby.take_changed();
        lobby.display_period(8_333_334);
        assert!(!lobby.take_changed(), "the same rate redraws nothing");
        lobby.display_period(11_111_111);
        assert!(lobby.take_changed());
        assert_eq!(lobby.display_refresh_millihertz(), Some(90_000));
        lobby.display_period(0);
        assert_eq!(lobby.display_refresh_millihertz(), Some(90_000));
    }

    #[test]
    fn lowering_the_maximum_to_the_minimum_saves_fixed_error_correction() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        lobby.step(Setting::MaxParity, 2);
        assert_eq!(lobby.choices().min_parity, None);
        lobby.step(Setting::MaxParity, -2);
        assert_eq!(lobby.choices().min_parity, Some(Thousandths(100)));
        assert_eq!(lobby.choices().max_parity, Some(Thousandths(100)));
    }

    #[test]
    fn error_correction_bounds_stay_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        lobby.step(Setting::MinParity, 2);
        assert_eq!(lobby.choices().min_parity, Some(Thousandths(200)));
        assert_eq!(lobby.choices().max_parity, Some(Thousandths(200)));
        lobby.step(Setting::MaxParity, -3);
        assert_eq!(lobby.choices().min_parity, Some(Thousandths(50)));
        assert_eq!(lobby.choices().max_parity, Some(Thousandths(50)));
        lobby.step(Setting::Pacing, -10);
        assert_eq!(lobby.choices().pacing, Some(Thousandths(0)));
    }

    #[test]
    fn the_performance_level_is_saved_and_reset_with_the_advanced_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        lobby.take_commands();
        lobby.set_performance(Performance::Boost);
        assert_eq!(lobby.prefs().performance, Performance::Boost);
        assert!(matches!(
            lobby.take_commands().as_slice(),
            [Command::SavePrefs(Prefs {
                performance: Performance::Boost,
                ..
            })]
        ));
        lobby.reset_advanced();
        assert_eq!(lobby.prefs().performance, Performance::SustainedHigh);
    }

    #[test]
    fn an_older_pc_dims_the_settings_it_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        assert_eq!(lobby.unsupported_reason(Setting::Pacing), None);
        transport.script = [State::Streaming(session(3))].into();
        lobby.connect(0);
        transport.step(&mut lobby, Instant::now());
        assert_eq!(
            lobby.unsupported_reason(Setting::Pacing).as_deref(),
            Some("Needs a newer KestrelVR on desk-pc")
        );
        assert_eq!(lobby.unsupported_reason(Setting::Bitrate), None);
        // The lobby remembers the PC after the stream.
        lobby.cancel();
        assert!(lobby.unsupported_reason(Setting::MaxParity).is_some());
    }

    #[test]
    fn the_list_keeps_at_most_max_servers_pcs() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        let flood: Vec<_> = (0..100)
            .map(|index| {
                let name = format!("flood-{index}");
                server(&name, "192.168.1.66:9770", 4, PublicKey([7; 32]))
            })
            .collect();
        lobby.pcs_found(&flood);
        assert_eq!(lobby.pcs().len(), MAX_SERVERS);
        lobby.pcs_found(&[server("desk-pc", "192.168.1.21:9770", 4, DESK_PC_KEY)]);
        assert_eq!(lobby.pcs().len(), MAX_SERVERS);
        assert_eq!(lobby.pcs()[0].address.to_string(), "192.168.1.21:9770");
    }

    #[test]
    fn incompatible_pcs_do_not_connect() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        let mut newer = server("living-room", "192.168.1.44:9770", 0, PublicKey([9; 32]));
        newer.advertisement.version.major = PROTOCOL_MAJOR + 1;
        lobby.pcs_found(&[newer]);
        assert_eq!(lobby.pcs()[2].name, "living-room");
        lobby.connect(2);
        assert_eq!(lobby.take_commands(), []);
        assert_eq!(lobby.screen(), Screen::Pcs);
        lobby.pc_lost("living-room");
        assert_eq!(lobby.pcs().len(), 2);
    }

    #[test]
    fn an_address_entered_by_hand_connects_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, mut transport) = lobby(dir.path());
        lobby.show_page(Page::AddManually);
        lobby.focus(Field::Ip);
        lobby.press_key(Key::Clear);
        for key in "192.168.1.20".chars() {
            lobby.press_key(match key {
                '.' => Key::Dot,
                digit => Key::Digit(u8::try_from(digit.to_digit(10).unwrap()).unwrap()),
            });
        }
        lobby.connect_manually();
        let commands = lobby.take_commands();
        assert!(matches!(
            &commands[0],
            Command::SavePrefs(prefs) if prefs.manual_address == Some("192.168.1.20:9770".parse().unwrap())
        ));
        // desk-pc's key is stored under this address.
        assert!(
            matches!(&commands[1], Command::Connect { pair: Pair::IfUnknown, pc } if pc.is_paired())
        );
        transport.script = [State::Connecting].into();
        transport.step(&mut lobby, Instant::now());
        assert_eq!(lobby.screen(), Screen::Connecting);
        let again = Lobby::new(
            ClientKeys::open(dir.path()).unwrap(),
            headset(),
            Settings::default(),
            Prefs {
                manual_address: Some("192.168.1.20:9770".parse().unwrap()),
                ..Prefs::default()
            },
        );
        assert_eq!(again.form().ip, "192.168.1.20");
    }

    #[test]
    fn eye_sizes_step_by_five_percent_of_the_base_in_multiples_of_eight() {
        let frame = ViewSize {
            width: 2160,
            height: 2160,
        };
        let size = |width, height| ViewSize { width, height };
        assert_eq!(eye_size_at(frame, 100), frame);
        assert_eq!(eye_size_at(frame, 115), size(2488, 2488));
        assert_eq!(eye_size_at(frame, 50), size(1080, 1080));
        assert_eq!(eye_size_at(frame, 200), size(4320, 4320));
        // Each side rounds to 8 pixels, so the aspect ratio stays within a
        // block: 1832x1920 at 85% is 1557.2x1632.
        assert_eq!(eye_size_at(size(1832, 1920), 85), size(1560, 1632));
        assert_eq!(eye_percent(frame, size(2488, 2488)), 115);
        assert_eq!(eye_percent(frame, size(1840, 1840)), 85);
        assert_eq!(eye_percent(frame, size(64, 64)), 50);
        assert_eq!(eye_percent(frame, size(9000, 9000)), 200);

        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        assert_eq!(lobby.eye_percent(), 100);
        lobby.step(Setting::EyeSize, 3);
        assert_eq!(lobby.eye_percent(), 115);
        assert_eq!(lobby.choices().view_size, Some(size(2488, 2488)));
        lobby.step(Setting::EyeSize, 40);
        assert_eq!(lobby.eye_size(), size(4320, 4320));
        lobby.step(Setting::EyeSize, -100);
        assert_eq!(lobby.eye_size(), size(1080, 1080));
        // Native clears the choice, so the eye size follows the base.
        lobby.choose_eye_percent(100);
        assert_eq!(lobby.choices().view_size, None);
        assert_eq!(lobby.eye_size(), frame);
        lobby.step(Setting::EyeSize, -1);
        lobby.step(Setting::EyeSize, 1);
        assert_eq!(lobby.choices().view_size, None);

        let saved = Settings {
            view_size: Some(frame),
            ..Settings::default()
        };
        let keys = ClientKeys::open(dir.path()).unwrap();
        let lobby = Lobby::new(keys, headset(), saved, Prefs::default());
        assert_eq!(lobby.choices().view_size, None);
    }

    #[test]
    fn a_pc_that_streamed_a_smaller_eye_size_names_its_limit() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        let size = |side| ViewSize {
            width: side,
            height: side,
        };
        lobby.choose_eye_percent(200);
        lobby.pcs_found(&[server("desk-pc", "192.168.1.20:9770", 5, DESK_PC_KEY)]);
        lobby.connect(0);
        let mut limited = session(5);
        limited.settings.view_size = Some(size(4206));
        lobby.client_state(&State::Streaming(limited), Instant::now());
        assert_eq!(lobby.eye_size_limit(), Some(("desk-pc", size(4206))));
        lobby.cancel();
        assert_eq!(lobby.eye_size_limit(), Some(("desk-pc", size(4206))));
        // A size the PC took says nothing.
        lobby.choose_eye_percent(150);
        assert_eq!(lobby.eye_size_limit(), None);

        lobby.connect(0);
        let mut full = session(5);
        full.settings.view_size = Some(size(3240));
        lobby.client_state(&State::Streaming(full), Instant::now());
        lobby.choose_eye_percent(200);
        assert_eq!(lobby.eye_size_limit(), None);
    }

    #[test]
    fn the_runtime_taking_the_controllers_redraws_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let (mut lobby, _) = lobby(dir.path());
        lobby.take_changed();
        assert!(!lobby.runtime_has_controllers());
        lobby.set_runtime_has_controllers(false);
        assert!(!lobby.take_changed());
        lobby.set_runtime_has_controllers(true);
        assert!(lobby.take_changed());
        assert!(lobby.runtime_has_controllers());
        lobby.set_runtime_has_controllers(false);
        assert!(lobby.take_changed());
    }
}
