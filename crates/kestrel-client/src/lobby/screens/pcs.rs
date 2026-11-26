//! The list of PCs on the network.

use egui::{Align2, Id, Rect, pos2, vec2};
use kestrel_proto::PROTOCOL_MAJOR;

use super::super::kit::{
    ACCENT_TEXT, ButtonKind, GROUP_TITLE, Icon, Kit, PANEL, TEXT, TEXT_2, TEXT_3, Text,
};
use super::super::model::{Lobby, Page, Pc};
use super::{HEADER, RIGHT, SIDE, ScreenState, TWO_LINES, list, row_hover, row_text, tab_header};

enum PcAction {
    Connect(usize),
    AddManually,
}

pub(super) fn pcs(kit: &mut Kit<'_>, lobby: &mut Lobby, state: &mut ScreenState) {
    tab_header(kit, lobby, Page::Pcs);
    let pcs = lobby.pcs().to_vec();
    let empty = pcs.is_empty();
    let searching_sub = lobby.search_error().map_or_else(
        || {
            empty.then_some(
                "Turn on Advertise on the Network in the PC\u{2019}s KestrelVR settings, or add the PC by its \
                 address.",
            )
        },
        Some,
    );
    let mut heights: Vec<f32> = pcs.iter().map(|_| (TWO_LINES + 36.0).max(108.0)).collect();
    heights.push(if searching_sub.is_some() {
        TWO_LINES + 36.0
    } else {
        108.0
    });
    #[expect(clippy::cast_precision_loss, reason = "a few rows")]
    let list_height = heights.iter().sum::<f32>() + 2.0 * (heights.len() - 1) as f32;

    let head_top = HEADER + 36.0;
    let mut action = None;
    let add = if empty {
        ButtonKind::Primary
    } else {
        ButtonKind::Normal
    };
    let width = kit.button_width("Add Manually", add, 36.0);
    let add_rect = Rect::from_min_size(pos2(RIGHT - width, head_top), vec2(width, 72.0));
    if kit.button(
        add_rect,
        "Add Manually",
        add,
        true,
        Id::unique("add manually"),
    ) {
        action = Some(PcAction::AddManually);
    }
    kit.text(
        pos2(SIDE + 8.0, add_rect.bottom() - 6.0),
        Align2::LEFT_BOTTOM,
        Text::new("PCs on this network", 26.0)
            .bold()
            .color(GROUP_TITLE),
    );

    let below_header = add_rect.bottom() + 16.0;
    let view = Rect::from_x_y_ranges(0.0..=PANEL.x, below_header..=PANEL.y - 40.0);
    // The searching row of an empty list sits in the middle of the space below the header.
    let list_top = if empty {
        below_header + (PANEL.y - 96.0 - below_header - list_height) / 2.0
    } else {
        below_header
    };
    let max_scroll = (list_height - view.height()).max(0.0);
    state.scroll = state.scroll.clamp(0.0, max_scroll);
    let offset = state.scroll;
    kit.clipped(view, |kit| {
        let rows = list(kit, SIDE, RIGHT, list_top - offset, &heights);
        let count = rows.len();
        for (index, (row, pc)) in rows.iter().zip(&pcs).enumerate() {
            if kit.is_pointer_over(*row) {
                row_hover(kit, *row, index == 0, index + 1 == count);
            }
            if pc_row(kit, *row, pc, index) {
                action = Some(PcAction::Connect(index));
            }
        }
        if let Some(row) = rows.last() {
            searching_row(kit, *row, lobby.search_error().is_some(), searching_sub);
        }
    });
    match action {
        Some(PcAction::Connect(index)) => lobby.connect(index),
        Some(PcAction::AddManually) => lobby.show_page(Page::AddManually),
        None => {}
    }
}

/// One PC's row. Returns whether Connect or Pair was clicked.
fn pc_row(kit: &mut Kit<'_>, row: Rect, pc: &Pc, index: usize) -> bool {
    let compatible = pc.is_compatible();
    let icon_color = if compatible { TEXT_2 } else { TEXT_3 };
    kit.icon(
        Rect::from_min_size(
            pos2(row.left() + 28.0, row.center().y - 24.0),
            vec2(48.0, 48.0),
        ),
        Icon::Monitor,
        icon_color,
    );
    let y = row.center().y;
    let mut right = row.right() - 28.0;
    let mut clicked = false;
    if compatible {
        let (label, kind) = if pc.is_paired() {
            ("Connect", ButtonKind::Primary)
        } else {
            ("Pair", ButtonKind::Normal)
        };
        let width = kit.button_width(label, kind, 36.0);
        let button = Rect::from_min_size(pos2(right - width, y - 36.0), vec2(width, 72.0));
        clicked = kit.button(button, label, kind, true, Id::unique(("pc", index)));
        right = button.left() - 28.0;
    }
    let status = if !compatible {
        kit.text(
            pos2(right, y),
            Align2::RIGHT_CENTER,
            Text::new("Incompatible", 26.0).color(TEXT_2),
        )
    } else if pc.is_paired() {
        let text = kit.text(
            pos2(right, y),
            Align2::RIGHT_CENTER,
            Text::new("Paired", 26.0).color(ACCENT_TEXT),
        );
        let icon = Rect::from_min_size(pos2(text.left() - 10.0 - 30.0, y - 15.0), vec2(30.0, 30.0));
        kit.icon(icon, Icon::Check, ACCENT_TEXT);
        text.union(icon)
    } else {
        kit.text(
            pos2(right, y),
            Align2::RIGHT_CENTER,
            Text::new("Not paired", 26.0).color(TEXT_2),
        )
    };
    let sub = if compatible {
        pc.address.to_string()
    } else {
        incompatible_note(pc)
    };
    let left = row.left() + 104.0;
    row_text(
        kit,
        row,
        left,
        Text::new(&pc.name, 30.0)
            .color(if compatible { TEXT } else { TEXT_3 })
            .max_width(status.left() - 28.0 - left),
        None,
        Some((&sub, TEXT_2)),
    );
    clicked
}

/// Which side to update when a PC speaks another major version.
fn incompatible_note(pc: &Pc) -> String {
    let Some(version) = pc.version else {
        return String::new();
    };
    let side = if version.major > PROTOCOL_MAJOR {
        "this headset".to_owned()
    } else {
        pc.name.clone()
    };
    format!(
        "Needs a newer KestrelVR on {side} (protocol {}.{})",
        version.major, version.minor
    )
}

fn searching_row(kit: &mut Kit<'_>, row: Rect, failed: bool, sub: Option<&str>) {
    let indicator = Rect::from_min_size(
        pos2(row.left() + 28.0, row.center().y - 24.0),
        vec2(48.0, 48.0),
    );
    let name = if failed {
        kit.icon(indicator, Icon::Alert, TEXT_2);
        "Cannot search for PCs"
    } else {
        kit.searching(indicator);
        "Searching for PCs"
    };
    row_text(
        kit,
        row,
        row.left() + 104.0,
        Text::new(name, 30.0).color(TEXT_2),
        None,
        sub.map(|sub| (sub, TEXT_2)),
    );
}
