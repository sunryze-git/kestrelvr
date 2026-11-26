//! Add Manually: an address typed on the panel's number pad.

use egui::{Align2, Id, Pos2, Rect, pos2, vec2};

use super::super::address::{DEFAULT_PORT, Field, Key};
use super::super::kit::{
    ACCENT_TEXT, BUTTON, BUTTON_HOVER, ButtonKind, EDGE, ERROR, ERROR_TEXT, Icon, Kit, NORMAL_LINE,
    TEXT, TEXT_2, Text, WELL,
};
use super::super::model::Lobby;
use super::{HEADER, RIGHT, SIDE, back_header};

/// The height of a key on the number pad, and the distance from one row's
/// top to the next.
const KEY_HEIGHT: f32 = 100.0;
const PAD_PITCH: f32 = 114.0;

/// The number pad's keys, row by row.
const KEYS: [(Key, &str); 14] = [
    (Key::Digit(1), "1"),
    (Key::Digit(2), "2"),
    (Key::Digit(3), "3"),
    (Key::Digit(4), "4"),
    (Key::Digit(5), "5"),
    (Key::Digit(6), "6"),
    (Key::Digit(7), "7"),
    (Key::Digit(8), "8"),
    (Key::Digit(9), "9"),
    (Key::Dot, "."),
    (Key::Digit(0), "0"),
    (Key::Backspace, ""),
    (Key::Clear, "Clear"),
    (Key::NextField, "Next Field"),
];

pub(super) fn add_manually(kit: &mut Kit<'_>, lobby: &mut Lobby) {
    if back_header(kit, "PCs", "Add Manually") {
        lobby.back();
        return;
    }
    let form = lobby.form().clone();
    let error = form.error();
    let top = HEADER + 40.0;
    let pad_left = RIGHT - (3.0 * 132.0 + 2.0 * 14.0);
    let form_right = pad_left - 56.0;
    let port_width = 240.0;
    let field_top = top + 26.0 * NORMAL_LINE + 12.0;
    let ip_rect = Rect::from_min_max(
        pos2(SIDE, field_top),
        pos2(form_right - port_width - 24.0, field_top + 96.0),
    );
    let port_rect = Rect::from_min_size(
        pos2(form_right - port_width, field_top),
        vec2(port_width, 96.0),
    );
    let mut focus = None;
    for (field, rect, label, text) in [
        (Field::Ip, ip_rect, "IP address", &form.ip),
        (Field::Port, port_rect, "Port", &form.port),
    ] {
        let wrong = error.is_some_and(|error| error.field() == field);
        if address_field(kit, rect, label, text, form.focus == field, wrong) {
            focus = Some(field);
        }
    }
    let note_top = ip_rect.bottom() + 14.0;
    let default_port = format!("Default: {DEFAULT_PORT}");
    let (note_left, note) = match error {
        Some(error) => (SIDE, Text::new(error.message(), 24.0).color(ERROR_TEXT)),
        None => (
            port_rect.left(),
            Text::new(&default_port, 24.0).color(TEXT_2),
        ),
    };
    kit.text(pos2(note_left + 8.0, note_top), Align2::LEFT_TOP, note);
    // Connect spans the form, level with the number pad's last row.
    let connect = Rect::from_min_max(
        pos2(SIDE, top + 4.0 * PAD_PITCH),
        pos2(form_right, top + 4.0 * PAD_PITCH + KEY_HEIGHT),
    );
    let connect = kit.button(
        connect,
        "Connect",
        ButtonKind::Primary,
        form.address().is_some(),
        Id::unique("connect manually"),
    );
    let pressed = number_pad(kit, pos2(pad_left, top));
    if let Some(field) = focus {
        lobby.focus(field);
    }
    if let Some(key) = pressed {
        lobby.press_key(key);
    }
    if connect {
        lobby.connect_manually();
    }
}

/// One field of the form with its label above it. Returns whether it was
/// clicked to take the focus.
fn address_field(
    kit: &mut Kit<'_>,
    rect: Rect,
    label: &str,
    text: &str,
    focused: bool,
    wrong: bool,
) -> bool {
    kit.text(
        pos2(rect.left() + 8.0, rect.top() - 12.0),
        Align2::LEFT_BOTTOM,
        Text::new(label, 26.0)
            .bold()
            .color(if focused { TEXT } else { TEXT_2 }),
    );
    let response = kit.interact(rect, Id::unique(("field", label)), !focused);
    kit.fill(rect, 20, WELL);
    let (border, width) = match (wrong, focused) {
        (true, _) => (ERROR, 3.0),
        (false, true) => (ACCENT_TEXT, 3.0),
        (false, false) => (EDGE, 2.0),
    };
    kit.painter().rect_stroke(
        rect,
        20.0,
        egui::Stroke::new(width, border),
        egui::StrokeKind::Inside,
    );
    let text_rect = kit.text(
        pos2(rect.left() + 28.0, rect.center().y),
        Align2::LEFT_CENTER,
        Text::new(text, 40.0),
    );
    if focused {
        let caret = Rect::from_min_size(
            pos2(text_rect.right() + 3.0, rect.center().y - 23.0),
            vec2(3.0, 46.0),
        );
        kit.fill(caret, 0, if wrong { ERROR } else { ACCENT_TEXT });
    }
    if response.as_ref().is_some_and(egui::Response::hovered) {
        kit.hover_outline(rect, 20.0);
    }
    response.is_some_and(|response| response.clicked())
}

/// The number pad with its top left at `origin`. Returns the key pressed.
fn number_pad(kit: &mut Kit<'_>, origin: Pos2) -> Option<Key> {
    let mut pressed = None;
    for (index, (key, label)) in KEYS.into_iter().enumerate() {
        let (column, row) = (index % 3, index / 3);
        #[expect(clippy::cast_precision_loss, reason = "small grid positions")]
        let min = origin + vec2(column as f32 * 146.0, row as f32 * PAD_PITCH);
        let width = if key == Key::NextField {
            2.0 * 132.0 + 14.0
        } else {
            132.0
        };
        let rect = Rect::from_min_size(min, vec2(width, KEY_HEIGHT));
        let response = kit.interact(rect, Id::unique(("key", index)), true);
        let hovered = response.as_ref().is_some_and(egui::Response::hovered);
        kit.fill(rect, 18, if hovered { BUTTON_HOVER } else { BUTTON });
        kit.edge(rect, 18.0);
        match key {
            Key::Backspace => kit.icon(
                Rect::from_center_size(rect.center(), vec2(40.0, 40.0)),
                Icon::Backspace,
                TEXT,
            ),
            // The design's full stop: a square dot, larger than the font's.
            Key::Dot => kit.fill(
                Rect::from_center_size(rect.center() + vec2(0.0, 4.0), vec2(10.0, 10.0)),
                1,
                TEXT,
            ),
            Key::Clear | Key::NextField => {
                kit.text(rect.center(), Align2::CENTER_CENTER, Text::new(label, 28.0));
            }
            Key::Digit(_) => {
                kit.text(rect.center(), Align2::CENTER_CENTER, Text::new(label, 40.0));
            }
        }
        if hovered {
            kit.hover_outline(rect, 18.0);
        }
        if response.is_some_and(|response| response.clicked()) {
            pressed = Some(key);
        }
    }
    pressed
}
