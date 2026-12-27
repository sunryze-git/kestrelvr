//! Settings and Advanced: groups of rows, each with a name, an optional
//! "Next stream" tag, a line under it and a control on the right.

use egui::{Align2, Color32, Id, Rect, pos2, vec2};
use kestrel_client_core::display::EyeBaseSource;
use kestrel_client_core::settings::{DEFAULT_FOVEATION, Setting};
use kestrel_foveation::{FOVEA_RANGE, Level, MAX_GAZE_OFFSET};
use kestrel_proto::control::{BitrateMode, Codec, CodecSet, Settings, Thousandths};
use kestrel_proto::feedback;

use egui::text::{LayoutJob, TextFormat};

use super::super::kit::{
    ButtonKind, Kit, NORMAL_LINE, PANEL, SCROLLBAR, SURFACE, Segments, TEXT, TEXT_2, TEXT_3, Text,
    Weight, format,
};
use super::super::model::{
    AUDIO_BUFFER_STEP_MS, BITRATES_BPS, EYE_PERCENTS, EyeTracking, GazeAxis, Lobby,
    MIN_BITRATES_BPS, Page, TenBit,
};
use super::super::prefs::{AUDIO_BUFFER_MS, Performance};
use super::{
    HEADER, RIGHT, SIDE, ScreenState, TWO_LINES, advanced_button, back_header, group_title, list,
    row_text, tab_header,
};

/// A row of a settings page.
struct Row {
    name: &'static str,
    next_stream: bool,
    sub: String,
    /// Dimmed, because the setting is not available; `sub` says why.
    off: bool,
    control: Control,
}

enum Control {
    Segments {
        options: Vec<(String, bool)>,
        selected: Option<usize>,
        small: bool,
        choice: Choice,
    },
    Stepper {
        value: String,
        can_step: [bool; 2],
        step: Step,
    },
    /// A stepper with a button left of it that returns the setting to its
    /// default. The button shows only while `can_reset`.
    StepperWithDefault {
        value: String,
        can_step: [bool; 2],
        setting: Setting,
        default: &'static str,
        can_reset: bool,
    },
    Switch {
        on: bool,
        toggle: Toggle,
    },
    /// A value the headset cannot change here.
    Value(String),
    /// A button that opens a page.
    Open {
        label: &'static str,
        page: Page,
    },
}

/// What choosing a segment sets.
#[derive(Clone)]
enum Choice {
    Refresh(Vec<u32>),
    Codec,
    TenBit,
    Foveation,
    Mode,
    Performance,
}

#[derive(Clone, Copy)]
enum Step {
    Setting(Setting),
    AudioBuffer,
    FixedGaze(GazeAxis),
}

#[derive(Clone, Copy)]
enum Toggle {
    Microphone,
    Passthrough,
}

/// The performance row's options.
const PERFORMANCE: [(&str, Performance); 4] = [
    ("Saver", Performance::PowerSavings),
    ("Low", Performance::SustainedLow),
    ("High", Performance::SustainedHigh),
    ("Boost", Performance::Boost),
];

/// The 10-bit color row's options.
const TEN_BIT: [(&str, TenBit); 2] = [("On", TenBit::On), ("Off", TenBit::Off)];

/// What the user did on a settings page.
enum Action {
    Choose(Choice, usize),
    Step(Step, i32),
    Toggle(Toggle, bool),
    UseDefault(Setting),
    Open(Page),
    Reset,
    ResetRegion,
}

fn apply(lobby: &mut Lobby, action: Action) {
    match action {
        Action::Choose(Choice::Refresh(rates), index) => lobby.choose_refresh_rate(rates[index]),
        Action::Choose(Choice::Codec, index) => {
            lobby.choose_codec(
                [None, Some(Codec::H264), Some(Codec::H265), Some(Codec::Av1)][index],
            );
        }
        Action::Choose(Choice::TenBit, index) => lobby.choose_ten_bit(TEN_BIT[index].1),
        Action::Choose(Choice::Foveation, index) => lobby.choose_foveation(FOVEATION[index].1),
        Action::Choose(Choice::Performance, index) => lobby.set_performance(PERFORMANCE[index].1),
        Action::Choose(Choice::Mode, index) => lobby.change(Settings {
            bitrate_mode: Some(if index == 0 {
                BitrateMode::Adaptive
            } else {
                BitrateMode::Fixed
            }),
            ..Settings::default()
        }),
        Action::Step(Step::Setting(setting), steps) => lobby.step(setting, steps),
        Action::Step(Step::AudioBuffer, steps) => lobby.step_audio_buffer(steps),
        Action::Step(Step::FixedGaze(axis), steps) => lobby.step_fixed_gaze(axis, steps),
        Action::Toggle(Toggle::Microphone, on) => lobby.set_microphone(on),
        Action::Toggle(Toggle::Passthrough, on) => lobby.set_passthrough(on),

        Action::UseDefault(Setting::Bitrate) => lobby.use_pc_bitrate(),
        Action::UseDefault(Setting::EyeSize) => lobby.choose_eye_percent(100),
        Action::UseDefault(_) => {}
        Action::Open(page) => lobby.show_page(page),
        Action::Reset => lobby.reset_advanced(),
        Action::ResetRegion => lobby.reset_foveation_region(),
    }
}

fn row_height(row: &Row) -> f32 {
    if row.sub.is_empty() {
        92.0
    } else {
        TWO_LINES + 24.0
    }
}

