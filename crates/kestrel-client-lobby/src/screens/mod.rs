//! The lobby's screens, laid out as the approved design
//! ([docs/lobby.md]) at fixed panel pixels.
//!
//! [docs/lobby.md]: ../../../../docs/lobby.md

mod apps;
mod connection;
mod manual;
mod menu;
mod pcs;
mod settings;

use std::time::Instant;

use egui::{Align2, Color32, Id, Pos2, Rect, pos2, vec2};

use self::apps::apps;
use self::connection::{connecting, failed, pairing};
use self::manual::add_manually;
use self::menu::{card, menu};
use self::pcs::pcs;
use self::settings::{advanced, foveation_region, settings};
use super::kit::{
    BUTTON, ButtonKind, GROUP_TITLE, Icon, Kit, LINE, MARK, PANEL, ROW, ROW_HOVER, SURFACE, TEXT,
    TEXT_2, Text, WELL,
};
use super::model::{Lobby, Page, Screen};

const HEADER: f32 = 104.0;
const SIDE: f32 = 56.0;
const LIST_RADIUS: u8 = 24;
/// The panel's right content edge.
const RIGHT: f32 = PANEL.x - SIDE;

/// What the screens keep between frames.
#[derive(Debug, Default)]
pub struct ScreenState {
    /// How far the scrolled page has moved, in pixels.
    pub scroll: f32,
    /// The screen drawn last, so scrolling starts at the top of a new one.
    pub screen: Option<Screen>,
}

/// Draws `lobby`'s screen and applies what the user did. `scroll` moves
/// the scrolled page by that many pixels. `held` outlines the panel, or
/// the menu's card, while the grip holds it.
pub fn draw(
    kit: &mut Kit<'_>,
    lobby: &mut Lobby,
    state: &mut ScreenState,
    scroll: f32,
    held: bool,
    now: Instant,
) {
    let screen = lobby.screen();
    if state.screen != Some(screen) {
        state.scroll = 0.0;
        state.screen = Some(screen);
    }
    state.scroll += scroll;
    match screen {
        Screen::Hidden => {}
        Screen::Menu => menu(kit, lobby),
        Screen::Pcs => {
            panel(kit);
            pcs(kit, lobby, state);
        }
        Screen::AddManually => {
            panel(kit);
            add_manually(kit, lobby);
        }
        Screen::Pairing => {
            panel(kit);
            pairing(kit, lobby, now);
        }
        Screen::Connecting => {
            panel(kit);
            connecting(kit, lobby);
        }
        Screen::Failed => {
            panel(kit);
            failed(kit, lobby);
        }
        Screen::Settings => {
            panel(kit);
            settings(kit, lobby);
        }
        Screen::Advanced => {
            panel(kit);
            advanced(kit, lobby, state);
        }
        Screen::Calibration => {
            panel(kit);
            foveation_region(kit, lobby);
        }
        Screen::Apps => {
            panel(kit);
            apps(kit, lobby, state);
        }
    }
    if screen != Screen::Hidden && lobby.runtime_has_controllers() {
        focus_hint(kit, lobby, screen);
    }
    if held {
        kit.held_outline(surface(screen), 36.0);
    }
}

/// The part of the panel that `screen` draws on, in points.
pub fn surface(screen: Screen) -> Rect {
    if screen == Screen::Menu {
        card()
    } else {
        Rect::from_min_size(Pos2::ZERO, PANEL)
    }
}

/// While the runtime's own menu has the controllers, a line says how to
/// get them back. It takes the header's place, whose controls get no
/// input then, and sits below the in-stream menu's card.
fn focus_hint(kit: &Kit<'_>, lobby: &Lobby, screen: Screen) {
    let text = focus_hint_text(&lobby.headset().runtime_name);
    let text = Text::new(&text, 26.0).max_width(PANEL.x - 2.0 * SIDE - 2.0 * 64.0);
    let icon = 30.0;
    let content = icon + 14.0 + kit.width(text);
    let (center, left) = if screen == Screen::Menu {
        let width = 28.0 + content + 32.0;
        let rect = Rect::from_center_size(
            pos2(PANEL.x / 2.0, PANEL.y - 28.0 - 36.0),
            vec2(width, 72.0),
        );
        kit.fill(rect, 36, WELL);
        (rect.center().y, rect.left() + 28.0)
    } else {
        let band = Rect::from_min_size(Pos2::ZERO, vec2(PANEL.x, HEADER - 2.0));
        kit.fill(
            band,
            egui::CornerRadius {
                nw: 36,
                ne: 36,
                sw: 0,
                se: 0,
            },
            WELL,
        );
        (band.center().y, (PANEL.x - content) / 2.0)
    };
    kit.icon(
        Rect::from_min_size(pos2(left, center - icon / 2.0), vec2(icon, icon)),
        Icon::Alert,
        TEXT,
    );
    kit.text(pos2(left + icon + 14.0, center), Align2::LEFT_CENTER, text);
}

