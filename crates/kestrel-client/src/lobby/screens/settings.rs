//! Settings and Advanced: groups of rows, each with a name, an optional
//! "Next stream" tag, a line under it and a control on the right.

use egui::{Align2, Color32, Id, Rect, pos2, vec2};
use kestrel_foveation::Level;
use kestrel_proto::control::{BitrateMode, Codec, CodecSet, Settings, Thousandths};
use kestrel_proto::feedback;

use super::super::kit::{
    ButtonKind, Kit, NORMAL_LINE, PANEL, SCROLLBAR, SURFACE, Segments, TEXT, TEXT_2, TEXT_3, Text,
};
use super::super::model::{
    AUDIO_BUFFER_STEP_MS, BITRATES_BPS, EYE_PERCENTS, Lobby, MIN_BITRATES_BPS, Page,
};
use super::super::prefs::AUDIO_BUFFER_MS;
use super::{
    HEADER, RIGHT, SIDE, ScreenState, TWO_LINES, advanced_button, back_header, group_title, list,
    row_text, tab_header,
};
use crate::display::EyeBaseSource;
use crate::settings::Setting;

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
    /// default.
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
}

/// What choosing a segment sets.
#[derive(Clone)]
enum Choice {
    Refresh(Vec<u32>),
    Codec,
    Foveation,
    Mode,
}

#[derive(Clone, Copy)]
enum Step {
    Setting(Setting),
    AudioBuffer,
}

#[derive(Clone, Copy)]
enum Toggle {
    Microphone,
    Passthrough,
    TenBit,
}

/// What the user did on a settings page.
enum Action {
    Choose(Choice, usize),
    Step(Step, i32),
    Toggle(Toggle, bool),
    UseDefault(Setting),
    Reset,
}

fn apply(lobby: &mut Lobby, action: Action) {
    match action {
        Action::Choose(Choice::Refresh(rates), index) => lobby.choose_refresh_rate(rates[index]),
        Action::Choose(Choice::Codec, index) => {
            lobby.choose_codec(
                [None, Some(Codec::H264), Some(Codec::H265), Some(Codec::Av1)][index],
            );
        }
        Action::Choose(Choice::Foveation, index) => lobby.choose_foveation(FOVEATION[index].1),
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
        Action::Toggle(Toggle::Microphone, on) => lobby.set_microphone(on),
        Action::Toggle(Toggle::Passthrough, on) => lobby.set_passthrough(on),
        Action::Toggle(Toggle::TenBit, on) => lobby.choose_ten_bit(on),
        Action::UseDefault(Setting::Bitrate) => lobby.use_pc_bitrate(),
        Action::UseDefault(Setting::EyeSize) => lobby.choose_eye_percent(100),
        Action::UseDefault(_) => {}
        Action::Reset => lobby.reset_advanced(),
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

fn draw_row(kit: &mut Kit<'_>, row: &Row, rect: Rect) -> Option<Action> {
    let control = rect.right() - 28.0;
    let y = rect.center().y;
    let name_color = if row.off { TEXT_3 } else { TEXT };
    let tag = row.next_stream.then_some("Next stream");
    let sub = (!row.sub.is_empty()).then_some((row.sub.as_str(), TEXT_2));
    let left = rect.left() + 28.0;
    let control_width = match &row.control {
        Control::StepperWithDefault { value, default, .. } => {
            kit.stepper_width(value) + 16.0 + kit.button_width(default, ButtonKind::Normal, 28.0)
        }
        _ => 0.0,
    };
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
            let reset = kit.button(
                button,
                default,
                ButtonKind::Normal,
                *can_reset && !row.off,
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
                    sub: "Headset Microphone must also be on in the PC\u{2019}s settings"
                        .to_owned(),
                    off: false,
                    control: Control::Switch {
                        on: prefs.microphone,
                        toggle: Toggle::Microphone,
                    },
                },
            ],
        ),
        (
            "Lobby",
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
    let ten_bit = CodecSet::H265_10BIT | CodecSet::AV1_10BIT;
    let ten_bit_reason = if headset.codecs.intersects(ten_bit) {
        pc.filter(|(_, _, codecs)| !codecs.intersects(ten_bit))
            .map(|(name, _, _)| format!("{name} has no 10-bit codec"))
    } else {
        Some("This headset has no 10-bit decoder".to_owned())
    };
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
        Row {
            name: "10-bit color",
            next_stream: true,
            off: ten_bit_reason.is_some(),
            sub: ten_bit_reason.unwrap_or_default(),
            control: Control::Switch {
                on: matches!(codec, Some(Codec::H265TenBit | Codec::Av1TenBit)),
                toggle: Toggle::TenBit,
            },
        },
        eye_size_row(lobby),
        foveation_row(lobby),
    ]
}

/// The foveation choices: their names and the share each asks for.
const FOVEATION: [(&str, Option<Thousandths>); 4] = [
    ("Automatic", None),
    ("Off", Some(Thousandths::ONE)),
    ("Light", Some(Thousandths(Level::Light.thousandths()))),
    ("Strong", Some(Thousandths(Level::Strong.thousandths()))),
];

/// Foveated encoding: which of [`FOVEATION`] the next stream asks for.
/// Under Automatic the line says what the PC streams now.
fn foveation_row(lobby: &Lobby) -> Row {
    let chosen = lobby.choices().foveation;
    let reason = lobby.unsupported_reason(Setting::Foveation);
    let streamed =
        lobby
            .settings_pc()
            .zip(lobby.streamed_foveation())
            .map(|((name, _, _), share)| {
                match FOVEATION.iter().find(|(_, level)| *level == Some(share)) {
                    Some((label, _)) if share < Thousandths::ONE => {
                        format!("{name} streams {label}")
                    }
                    _ if share < Thousandths::ONE => format!("{name} streams {}%", share.0 / 10),
                    _ => format!("{name} streams without foveation"),
                }
            });
    let sub = reason.clone().unwrap_or_else(|| match (chosen, streamed) {
        (None, Some(streamed)) => streamed,
        _ => "Encodes the edges at lower resolution so the center gets more bits".to_owned(),
    });
    Row {
        name: "Foveated encoding",
        next_stream: true,
        off: reason.is_some(),
        sub,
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
            "Share of the frame interval used to send each frame",
            effective.pacing,
        ),
        row(
            "Minimum error correction",
            Setting::MinParity,
            "Parity per data shard, sent when there is no loss",
            effective.min_parity,
        ),
        row(
            "Maximum error correction",
            Setting::MaxParity,
            "Parity per data shard, sent at high loss",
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

#[cfg(test)]
mod tests {
    use kestrel_proto::ViewSize;
    use kestrel_transport::ClientKeys;

    use super::super::super::model::HeadsetInfo;
    use super::super::super::prefs::Prefs;
    use super::*;
    use crate::display::EyeBase;

    fn lobby(dir: &std::path::Path, rates: Vec<u32>, runtime: &str) -> Lobby {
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
            codecs: CodecSet::H265,
            passthrough: false,
        };
        let keys = ClientKeys::open(dir).unwrap();
        Lobby::new(keys, headset, Settings::default(), Prefs::default())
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