/// The height of `groups` drawn from their first title on.
fn groups_height(groups: &[(&str, Vec<Row>)]) -> f32 {
    let title = 26.0 * NORMAL_LINE + 16.0;
    groups
        .iter()
        .enumerate()
        .map(|(index, (_, rows))| {
            let gap = if index == 0 { 0.0 } else { 24.0 };
            #[expect(clippy::cast_precision_loss, reason = "a few rows")]
            let lines = 2.0 * rows.len().saturating_sub(1) as f32;
            gap + title + rows.iter().map(row_height).sum::<f32>() + lines
        })
        .sum()
}

/// Draws `groups` from `top` between `left` and `right`. Returns the
/// bottom of the last list and what the user did.
fn draw_groups(
    kit: &mut Kit<'_>,
    groups: &[(&str, Vec<Row>)],
    mut top: f32,
    left: f32,
    right: f32,
) -> (f32, Option<Action>) {
    let mut action = None;
    for (index, (title, rows)) in groups.iter().enumerate() {
        if index > 0 {
            top += 24.0;
        }
        top = group_title(kit, left, top, title) + 16.0;
        let heights: Vec<f32> = rows.iter().map(row_height).collect();
        let rects = list(kit, left, right, top, &heights);
        for (row, rect) in rows.iter().zip(&rects) {
            action = draw_row(kit, row, *rect).or(action);
        }
        top = rects.last().map_or(top, Rect::bottom);
    }
    (top, action)
}

/// The width of a row's control, for the controls that size to their text.
fn control_width(kit: &Kit<'_>, control: &Control) -> f32 {
    match control {
        Control::StepperWithDefault {
            value,
            default,
            can_reset,
            ..
        } => {
            let reset = if *can_reset {
                16.0 + kit.button_width(default, ButtonKind::Normal, 28.0)
            } else {
                0.0
            };
            kit.stepper_width(value) + reset
        }
        Control::Stepper { value, .. } => kit.stepper_width(value),
        Control::Open { label, .. } => kit.button_width(label, ButtonKind::Normal, 28.0),
        _ => 0.0,
    }
}

fn draw_row(kit: &mut Kit<'_>, row: &Row, rect: Rect) -> Option<Action> {
    let control = rect.right() - 28.0;
    let y = rect.center().y;
    let name_color = if row.off { TEXT_3 } else { TEXT };
    let tag = row.next_stream.then_some("Next stream");
    let sub = (!row.sub.is_empty()).then_some((row.sub.as_str(), TEXT_2));
    let left = rect.left() + 28.0;
    let control_width = control_width(kit, &row.control);
    let name = Text::new(row.name, 30.0).color(name_color);
    let name = if control_width > 0.0 {
        name.max_width(control - control_width - 24.0 - left)
    } else {
        name
    };
    row_text(kit, rect, left, name, tag, sub);
    let id = Id::unique(("setting", row.name));
    match &row.control {
        Control::Segments {
            options,
            selected,
            small,
            choice,
        } => {
            let options: Vec<(&str, bool)> = options
                .iter()
                .map(|(label, available)| (label.as_str(), *available))
                .collect();
            let segments = Segments {
                options: &options,
                selected: *selected,
                small: *small,
                enabled: !row.off,
            };
            let index = kit.segmented(control, y, &segments, id)?;
            Some(Action::Choose(choice.clone(), index))
        }
        Control::Stepper {
            value,
            can_step,
            step,
        } => {
            let steps = kit.stepper(control, y, value, *can_step, !row.off, id)?;
            Some(Action::Step(*step, steps))
        }
        Control::StepperWithDefault {
            value,
            can_step,
            setting,
            default,
            can_reset,
        } => {
            let steps = kit.stepper(control, y, value, *can_step, !row.off, id);
            let width = kit.button_width(default, ButtonKind::Normal, 28.0);
            let button = Rect::from_min_size(
                pos2(control - kit.stepper_width(value) - 16.0 - width, y - 36.0),
                vec2(width, 72.0),
            );
            let reset = *can_reset
                && kit.button(
                    button,
                    default,
                    ButtonKind::Normal,
                    !row.off,
                    id.with("default"),
                );
            if reset {
                Some(Action::UseDefault(*setting))
            } else {
                steps.map(|steps| Action::Step(Step::Setting(*setting), steps))
            }
        }
        Control::Switch { on, toggle } => kit
            .switch(control, y, *on, !row.off, id)
            .then_some(Action::Toggle(*toggle, !*on)),
        Control::Value(value) => {
            kit.text(
                pos2(control, y),
                Align2::RIGHT_CENTER,
                Text::new(value, 28.0).color(TEXT),
            );
            None
        }
        Control::Open { label, page } => {
            let width = kit.button_width(label, ButtonKind::Normal, 28.0);
            let button = Rect::from_min_size(pos2(control - width, y - 36.0), vec2(width, 72.0));
            kit.button(button, label, ButtonKind::Normal, !row.off, id)
                .then_some(Action::Open(*page))
        }
    }
}

// Settings.

pub(super) fn settings(kit: &mut Kit<'_>, lobby: &mut Lobby) {
    if lobby.is_streaming() {
        if back_header(kit, "Menu", "Settings") {
            lobby.back();
            return;
        }
        if advanced_button(kit) {
            lobby.show_page(Page::Advanced);
        }
    } else {
        tab_header(kit, lobby, Page::Settings);
    }
    let groups = settings_rows(lobby);
    let (_, action) = draw_groups(kit, &groups, HEADER + 24.0, SIDE, RIGHT);
    if let Some(action) = action {
        apply(lobby, action);
    }
}

