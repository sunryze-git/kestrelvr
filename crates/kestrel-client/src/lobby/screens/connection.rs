//! Pairing, connecting and the error screens.

use std::time::{Duration, Instant};

use egui::text::LayoutJob;
use egui::{Align2, FontId, Galley, Id, Pos2, Rect, pos2, vec2};

use super::super::kit::{
    ButtonKind, Icon, Kit, LINE, NORMAL_LINE, PANEL, TEXT, TEXT_2, Text, WELL, Weight, font, format,
};
use super::super::model::{Connection, Failure, Lobby, Pc, Retry};
use super::{HEADER, RIGHT, SIDE, back_header};

pub(super) fn pairing(kit: &mut Kit<'_>, lobby: &mut Lobby, now: Instant) {
    let Connection::Pairing {
        pc,
        digits,
        expires,
    } = lobby.connection().clone()
    else {
        return;
    };
    let mut cancel = back_header(kit, "PCs", &format!("Pair with {}", pc.name));

    let foot_top = PANEL.y - 40.0 - 102.0;
    let steps_width = 980.0;
    let mut job = LayoutJob::default();
    let body = format(30.0, Weight::Regular, TEXT, 1.45);
    job.append(
        &format!(
            "On {}, choose Pair\u{a0}a\u{a0}Headset in the KestrelVR dashboard, or run ",
            pc.name
        ),
        0.0,
        body.clone(),
    );
    job.append("kestrel\u{a0}pair", CODE_PADDING, code_format(30.0 * 1.45));
    job.append(".", CODE_PADDING, body.clone());
    let text_left = PANEL.x / 2.0 - steps_width / 2.0 + 44.0 + 10.0;
    let text_width = steps_width - 44.0 - 10.0;
    let first = kit.painter().layout_job({
        let mut job = job.clone();
        job.wrap.max_width = text_width;
        job
    });
    let steps_height = first.size().y + 8.0 + 30.0 * 1.45 + 8.0;
    let block = 148.0 + 44.0 + steps_height;
    let top = HEADER + (foot_top - HEADER - block) / 2.0;

    let wells_width = 6.0 * 112.0 + 5.0 * 14.0 + 34.0 + 14.0;
    let mut x = PANEL.x / 2.0 - wells_width / 2.0;
    for (index, digit) in digits.iter().enumerate() {
        if index == 3 {
            x += 34.0 + 14.0;
        }
        let rect = Rect::from_min_size(pos2(x, top), vec2(112.0, 148.0));
        kit.fill(rect, 20, WELL);
        kit.painter().rect_stroke(
            rect,
            20.0,
            egui::Stroke::new(2.0, LINE),
            egui::StrokeKind::Inside,
        );
        kit.text(
            rect.center(),
            Align2::CENTER_CENTER,
            Text::new(&digit.to_string(), 96.0).bold(),
        );
        x += 112.0 + 14.0;
    }
    let steps_top = top + 148.0 + 44.0;
    let second = kit.painter().layout_job({
        let mut job = LayoutJob::default();
        job.append("Enter this code.", 0.0, body);
        job
    });
    let second_top = steps_top + first.size().y + 8.0;
    for (number, galley, line_top) in [(1, &first, steps_top), (2, &second, second_top)] {
        let row = galley
            .rows
            .first()
            .map_or(Rect::NOTHING, egui::epaint::text::PlacedRow::rect);
        kit.text(
            pos2(text_left - 18.0, line_top + row.center().y),
            Align2::RIGHT_CENTER,
            Text::new(&format!("{number}."), 30.0).color(TEXT_2),
        );
    }
    code_chips(kit, pos2(text_left, steps_top), &first);
    kit.painter()
        .galley(pos2(text_left, steps_top), first, TEXT);
    kit.painter()
        .galley(pos2(text_left, second_top), second, TEXT);

    kit.hline(SIDE..=RIGHT, foot_top, LINE);
    let foot = Rect::from_x_y_ranges(SIDE..=RIGHT, foot_top + 2.0 + 28.0..=foot_top + 102.0);
    let left = expires.saturating_duration_since(now);
    kit.text(
        pos2(SIDE, foot.center().y),
        Align2::LEFT_CENTER,
        Text::new(&format!("Code expires in {}", minutes(left)), 26.0).color(TEXT_2),
    );
    // At 0:00 the next draw waits for the PC's new code or its close.
    if !left.is_zero() {
        kit.repaint_in(Duration::from_millis(u64::from(left.subsec_millis()) + 1));
    }
    let width = kit.button_width("Cancel", ButtonKind::Normal, 36.0);
    let button = Rect::from_min_size(pos2(RIGHT - width, foot.top()), vec2(width, 72.0));
    cancel |= kit.button(
        button,
        "Cancel",
        ButtonKind::Normal,
        true,
        Id::unique("cancel"),
    );
    if cancel {
        lobby.cancel();
    }
}

