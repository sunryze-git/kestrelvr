//! The apps the streaming PC can start.

use egui::text::LayoutJob;
use egui::{Align2, Color32, Id, Rect, pos2, vec2};
use kestrel_proto::control::{App, AppSource, Apps};

use super::super::kit::{
    ACCENT_TEXT, ButtonKind, ERROR_TEXT, Icon, Kit, PANEL, TEXT, TEXT_2, Text, Weight, format,
};
use super::super::model::{Connection, Lobby};
use super::{HEADER, RIGHT, SIDE, ScreenState, TWO_LINES, back_header, list, row_hover, row_text};

pub(super) fn apps(kit: &mut Kit<'_>, lobby: &mut Lobby, state: &mut ScreenState) {
    let Connection::Streaming { pc, .. } = lobby.connection() else {
        return;
    };
    let pc = pc.name.clone();
    let Some(apps) = lobby.apps().cloned() else {
        return;
    };
    if back_header(kit, "Menu", &format!("Apps on {pc}")) {
        lobby.back();
        return;
    }
    let top = HEADER + 36.0;
    let status = status_line(kit, &apps, &pc, top);

    let below_status = status.bottom() + 24.0;
    let view = Rect::from_x_y_ranges(0.0..=PANEL.x, below_status..=PANEL.y - 40.0);
    let row_height = (TWO_LINES + 36.0).max(108.0);
    let heights = vec![row_height; apps.apps.len().max(1)];
    #[expect(clippy::cast_precision_loss, reason = "at most a few hundred rows")]
    let list_height = heights.iter().sum::<f32>() + 2.0 * (heights.len() - 1) as f32;
    let max_scroll = (list_height - view.height()).max(0.0);
    state.scroll = state.scroll.clamp(0.0, max_scroll);
    let offset = state.scroll;
    let mut start = None;
    kit.clipped(view, |kit| {
        let rows = list(kit, SIDE, RIGHT, below_status - offset, &heights);
        if apps.apps.is_empty() {
            if let Some(row) = rows.first() {
                empty_row(kit, *row);
            }
            return;
        }
        let count = rows.len();
        for (index, (row, app)) in rows.iter().zip(&apps.apps).enumerate() {
            if kit.is_pointer_over(*row) {
                row_hover(kit, *row, index == 0, index + 1 == count);
            }
            if app_row(kit, *row, app, index) {
                start = Some(app.id.clone());
            }
        }
    });
    if let Some(id) = start {
        lobby.start_app(&id);
    }
}

/// The line under the header: why the last start failed, or what runs.
/// Returns where it was drawn.
fn status_line(kit: &Kit<'_>, apps: &Apps, pc: &str, top: f32) -> Rect {
    let left = SIDE + 8.0;
    let width = RIGHT - left;
    if let Some(error) = &apps.error {
        let icon = Rect::from_min_size(pos2(left, top + 2.0), vec2(30.0, 30.0));
        kit.icon(icon, Icon::Alert, ERROR_TEXT);
        let text = paragraph(
            kit,
            pos2(icon.right() + 14.0, top),
            width - 44.0,
            error,
            ERROR_TEXT,
        );
        return text.union(icon);
    }
    let text = match apps.running {
        0 if apps.apps.is_empty() => format!("Nothing runs on {pc} yet."),
        0 => format!("Nothing runs on {pc} yet. Start an app to play it here."),
        1 => format!("An app runs on {pc}. Another one starts alongside it."),
        count => format!("{count} apps run on {pc}. Another one starts alongside them."),
    };
    paragraph(kit, pos2(left, top), width, &text, TEXT_2)
}

/// Draws `text` from `top_left`, wrapped at `width`. Returns where it was
/// drawn.
fn paragraph(kit: &Kit<'_>, top_left: egui::Pos2, width: f32, text: &str, color: Color32) -> Rect {
    let mut job = LayoutJob::default();
    job.append(text, 0.0, format(26.0, Weight::Regular, color, 1.3));
    job.wrap.max_width = width;
    let galley = kit.painter().layout_job(job);
    let rect = Rect::from_min_size(top_left, galley.size());
    kit.painter().galley(top_left, galley, color);
    rect
}

/// One app's row. Returns whether Start was clicked.
fn app_row(kit: &mut Kit<'_>, row: Rect, app: &App, index: usize) -> bool {
    kit.icon(
        Rect::from_min_size(
            pos2(row.left() + 28.0, row.center().y - 24.0),
            vec2(48.0, 48.0),
        ),
        Icon::Play,
        TEXT_2,
    );
    let y = row.center().y;
    let right = row.right() - 28.0;
    let mut clicked = false;
    let status_left = if app.starting {
        kit.text(
            pos2(right, y),
            Align2::RIGHT_CENTER,
            Text::new("Starting\u{2026}", 26.0).color(ACCENT_TEXT),
        )
        .left()
    } else {
        let width = kit.button_width("Start", ButtonKind::Normal, 36.0);
        let button = Rect::from_min_size(pos2(right - width, y - 36.0), vec2(width, 72.0));
        clicked = kit.button(
            button,
            "Start",
            ButtonKind::Normal,
            true,
            Id::unique(("app", index)),
        );
        button.left()
    };
    let source = match app.source {
        AppSource::Steam => "Steam game",
        AppSource::Other => "App",
    };
    let left = row.left() + 104.0;
    row_text(
        kit,
        row,
        left,
        Text::new(&app.name, 30.0)
            .color(TEXT)
            .max_width(status_left - 28.0 - left),
        None,
        Some((source, TEXT_2)),
    );
    clicked
}

fn empty_row(kit: &Kit<'_>, row: Rect) {
    kit.icon(
        Rect::from_min_size(
            pos2(row.left() + 28.0, row.center().y - 24.0),
            vec2(48.0, 48.0),
        ),
        Icon::Alert,
        TEXT_2,
    );
    let left = row.left() + 104.0;
    row_text(
        kit,
        row,
        left,
        Text::new("No apps found", 30.0)
            .color(TEXT_2)
            .max_width(row.right() - 28.0 - left),
        None,
        Some((
            "Install a VR game in Steam, or add an app in KestrelVR on the PC.",
            TEXT_2,
        )),
    );
}