/// `millihertz` in whole hertz, as the lobby shows rates.
pub(super) fn hertz(millihertz: u32) -> String {
    format!("{} Hz", (millihertz + 500) / 1000)
}

/// The refresh rate row: the rates the runtime can switch to, or the rate
/// the display shows and where it is set.
fn refresh_row(lobby: &Lobby) -> Row {
    let rates = lobby.refresh_rates();
    let shown = lobby
        .display_refresh_millihertz()
        .or(lobby.choices().refresh_millihertz);
    if rates.is_empty() {
        let runtime = lobby.headset().runtime_name.as_str();
        let sub = if runtime.starts_with("SteamVR") {
            "Set in SteamVR\u{2019}s settings for kestrel-client".to_owned()
        } else if runtime.is_empty() {
            "Set by the headset\u{2019}s runtime".to_owned()
        } else {
            format!("Set by {runtime}")
        };
        return Row {
            name: "Refresh rate",
            next_stream: false,
            sub,
            off: false,
            control: Control::Value(shown.map_or_else(|| "\u{2013}".to_owned(), hertz)),
        };
    }
    let reason = lobby.refresh_rate_reason();
    Row {
        name: "Refresh rate",
        next_stream: false,
        off: reason.is_some(),
        sub: reason.unwrap_or_default(),
        control: Control::Segments {
            options: rates.iter().map(|rate| (hertz(*rate), true)).collect(),
            selected: shown.and_then(|shown| {
                rates
                    .iter()
                    .position(|rate| feedback::same_refresh_rate(*rate, shown))
            }),
            small: false,
            choice: Choice::Refresh(rates),
        },
    }
}

/// What the eye size row calls the runtime.
fn runtime_label(lobby: &Lobby) -> &str {
    let runtime = lobby.headset().runtime_name.as_str();
    if runtime.starts_with("SteamVR") {
        "SteamVR"
    } else if runtime.is_empty() {
        "the runtime"
    } else {
        runtime
    }
}

fn settings_rows(lobby: &Lobby) -> Vec<(&'static str, Vec<Row>)> {
    let prefs = lobby.prefs();
    let passthrough = lobby.headset().passthrough;
    vec![
        (
            "Stream",
            vec![
                refresh_row(lobby),
                bitrate_row(lobby),
                Row {
                    name: "Microphone",
                    next_stream: true,
                    sub: "Also turn on Headset Microphone in the PC\u{2019}s settings".to_owned(),
                    off: false,
                    control: Control::Switch {
                        on: prefs.microphone,
                        toggle: Toggle::Microphone,
                    },
                },
            ],
        ),
        (
            "Headset",
            vec![Row {
                name: "Passthrough",
                next_stream: false,
                sub: if passthrough {
                    "Show the room behind this panel"
                } else {
                    "This headset\u{2019}s runtime cannot show the room"
                }
                .to_owned(),
                off: !passthrough,
                control: Control::Switch {
                    on: prefs.passthrough && passthrough,
                    toggle: Toggle::Passthrough,
                },
            }],
        ),
    ]
}

/// The bitrate: the PC's default until one is chosen here, held to the
/// PC's limit during a stream.
fn bitrate_row(lobby: &Lobby) -> Row {
    let bitrate = lobby.effective().bitrate_bps.unwrap_or(0);
    let chosen = lobby.choices().bitrate_bps.is_some();
    let limit = lobby.bitrate_limit();
    Row {
        name: "Bitrate",
        next_stream: false,
        sub: match limit {
            Some((pc, most)) => {
                format!("{pc} allows at most {}.", mbits(most))
            }
            None if chosen => "For each eye. The most in adaptive mode.".to_owned(),
            None => "For each eye. The PC\u{2019}s default.".to_owned(),
        },
        off: false,
        control: Control::StepperWithDefault {
            value: mbits(bitrate),
            can_step: [
                bitrate > *BITRATES_BPS.start(),
                bitrate < *BITRATES_BPS.end() && limit.is_none(),
            ],
            setting: Setting::Bitrate,
            default: "PC Default",
            can_reset: chosen,
        },
    }
}

fn mbits(bps: u64) -> String {
    format!("{} Mbit/s", bps / 1_000_000)
}

fn percent(share: Option<Thousandths>) -> String {
    format!("{}%", share.map_or(0, |share| share.0) / 10)
}

// Advanced.

pub(super) fn advanced(kit: &mut Kit<'_>, lobby: &mut Lobby, state: &mut ScreenState) {
    if back_header(kit, "Settings", "Advanced") {
        lobby.back();
        return;
    }
    let groups = advanced_rows(lobby);
    let right = PANEL.x - 72.0;
    let view = Rect::from_x_y_ranges(0.0..=PANEL.x, HEADER..=PANEL.y);
    let content_height = 28.0 + groups_height(&groups) + 30.0 + 72.0 + 40.0;
    let max_scroll = (content_height - view.height()).max(0.0);
    state.scroll = state.scroll.clamp(0.0, max_scroll);
    let offset = state.scroll;

    let action = kit.clipped(view, |kit| {
        let (bottom, action) = draw_groups(kit, &groups, HEADER + 28.0 - offset, SIDE, right);
        let label = "Reset Advanced Settings";
        let width = kit.button_width(label, ButtonKind::Normal, 36.0);
        let reset = Rect::from_min_size(pos2(right - width, bottom + 30.0), vec2(width, 72.0));
        let reset = kit.button(reset, label, ButtonKind::Normal, true, Id::unique("reset"));
        if reset { Some(Action::Reset) } else { action }
    });
    scroll_edges(kit, view, offset, max_scroll, content_height);
    if let Some(action) = action {
        apply(lobby, action);
    }
}