/// What the focus hint says on the runtime named `runtime`.
fn focus_hint_text(runtime: &str) -> String {
    if runtime.starts_with("SteamVR") {
        "SteamVR has the controllers. Close the SteamVR menu to use KestrelVR.".to_owned()
    } else if runtime.is_empty() {
        "The headset\u{2019}s menu has the controllers. Close it to use KestrelVR.".to_owned()
    } else {
        format!("{runtime} has the controllers. Close its menu to use KestrelVR.")
    }
}

fn panel(kit: &Kit<'_>) {
    kit.fill(Rect::from_min_size(Pos2::ZERO, PANEL), 36, SURFACE);
    kit.hline(0.0..=PANEL.x, HEADER - 2.0, LINE);
}

/// The header with the brand, the PCs and Settings switcher and, on
/// Settings, the Advanced button.
fn tab_header(kit: &mut Kit<'_>, lobby: &mut Lobby, page: Page) {
    let y = HEADER / 2.0;
    let mark = Rect::from_min_size(pos2(40.0, y - 18.0), vec2(36.0, 36.0));
    kit.fill(mark, 9, MARK);
    kit.fill(
        Rect::from_min_size(mark.min + vec2(7.0, 15.0), vec2(22.0, 13.0)),
        5,
        Color32::WHITE,
    );
    kit.text(
        pos2(mark.right() + 16.0, y),
        Align2::LEFT_CENTER,
        Text::new("KestrelVR", 28.0).bold().color(TEXT_2),
    );

    let switcher = Rect::from_center_size(pos2(PANEL.x / 2.0, 51.0), vec2(400.0, 68.6));
    kit.fill(switcher, 18, WELL);
    for (index, (label, tab)) in [("PCs", Page::Pcs), ("Settings", Page::Settings)]
        .into_iter()
        .enumerate()
    {
        #[expect(clippy::cast_precision_loss, reason = "two tabs")]
        let left = switcher.left() + 6.0 + index as f32 * 198.0;
        let rect = Rect::from_min_size(pos2(left, switcher.top() + 6.0), vec2(190.0, 56.6));
        let on = page == tab;
        let response = kit.interact(rect, Id::unique(("tab", label)), !on);
        let hovered = response.as_ref().is_some_and(egui::Response::hovered);
        if on || hovered {
            kit.fill(rect, 13, BUTTON);
        }
        let text = Text::new(label, 28.0);
        let text = if on { text.bold() } else { text.color(TEXT_2) };
        kit.text(rect.center(), Align2::CENTER_CENTER, text);
        if hovered {
            kit.hover_outline(rect, 13.0);
        }
        if response.is_some_and(|response| response.clicked()) {
            lobby.show_page(tab);
        }
    }
    if page == Page::Settings && advanced_button(kit) {
        lobby.show_page(Page::Advanced);
    }
}

/// The Advanced button at the header's right. Returns whether it was
/// clicked.
fn advanced_button(kit: &mut Kit<'_>) -> bool {
    let width = kit.width(Text::new("Advanced", 28.0)) + 28.0 + 10.0 + 30.0 + 18.0;
    let rect = Rect::from_min_size(pos2(PANEL.x - 40.0 - width, 15.0), vec2(width, 72.0));
    let clicked = kit.button(rect, "", ButtonKind::Normal, true, Id::unique("advanced"));
    kit.text(
        pos2(rect.left() + 28.0, rect.center().y),
        Align2::LEFT_CENTER,
        Text::new("Advanced", 28.0),
    );
    kit.icon(
        Rect::from_min_size(
            pos2(rect.right() - 18.0 - 30.0, rect.center().y - 15.0),
            vec2(30.0, 30.0),
        ),
        Icon::Forward,
        TEXT,
    );
    clicked
}