fn minutes(left: Duration) -> String {
    let seconds = left.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

pub(super) fn connecting(kit: &mut Kit<'_>, lobby: &mut Lobby) {
    let (pc, again) = match lobby.connection() {
        Connection::Connecting { pc, .. } => (pc.clone(), false),
        Connection::Reconnecting { pc, .. } => (pc.clone(), true),
        _ => return,
    };
    let mut cancel = back_header(kit, "PCs", &pc.name);
    let title = if again {
        format!("Reconnecting to {}", pc.name)
    } else {
        format!("Connecting to {}", pc.name)
    };
    let body_height = 30.0 * 1.45;
    let height = 88.0 + 36.0 + 40.0 * NORMAL_LINE + 18.0 + body_height + 48.0 + 72.0;
    let top = state_top(height);
    kit.spinner(Rect::from_center_size(
        pos2(PANEL.x / 2.0, top + 44.0),
        vec2(88.0, 88.0),
    ));
    let title_rect = kit.text(
        pos2(PANEL.x / 2.0, top + 88.0 + 36.0),
        Align2::CENTER_TOP,
        Text::new(&title, 40.0).bold().max_width(TITLE_WIDTH),
    );
    kit.text(
        pos2(
            PANEL.x / 2.0,
            title_rect.bottom() + 18.0 + body_height / 2.0,
        ),
        Align2::CENTER_CENTER,
        Text::new(&pc.address.to_string(), 30.0).color(TEXT_2),
    );
    let width = kit.button_width("Cancel", ButtonKind::Normal, 36.0);
    let button = Rect::from_min_size(
        pos2(
            PANEL.x / 2.0 - width / 2.0,
            title_rect.bottom() + 18.0 + body_height + 48.0,
        ),
        vec2(width, 72.0),
    );
    cancel |= kit.button(
        button,
        "Cancel",
        ButtonKind::Normal,
        true,
        Id::unique("cancel"),
    );
    if cancel {
        lobby.cancel();
    }
}

/// The widest a centred title may be.
const TITLE_WIDTH: f32 = PANEL.x - 2.0 * 80.0;

/// The top of a centred block `height` tall in the content area.
fn state_top(height: f32) -> f32 {
    let (top, bottom) = (HEADER + 36.0, PANEL.y - 72.0);
    top + (bottom - top - height) / 2.0
}

pub(super) fn failed(kit: &mut Kit<'_>, lobby: &mut Lobby) {
    let Connection::Failed { pc, failure } = lobby.connection().clone() else {
        return;
    };
    let back = back_header(kit, "PCs", &pc.name);
    let retry = failure_message(kit, &FailureCopy::new(&pc, &failure));
    if back {
        lobby.back();
    } else if retry {
        lobby.retry();
    }
}

/// What an error screen says.
struct FailureCopy {
    title: String,
    body: String,
    /// Lines of a list of things to check.
    checks: Vec<LayoutJob>,
    /// The button's label.
    action: Option<&'static str>,
}

impl FailureCopy {
    fn new(pc: &Pc, failure: &Failure) -> Self {
        match failure {
            Failure::NotAnswering => Self {
                title: format!("{} is not answering", pc.name),
                body: format!("No reply from {}. On the PC, check that:", pc.address),
                checks: vec![
                    checked(&[
                        ("kestrel status", true),
                        (" shows the server running", false),
                    ]),
                    checked(&[(
                        &format!("The firewall lets in TCP port {}", pc.address.port()),
                        false,
                    )]),
                ],
                action: Some("Try Again"),
            },
            Failure::Refused => Self {
                title: format!("{} refused this headset", pc.name),
                body: format!(
                    "{} has no key for this headset.\nPair again to connect.",
                    pc.name
                ),
                checks: Vec::new(),
                action: Some("Pair Again"),
            },
            Failure::Other { title, body, retry } => Self {
                title: title.clone(),
                body: body.clone(),
                checks: Vec::new(),
                action: retry.map(|retry| match retry {
                    Retry::Connect => "Try Again",
                    Retry::Pair => "Pair Again",
                }),
            },
        }
    }
}

/// The alert, title, body, checks and button of an error screen, centred.
/// Returns whether the button was clicked.
fn failure_message(kit: &mut Kit<'_>, copy: &FailureCopy) -> bool {
    let mut body = LayoutJob::default();
    body.append(&copy.body, 0.0, format(30.0, Weight::Regular, TEXT_2, 1.45));
    body.halign = egui::Align::Center;
    body.wrap.max_width = 900.0;
    let body = kit.painter().layout_job(body);
    let checks: Vec<_> = copy
        .checks
        .iter()
        .map(|job| {
            let mut job = job.clone();
            job.wrap.max_width = 900.0;
            kit.painter().layout_job(job)
        })
        .collect();
    let checks_height = if checks.is_empty() {
        0.0
    } else {
        16.0 + checks.iter().map(|galley| galley.size().y).sum::<f32>()
    };
    let height = 88.0
        + 28.0
        + 40.0 * NORMAL_LINE
        + 18.0
        + body.size().y
        + checks_height
        + copy.action.map_or(0.0, |_| 48.0 + 72.0);
    let top = state_top(height);
    let center = PANEL.x / 2.0;
    kit.icon(
        Rect::from_center_size(pos2(center, top + 44.0), vec2(88.0, 88.0)),
        Icon::Alert,
        TEXT_2,
    );
    let title = kit.text(
        pos2(center, top + 88.0 + 28.0),
        Align2::CENTER_TOP,
        Text::new(&copy.title, 40.0).bold().max_width(TITLE_WIDTH),
    );
    let body_top = title.bottom() + 18.0;
    let mut y = body_top + body.size().y;
    // A centred job lays its rows out around the position's x.
    kit.painter().galley(pos2(center, body_top), body, TEXT_2);
    if !checks.is_empty() {
        y += 16.0;
        let widest = checks
            .iter()
            .map(|galley| galley.size().x)
            .fold(0.0, f32::max);
        // The list is centred with its bullets' 36-pixel indent.
        let left = center + 18.0 - widest / 2.0;
        for galley in checks {
            let line = galley.size().y;
            kit.painter()
                .circle_filled(pos2(left - 22.0, y + line / 2.0), 4.0, TEXT);
            code_chips(kit, pos2(left, y), &galley);
            kit.painter().galley(pos2(left, y), galley, TEXT);
            y += line;
        }
    }
    copy.action.is_some_and(|action| {
        let width = kit.button_width(action, ButtonKind::Primary, 48.0);
        let button = Rect::from_min_size(pos2(center - width / 2.0, y + 48.0), vec2(width, 72.0));
        kit.button(
            button,
            action,
            ButtonKind::Primary,
            true,
            Id::unique("retry"),
        )
    })
}

/// A line of the checks list: plain parts and `code` parts.
fn checked(parts: &[(&str, bool)]) -> LayoutJob {
    let line_height = 30.0 * 1.6;
    let mut job = LayoutJob::default();
    let mut after_code = false;
    for (text, code) in parts {
        let leading_space = if *code || after_code {
            CODE_PADDING
        } else {
            0.0
        };
        let format = if *code {
            code_format(line_height)
        } else {
            format(30.0, Weight::Regular, TEXT, 1.6)
        };
        job.append(text, leading_space, format);
        after_code = *code;
    }
    job
}

/// The space between inline code and its chip's edges.
const CODE_PADDING: f32 = 10.0;

/// Inline code: `DejaVu` Sans Mono at 92% of the text around it.
fn code_font() -> FontId {
    font(27.6, Weight::Mono)
}

/// Inline code in text whose lines are `line_height` pixels tall, centred
/// on the same line.
fn code_format(line_height: f32) -> egui::text::TextFormat {
    egui::text::TextFormat {
        font_id: code_font(),
        color: TEXT,
        line_height: Some(line_height),
        ..egui::text::TextFormat::default()
    }
}

/// Paints the rounded chips behind the inline code of `galley`, which is
/// drawn at `pos`.
fn code_chips(kit: &Kit<'_>, pos: Pos2, galley: &Galley) {
    // Glyphs do not say which section they came from; only the code's
    // font is this tall.
    let code_height = kit
        .painter()
        .fonts_mut(|fonts| fonts.row_height(&code_font()));
    for row in &galley.rows {
        let offset = pos.to_vec2() + row.pos.to_vec2();
        let mut chip: Option<Rect> = None;
        for glyph in &row.glyphs {
            if (glyph.font_height - code_height).abs() < f32::EPSILON {
                let rect = Rect::from_min_size(
                    glyph.pos - vec2(0.0, glyph.font_ascent),
                    vec2(glyph.advance_width, glyph.font_height),
                );
                chip = Some(chip.map_or(rect, |chip| chip.union(rect)));
            } else if let Some(rect) = chip.take() {
                code_chip(kit, rect.translate(offset));
            }
        }
        if let Some(rect) = chip {
            code_chip(kit, rect.translate(offset));
        }
    }
}

fn code_chip(kit: &Kit<'_>, glyphs: Rect) {
    kit.fill(glyphs.expand2(vec2(CODE_PADDING, 2.0)), 8, WELL);
}