/// Fades where the page goes on past the view, and the scroll bar.
fn scroll_edges(kit: &Kit<'_>, view: Rect, offset: f32, max_scroll: f32, content_height: f32) {
    if offset > 0.0 {
        kit.gradient(
            Rect::from_x_y_ranges(view.x_range(), view.top()..=view.top() + 28.0),
            SURFACE,
            Color32::TRANSPARENT,
        );
    }
    if offset < max_scroll {
        // The fade stops short of the rounded corners, which the panel's
        // fill then covers.
        kit.gradient(
            Rect::from_x_y_ranges(view.x_range(), view.bottom() - 90.0..=view.bottom() - 36.0),
            Color32::TRANSPARENT,
            SURFACE,
        );
        kit.fill(
            Rect::from_x_y_ranges(view.x_range(), view.bottom() - 36.0..=view.bottom()),
            egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: 36,
                se: 36,
            },
            SURFACE,
        );
    }
    if max_scroll > 0.0 {
        let track = view.height() - 20.0;
        let bar = Rect::from_min_size(
            pos2(
                view.right() - 14.0 - 12.0,
                view.top() + 10.0 + track * offset / content_height,
            ),
            vec2(12.0, track * view.height() / content_height),
        );
        kit.fill(bar, 6, SCROLLBAR);
    }
}

fn advanced_rows(lobby: &Lobby) -> Vec<(&'static str, Vec<Row>)> {
    vec![
        ("Video", video_rows(lobby)),
        ("Bitrate", bitrate_rows(lobby)),
        ("Network", network_rows(lobby)),
        ("Audio", vec![audio_row(lobby)]),
        ("Headset", vec![performance_row(lobby)]),
    ]
}

fn video_rows(lobby: &Lobby) -> Vec<Row> {
    let headset = lobby.headset();
    let pc = lobby.settings_pc();
    let shared = pc.map_or(headset.codecs, |(_, _, codecs)| codecs & headset.codecs);
    let names = [
        (CodecSet::H264, "H.264"),
        (CodecSet::H265, "H.265"),
        (CodecSet::AV1, "AV1"),
    ];
    let usable: Vec<&str> = names
        .iter()
        .filter(|(codec, _)| shared.contains(*codec))
        .map(|(_, name)| *name)
        .collect();
    let codec_sub = match (pc, usable.as_slice()) {
        (Some((name, _, _)), [only]) => format!("{name} supports only {only}"),
        (Some((name, _, _)), list) => format!("{name} supports {}", list.join(" and ")),
        (None, list) => format!("This headset decodes {}", list.join(" and ")),
    };
    let codec = lobby.choices().codec;
    vec![
        Row {
            name: "Codec",
            next_stream: true,
            sub: codec_sub,
            off: false,
            control: Control::Segments {
                options: vec![
                    ("Automatic".to_owned(), true),
                    ("H.264".to_owned(), shared.contains(CodecSet::H264)),
                    ("H.265".to_owned(), shared.contains(CodecSet::H265)),
                    ("AV1".to_owned(), shared.contains(CodecSet::AV1)),
                ],
                selected: Some(match codec {
                    Some(Codec::H264) => 1,
                    Some(Codec::H265 | Codec::H265TenBit) => 2,
                    Some(Codec::Av1 | Codec::Av1TenBit) => 3,
                    None => 0,
                }),
                small: true,
                choice: Choice::Codec,
            },
        },
        ten_bit_row(lobby),
        eye_size_row(lobby),
        foveation_row(lobby),
        region_row(lobby),
    ]
}

/// The bit depth. The row is dimmed and shows Off where this headset or
/// the PC has no 10-bit codec.
fn ten_bit_row(lobby: &Lobby) -> Row {
    let ten_bit = CodecSet::H265_10BIT | CodecSet::AV1_10BIT;
    let reason = if lobby.headset().ten_bit_failed {
        Some("10-bit failed on this headset, so it streams 8-bit".to_owned())
    } else if lobby.headset().codecs.intersects(ten_bit) {
        lobby
            .settings_pc()
            .filter(|(_, _, codecs)| !codecs.intersects(ten_bit))
            .map(|(name, _, _)| format!("{name} streams 8-bit only"))
    } else {
        Some("This headset cannot play 10-bit video".to_owned())
    };
    let chosen = if reason.is_some() {
        TenBit::Off
    } else {
        lobby.ten_bit()
    };
    Row {
        name: "10-bit color",
        next_stream: true,
        off: reason.is_some(),
        sub: reason.unwrap_or_else(|| "Less banding in the video\u{2019}s gradients".to_owned()),
        control: Control::Segments {
            options: TEN_BIT
                .iter()
                .map(|(label, _)| ((*label).to_owned(), true))
                .collect(),
            selected: TEN_BIT.iter().position(|(_, ten_bit)| *ten_bit == chosen),
            small: true,
            choice: Choice::TenBit,
        },
    }
}