/// A header with a back button and a centred title. Returns whether back
/// was clicked.
fn back_header(kit: &mut Kit<'_>, back: &str, title: &str) -> bool {
    let width = 18.0 + 30.0 + 12.0 + kit.width(Text::new(back, 28.0)) + 26.0;
    let rect = Rect::from_min_size(pos2(40.0, 23.0), vec2(width, 57.0));
    let clicked = kit.button(rect, "", ButtonKind::Normal, true, Id::unique("back"));
    kit.icon(
        Rect::from_min_size(
            pos2(rect.left() + 18.0, rect.center().y - 15.0),
            vec2(30.0, 30.0),
        ),
        Icon::Back,
        TEXT,
    );
    kit.text(
        pos2(rect.left() + 18.0 + 30.0 + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        Text::new(back, 28.0),
    );
    kit.text(
        pos2(PANEL.x / 2.0, 51.0),
        Align2::CENTER_CENTER,
        Text::new(title, 30.0)
            .bold()
            .max_width(PANEL.x - 2.0 * (rect.right() + 24.0)),
    );
    clicked
}

/// A group title with its left edge at `left` and its top at `top`.
/// Returns the bottom of its line.
fn group_title(kit: &Kit<'_>, left: f32, top: f32, title: &str) -> f32 {
    kit.text(
        pos2(left + 8.0, top),
        Align2::LEFT_TOP,
        Text::new(title, 26.0).bold().color(GROUP_TITLE),
    )
    .bottom()
}

/// A list's rows from `top`, between `left` and `right`, `heights` tall,
/// with lines between them. Returns each row's rectangle.
fn list(kit: &Kit<'_>, left: f32, right: f32, top: f32, heights: &[f32]) -> Vec<Rect> {
    let mut rows = Vec::with_capacity(heights.len());
    let mut y = top;
    for (index, height) in heights.iter().enumerate() {
        if index > 0 {
            kit.hline(left..=right, y, LINE);
            y += 2.0;
        }
        rows.push(Rect::from_x_y_ranges(left..=right, y..=y + height));
        y += height;
    }
    if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
        let all = Rect::from_min_max(first.min, last.max);
        kit.painter().rect_filled(all, LIST_RADIUS, ROW);
        // The lines go over the fill.
        for row in rows.iter().skip(1) {
            kit.hline(left..=right, row.top() - 2.0, LINE);
        }
    }
    rows
}

/// Fills a hovered row, rounding the corners it shares with its list.
fn row_hover(kit: &Kit<'_>, row: Rect, first: bool, last: bool) {
    let corner = |rounded: bool| if rounded { LIST_RADIUS } else { 0 };
    kit.fill(
        row,
        egui::CornerRadius {
            nw: corner(first),
            ne: corner(first),
            sw: corner(last),
            se: corner(last),
        },
        ROW_HOVER,
    );
}

/// A row's name, with an optional tag after it, and an optional line
/// under it, from `left`. Returns the name's line.
fn row_text(
    kit: &Kit<'_>,
    row: Rect,
    left: f32,
    name: Text<'_>,
    tag: Option<&str>,
    sub: Option<(&str, Color32)>,
) -> Rect {
    let name_line = 30.0 * 1.25;
    let sub_line = 24.0 * 1.3;
    let height = name_line + sub.map_or(0.0, |_| 4.0 + sub_line);
    let top = row.center().y - height / 2.0;
    let galley = kit.galley(name);
    let name_rect = Rect::from_min_size(pos2(left, top), vec2(galley.size().x, name_line));
    kit.painter().galley(
        pos2(left, name_rect.center().y - galley.size().y / 2.0),
        galley,
        name.color,
    );
    if let Some(tag) = tag {
        kit.tag(name_rect.right() + 16.0, name_rect.center().y - 2.0, tag);
    }
    if let Some((sub, color)) = sub {
        kit.text(
            pos2(left, name_rect.bottom() + 4.0 + sub_line / 2.0),
            Align2::LEFT_CENTER,
            Text::new(sub, 24.0).color(color).max_width(name.max_width),
        );
    }
    name_rect
}

const TWO_LINES: f32 = 30.0 * 1.25 + 4.0 + 24.0 * 1.3;

#[cfg(test)]
mod tests {
    use super::focus_hint_text;

    #[test]
    fn the_focus_hint_names_the_runtime() {
        assert_eq!(
            focus_hint_text("SteamVR/OpenXR"),
            "SteamVR has the controllers. Close the SteamVR menu to use KestrelVR."
        );
        assert_eq!(
            focus_hint_text("Monado"),
            "Monado has the controllers. Close its menu to use KestrelVR."
        );
        assert_eq!(
            focus_hint_text(""),
            "The headset\u{2019}s menu has the controllers. Close it to use KestrelVR."
        );
    }
}