/// The foveation region: its size and whether it follows the eyes, and
/// the button to the calibration.
fn region_row(lobby: &Lobby) -> Row {
    let reason = lobby.unsupported_reason(Setting::Fovea);
    Row {
        name: "Foveation region",
        next_stream: false,
        off: reason.is_some(),
        sub: reason.unwrap_or_else(|| {
            format!(
                "{} at full detail. {}",
                region_percent(fovea(lobby)),
                eye_tracking_text(&lobby.eye_tracking())
            )
        }),
        control: Control::Open {
            label: "Adjust",
            page: Page::Calibration,
        },
    }
}

/// The band's reach in effect, in thousandths of the eye.
fn fovea(lobby: &Lobby) -> u16 {
    lobby
        .effective()
        .fovea
        .map_or(kestrel_foveation::DEFAULT_FOVEA, |fovea| fovea.0)
}

/// A band reaching `fovea` thousandths to each side, as the share of the
/// view's width and height it covers.
fn region_percent(fovea: u16) -> String {
    format!("{}%", 2 * fovea / 10)
}

fn eye_tracking_text(tracking: &EyeTracking) -> String {
    match tracking {
        EyeTracking::On => "Eye tracking: on".to_owned(),
        EyeTracking::Available => "Eye tracking: available".to_owned(),
        EyeTracking::Unavailable => "Eye tracking: not available on this headset".to_owned(),
        EyeTracking::NeedsNewerPc(pc) => format!("Eye tracking needs a newer KestrelVR on {pc}"),
    }
}

// Foveation region.

/// The calibration: the band's size and the fixed gaze, while the headset
/// shows the band in the stream.
pub(super) fn foveation_region(kit: &mut Kit<'_>, lobby: &mut Lobby) {
    if back_header(kit, "Advanced", "Foveation Region") {
        lobby.back();
        return;
    }
    let instruction_bottom = paragraph(
        kit,
        HEADER + 24.0,
        "Look at the dot, then change the size until the shaded area covers what you see sharply.",
        format(28.0, Weight::Regular, TEXT, 1.3),
    );
    let status_bottom = paragraph(
        kit,
        instruction_bottom + 8.0,
        &region_status(lobby),
        format(24.0, Weight::Regular, TEXT_2, 1.3),
    );
    let groups = [("Region", region_rows(lobby))];
    let (bottom, action) = draw_groups(kit, &groups, status_bottom + 24.0, SIDE, RIGHT);
    let label = "Reset";
    let button_width = kit.button_width(label, ButtonKind::Normal, 36.0);
    let reset = Rect::from_min_size(
        pos2(RIGHT - button_width, bottom + 24.0),
        vec2(button_width, 72.0),
    );
    let choices = lobby.choices();
    let chosen = choices.fovea.is_some() || choices.fixed_gaze.is_some();
    let reset = kit.button(
        reset,
        label,
        ButtonKind::Normal,
        chosen,
        Id::unique("reset region"),
    );
    if let Some(action) = if reset {
        Some(Action::ResetRegion)
    } else {
        action
    } {
        apply(lobby, action);
    }
}

/// Draws `text` from `top` across the page, wrapped, and returns its
/// bottom.
fn paragraph(kit: &Kit<'_>, top: f32, text: &str, format: TextFormat) -> f32 {
    let color = format.color;
    let mut job = LayoutJob::default();
    job.append(text, 0.0, format);
    job.wrap.max_width = RIGHT - SIDE - 16.0;
    let galley = kit.painter().layout_job(job);
    let bottom = top + galley.size().y;
    kit.painter().galley(pos2(SIDE + 8.0, top), galley, color);
    bottom
}

/// What the calibration can show now, and where the band is.
fn region_status(lobby: &Lobby) -> String {
    let tracking = lobby.eye_tracking();
    if !lobby.is_streaming() {
        return format!(
            "{}. Start a stream to see the region. Changes here apply to the next stream.",
            eye_tracking_text(&tracking)
        );
    }
    if lobby.fovea_limit().is_none() {
        return "This stream has no foveated encoding. Choose Light, Medium or Strong under \
                Foveated encoding, then start a new stream to see the region."
            .to_owned();
    }
    match tracking {
        EyeTracking::On => "Eye tracking: on. In the stream the region follows your eyes. While \
                            this page is open, it stays at the fixed center set below."
            .to_owned(),
        EyeTracking::NeedsNewerPc(pc) => {
            format!("{pc} needs a newer KestrelVR to follow your eyes or change the region.")
        }
        EyeTracking::Unavailable | EyeTracking::Available => {
            "Eye tracking: not available on this headset. The region stays at the fixed center \
             set below."
                .to_owned()
        }
    }
}

fn region_rows(lobby: &Lobby) -> Vec<Row> {
    let reason = lobby.unsupported_reason(Setting::Fovea);
    let off = reason.is_some();
    let fovea = fovea(lobby);
    let limit = lobby
        .fovea_limit()
        .map(|limit| limit.0.clamp(*FOVEA_RANGE.start(), *FOVEA_RANGE.end()));
    let high = limit.unwrap_or(*FOVEA_RANGE.end());
    let chosen = lobby.choices().fovea.map(|fovea| fovea.0);
    let size_sub = match (limit, lobby.foveation_share()) {
        (Some(limit), share)
            if limit < *FOVEA_RANGE.end() && (fovea >= limit || chosen > Some(limit)) =>
        {
            let name = FOVEATION
                .iter()
                .find(|(_, level)| *level == share)
                .map_or_else(
                    || format!("{}%", share.0 / 10),
                    |(name, _)| (*name).to_owned(),
                );
            format!(
                "{name} foveated encoding fits at most {} of the view",
                region_percent(limit)
            )
        }
        _ => "Of the view\u{2019}s width and height, at full detail".to_owned(),
    };
    let gaze = lobby.effective().fixed_gaze.unwrap_or_default();
    let max = MAX_GAZE_OFFSET;
    vec![
        Row {
            name: "Size",
            next_stream: false,
            off,
            sub: reason.clone().unwrap_or(size_sub),
            control: Control::Stepper {
                value: region_percent(fovea.min(high)),
                can_step: [fovea > *FOVEA_RANGE.start(), fovea < high],
                step: Step::Setting(Setting::Fovea),
            },
        },
        Row {
            name: "Up and down",
            next_stream: false,
            off,
            sub: reason.unwrap_or_else(|| "Where the region sits without eye tracking".to_owned()),
            control: Control::Stepper {
                value: angle_text(gaze.up, "up", "down"),
                can_step: [gaze.up > -max, gaze.up < max],
                step: Step::FixedGaze(GazeAxis::Up),
            },
        },
        Row {
            name: "Left and right",
            next_stream: false,
            off,
            sub: String::new(),
            control: Control::Stepper {
                value: angle_text(gaze.right, "right", "left"),
                can_step: [gaze.right > -max, gaze.right < max],
                step: Step::FixedGaze(GazeAxis::Right),
            },
        },
    ]
}

/// `decidegrees` from straight ahead in whole degrees, toward `positive`
/// or `negative`.
fn angle_text(decidegrees: i16, positive: &str, negative: &str) -> String {
    let degrees = (decidegrees.unsigned_abs() + 5) / 10;
    match decidegrees.signum() {
        _ if degrees == 0 => "0\u{b0}".to_owned(),
        1 => format!("{degrees}\u{b0} {positive}"),
        _ => format!("{degrees}\u{b0} {negative}"),
    }
}

/// The foveation choices: their names and the share each asks for.
const FOVEATION: [(&str, Thousandths); 4] = [
    ("Off", Thousandths::ONE),
    ("Light", Thousandths(Level::Light.thousandths())),
    ("Medium", Thousandths(Level::Medium.thousandths())),
    ("Strong", Thousandths(Level::Strong.thousandths())),
];

/// Foveated encoding: which of [`FOVEATION`] the next stream asks for.
fn foveation_row(lobby: &Lobby) -> Row {
    let chosen = lobby.choices().foveation.unwrap_or(DEFAULT_FOVEATION);
    let reason = lobby.unsupported_reason(Setting::Foveation);
    Row {
        name: "Foveated encoding",
        next_stream: true,
        off: reason.is_some(),
        sub: reason.unwrap_or_else(|| "Encodes the edges at lower resolution".to_owned()),
        control: Control::Segments {
            options: FOVEATION
                .iter()
                .map(|(label, _)| ((*label).to_owned(), true))
                .collect(),
            selected: FOVEATION.iter().position(|(_, share)| *share == chosen),
            small: true,
            choice: Choice::Foveation,
        },
    }
}

/// The eye size: its pixels per eye, as a share of the base, and the PC's
/// limit when its encoder streamed less than the headset asked for.
fn eye_size_row(lobby: &Lobby) -> Row {
    let eye = lobby.eye_size();
    let percent = lobby.eye_percent();
    let (default, at_base, of_base) = match lobby.headset().eye_base.source {
        EyeBaseSource::Panel => (
            "Native",
            "The panel\u{2019}s native size".to_owned(),
            "the panel\u{2019}s native size",
        ),
        EyeBaseSource::Runtime => (
            "Recommended",
            format!("Recommended by {}", runtime_label(lobby)),
            "the recommended size",
        ),
    };
    let sub = match lobby.eye_size_limit() {
        Some((pc, limit)) => format!(
            "{pc} encodes at most {} \u{d7} {}",
            limit.width, limit.height
        ),
        None if percent == 100 => at_base,
        None => format!("{percent}% of {of_base}"),
    };
    Row {
        name: "Eye resolution",
        next_stream: true,
        sub,
        off: false,
        control: Control::StepperWithDefault {
            value: format!("{} \u{d7} {}", eye.width, eye.height),
            can_step: [
                percent > *EYE_PERCENTS.start(),
                percent < *EYE_PERCENTS.end(),
            ],
            setting: Setting::EyeSize,
            default,
            can_reset: lobby.choices().view_size.is_some(),
        },
    }
}

fn bitrate_rows(lobby: &Lobby) -> Vec<Row> {
    let effective = lobby.effective();
    let adaptive = effective.bitrate_mode != Some(BitrateMode::Fixed);
    let least = effective.min_bitrate_bps.unwrap_or(0);
    let most = effective.bitrate_bps.unwrap_or(u64::MAX);
    let reason = lobby
        .unsupported_reason(Setting::MinBitrate)
        .or_else(|| (!adaptive).then(|| "Adaptive mode only".to_owned()));
    vec![
        Row {
            name: "Mode",
            next_stream: false,
            sub: "Adaptive lowers the bitrate when the network slows down".to_owned(),
            off: false,
            control: Control::Segments {
                options: vec![("Adaptive".to_owned(), true), ("Fixed".to_owned(), true)],
                selected: Some(usize::from(!adaptive)),
                small: false,
                choice: Choice::Mode,
            },
        },
        Row {
            name: "Minimum bitrate",
            next_stream: false,
            off: reason.is_some(),
            sub: reason.unwrap_or_else(|| "For each eye".to_owned()),
            control: Control::Stepper {
                value: mbits(least),
                can_step: [
                    least > *MIN_BITRATES_BPS.start(),
                    least < *MIN_BITRATES_BPS.end() && least < most,
                ],
                step: Step::Setting(Setting::MinBitrate),
            },
        },
    ]
}

fn network_rows(lobby: &Lobby) -> Vec<Row> {
    let effective = lobby.effective();
    let row = |name, setting, sub: &str, value: Option<Thousandths>| {
        let reason = lobby.unsupported_reason(setting);
        let current = value.map_or(0, |share| share.0);
        Row {
            name,
            next_stream: false,
            off: reason.is_some(),
            sub: reason.unwrap_or_else(|| sub.to_owned()),
            control: Control::Stepper {
                value: percent(value),
                can_step: [current > 0, current < Thousandths::ONE.0],
                step: Step::Setting(setting),
            },
        }
    };
    vec![
        row(
            "Pacing",
            Setting::Pacing,
            "Spreads each frame out so Wi-Fi drops fewer packets",
            effective.pacing,
        ),
        row(
            "Minimum error correction",
            Setting::MinParity,
            "Extra data that repairs lost packets on a clean network",
            effective.min_parity,
        ),
        row(
            "Maximum error correction",
            Setting::MaxParity,
            "The most repair data sent when packets go missing",
            effective.max_parity,
        ),
    ]
}

fn audio_row(lobby: &Lobby) -> Row {
    let buffer = lobby.prefs().audio_buffer_ms;
    Row {
        name: "Audio buffer",
        next_stream: true,
        sub: "Absorbs Wi-Fi jitter and adds this much delay".to_owned(),
        off: false,
        control: Control::Stepper {
            value: format!("{buffer} ms"),
            can_step: [
                buffer > *AUDIO_BUFFER_MS.start(),
                buffer + AUDIO_BUFFER_STEP_MS <= *AUDIO_BUFFER_MS.end(),
            ],
            step: Step::AudioBuffer,
        },
    }
}

/// The CPU and GPU level the headset runs at, where its runtime takes one.
fn performance_row(lobby: &Lobby) -> Row {
    let available = lobby.headset().performance_levels;
    let chosen = lobby.prefs().performance;
    Row {
        name: "Performance",
        next_stream: false,
        sub: if available {
            "Higher levels run warmer and use more battery"
        } else {
            "This headset\u{2019}s runtime sets its own performance level"
        }
        .to_owned(),
        off: !available,
        control: Control::Segments {
            options: PERFORMANCE
                .iter()
                .map(|(label, _)| ((*label).to_owned(), available))
                .collect(),
            selected: PERFORMANCE
                .iter()
                .position(|(_, performance)| *performance == chosen),
            small: true,
            choice: Choice::Performance,
        },
    }
}

#[cfg(test)]
mod tests {
    use kestrel_client_core::display::EyeBase;
    use kestrel_proto::ViewSize;
    use kestrel_transport::ClientKeys;

    use super::super::super::model::HeadsetInfo;
    use super::super::super::prefs::Prefs;
    use super::*;

    fn lobby(dir: &std::path::Path, rates: Vec<u32>, runtime: &str) -> Lobby {
        lobby_decoding(dir, rates, runtime, CodecSet::H265)
    }

    fn lobby_decoding(
        dir: &std::path::Path,
        rates: Vec<u32>,
        runtime: &str,
        codecs: CodecSet,
    ) -> Lobby {
        let headset = HeadsetInfo {
            eye_base: EyeBase {
                size: ViewSize {
                    width: 2160,
                    height: 2160,
                },
                source: EyeBaseSource::Panel,
            },
            refresh_rates_millihertz: rates,
            runtime_name: runtime.to_owned(),
            codecs,
            passthrough: false,
            performance_levels: false,
            eye_tracking: false,
            ten_bit_failed: false,
        };
        let keys = ClientKeys::open(dir).unwrap();
        Lobby::new(keys, headset, Settings::default(), Prefs::default())
    }

    #[test]
    fn ten_bit_that_failed_is_dimmed() {
        let dir = tempfile::tempdir().unwrap();
        let mut lobby = lobby_decoding(
            dir.path(),
            Vec::new(),
            "",
            CodecSet::H265 | CodecSet::H265_10BIT,
        );
        lobby.ten_bit_failed();
        let row = ten_bit_row(&lobby);
        assert!(row.off);
        assert_eq!(
            row.sub,
            "10-bit failed on this headset, so it streams 8-bit"
        );
        assert_eq!(lobby.headset().codecs, CodecSet::H265);
    }

    #[test]
    fn ten_bit_is_on_or_off_and_off_where_the_headset_cannot_play_it() {
        let dir = tempfile::tempdir().unwrap();
        let selected = |lobby: &Lobby| {
            let row = ten_bit_row(lobby);
            let Control::Segments { selected, .. } = row.control else {
                panic!("expected a choice");
            };
            (row.off, selected)
        };
        let eight = lobby(dir.path(), Vec::new(), "");
        assert_eq!(selected(&eight), (true, Some(1)));
        assert_eq!(
            ten_bit_row(&eight).sub,
            "This headset cannot play 10-bit video"
        );

        let mut ten = lobby_decoding(
            dir.path(),
            Vec::new(),
            "",
            CodecSet::H265 | CodecSet::H265_10BIT,
        );
        assert_eq!(selected(&ten), (false, Some(0)));
        assert_eq!(ten.choices().codec, None);
        apply(&mut ten, Action::Choose(Choice::TenBit, 0));
        assert_eq!(ten.choices().codec, Some(Codec::H265TenBit));
        // Choosing H.265 keeps 10-bit, and Off asks for 8-bit.
        apply(&mut ten, Action::Choose(Choice::Codec, 2));
        assert_eq!(ten.choices().codec, Some(Codec::H265TenBit));
        apply(&mut ten, Action::Choose(Choice::TenBit, 1));
        assert_eq!(ten.choices().codec, Some(Codec::H265));
        assert_eq!(selected(&ten), (false, Some(1)));
    }

    #[test]
    fn several_rates_are_offered_with_the_measured_one_selected() {
        let dir = tempfile::tempdir().unwrap();
        let mut lobby = lobby(dir.path(), vec![72_000, 90_000, 120_000], "Monado");
        lobby.display_period(8_333_333);
        let row = refresh_row(&lobby);
        assert!(!row.next_stream && !row.off);
        let Control::Segments {
            options, selected, ..
        } = row.control
        else {
            panic!("expected a choice of rates");
        };
        let labels: Vec<&str> = options.iter().map(|(label, _)| label.as_str()).collect();
        assert_eq!(labels, ["72 Hz", "90 Hz", "120 Hz"]);
        assert_eq!(selected, Some(2));
    }

    #[test]
    fn a_single_rate_is_shown_with_where_it_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut steamvr = lobby(dir.path(), vec![120_000], "SteamVR/OpenXR");
        let row = refresh_row(&steamvr);
        assert_eq!(
            row.sub,
            "Set in SteamVR\u{2019}s settings for kestrel-client"
        );
        assert!(matches!(&row.control, Control::Value(value) if value == "120 Hz"));
        steamvr.display_period(11_111_111);
        let row = refresh_row(&steamvr);
        assert!(matches!(&row.control, Control::Value(value) if value == "90 Hz"));

        let unknown = lobby(dir.path(), Vec::new(), "");
        let row = refresh_row(&unknown);
        assert_eq!(row.sub, "Set by the headset\u{2019}s runtime");
        assert!(matches!(&row.control, Control::Value(value) if value == "\u{2013}"));

        let other = lobby(dir.path(), Vec::new(), "Monado");
        assert_eq!(refresh_row(&other).sub, "Set by Monado");
    }

    #[test]
    fn the_eye_size_row_names_its_pixels_and_base() {
        let dir = tempfile::tempdir().unwrap();
        let mut panel = lobby(dir.path(), Vec::new(), "SteamVR/OpenXR");
        let row = eye_size_row(&panel);
        assert_eq!(row.sub, "The panel\u{2019}s native size");
        let Control::StepperWithDefault {
            value,
            can_step,
            default,
            can_reset,
            ..
        } = row.control
        else {
            panic!("expected the eye size stepper");
        };
        assert_eq!(value, "2160 \u{d7} 2160");
        assert_eq!(
            (can_step, default, can_reset),
            ([true, true], "Native", false)
        );

        apply(&mut panel, Action::Step(Step::Setting(Setting::EyeSize), 1));
        let row = eye_size_row(&panel);
        assert_eq!(row.sub, "105% of the panel\u{2019}s native size");
        assert!(
            matches!(&row.control, Control::StepperWithDefault { value, can_reset: true, .. } if value == "2272 \u{d7} 2272")
        );
        apply(&mut panel, Action::UseDefault(Setting::EyeSize));
        assert_eq!(panel.choices().view_size, None);

        let mut headset = lobby(dir.path(), Vec::new(), "SteamVR/OpenXR")
            .headset()
            .clone();
        headset.eye_base.source = EyeBaseSource::Runtime;
        let keys = ClientKeys::open(dir.path()).unwrap();
        let mut runtime = Lobby::new(keys, headset, Settings::default(), Prefs::default());
        assert_eq!(eye_size_row(&runtime).sub, "Recommended by SteamVR");
        apply(
            &mut runtime,
            Action::Step(Step::Setting(Setting::EyeSize), -10),
        );
        let row = eye_size_row(&runtime);
        assert_eq!(row.sub, "50% of the recommended size");
        assert!(matches!(
            row.control,
            Control::StepperWithDefault {
                can_step: [false, true],
                default: "Recommended",
                ..
            }
        ));
    }

    #[test]
    fn pc_default_returns_the_bitrate_to_the_pcs() {
        let dir = tempfile::tempdir().unwrap();
        let mut lobby = lobby(dir.path(), Vec::new(), "SteamVR/OpenXR");
        lobby.display_period(8_333_333);
        let row = bitrate_row(&lobby);
        assert_eq!(row.sub, "For each eye. The PC\u{2019}s default.");
        assert!(matches!(
            &row.control,
            Control::StepperWithDefault { value, default: "PC Default", can_reset: false, .. }
                if value == "80 Mbit/s"
        ));

        apply(
            &mut lobby,
            Action::Step(Step::Setting(Setting::Bitrate), -3),
        );
        let row = bitrate_row(&lobby);
        assert_eq!(row.sub, "For each eye. The most in adaptive mode.");
        assert!(matches!(
            &row.control,
            Control::StepperWithDefault { value, can_reset: true, .. } if value == "50 Mbit/s"
        ));

        apply(&mut lobby, Action::UseDefault(Setting::Bitrate));
        assert_eq!(lobby.choices().bitrate_bps, None);
        assert!(matches!(
            &bitrate_row(&lobby).control,
            Control::StepperWithDefault { value, can_reset: false, .. } if value == "80 Mbit/s"
        ));
    }
}
