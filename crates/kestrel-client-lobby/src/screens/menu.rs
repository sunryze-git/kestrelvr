//! The menu the left menu button opens during a stream.

use egui::{Align2, Color32, Id, Rect, Shadow, pos2, vec2};
use kestrel_proto::control::{BitrateMode, Settings};

use super::super::kit::{ACCENT_TEXT, ButtonKind, Kit, LINE, PANEL, ROW, SURFACE, TEXT_2, Text};
use super::super::model::{Connection, Lobby, Page};
use super::settings::hertz;

/// The menu's card, centred on the panel.
pub(super) fn card() -> Rect {
    Rect::from_center_size(PANEL.to_pos2() / 2.0, vec2(960.0, 470.0))
}

pub(super) fn menu(kit: &mut Kit<'_>, lobby: &mut Lobby) {
    let Connection::Streaming { pc, info } = lobby.connection().clone() else {
        return;
    };
    let rect = card();
    let shadow = Shadow {
        offset: [0, 14],
        blur: 40,
        spread: 0,
        color: Color32::from_black_alpha(71),
    };
    kit.painter().add(shadow.as_shape(rect, 36));
    kit.fill(rect, 36, SURFACE);
    kit.hline(rect.left()..=rect.right(), rect.top() + 90.0, LINE);
    let header_y = rect.top() + 46.0;
    kit.painter()
        .circle_filled(pos2(rect.left() + 40.0 + 9.0, header_y), 9.0, ACCENT_TEXT);
    let header_left = rect.left() + 40.0 + 18.0 + 14.0;
    kit.text(
        pos2(header_left, header_y),
        Align2::LEFT_CENTER,
        Text::new(&format!("Streaming from {}", pc.name), 30.0)
            .bold()
            .max_width(rect.right() - 40.0 - header_left),
    );

    stats(kit, lobby, &info.settings, rect);
    let stats_left = rect.left() + 48.0;
    let actions_top = rect.top() + 302.0;
    let disconnect_width = kit.button_width("Disconnect", ButtonKind::Normal, 36.0);
    let disconnect = kit.button(
        Rect::from_min_size(pos2(stats_left, actions_top), vec2(disconnect_width, 72.0)),
        "Disconnect",
        ButtonKind::Normal,
        true,
        Id::unique("disconnect"),
    );
    let right = rect.right() - 48.0;
    let resume_width = kit.button_width("Resume", ButtonKind::Primary, 36.0);
    let resume_rect = Rect::from_min_size(
        pos2(right - resume_width, actions_top),
        vec2(resume_width, 72.0),
    );
    let resume = kit.button(
        resume_rect,
        "Resume",
        ButtonKind::Primary,
        true,
        Id::unique("resume"),
    );
    let settings_width = kit.button_width("Settings", ButtonKind::Normal, 36.0);
    let settings_rect = Rect::from_min_size(
        pos2(resume_rect.left() - 16.0 - settings_width, actions_top),
        vec2(settings_width, 72.0),
    );
    let open_settings = kit.button(
        settings_rect,
        "Settings",
        ButtonKind::Normal,
        true,
        Id::unique("menu settings"),
    );
    let apps_width = kit.button_width("Apps", ButtonKind::Normal, 36.0);
    let open_apps = lobby.apps().is_some()
        && kit.button(
            Rect::from_min_size(
                pos2(settings_rect.left() - 16.0 - apps_width, actions_top),
                vec2(apps_width, 72.0),
            ),
            "Apps",
            ButtonKind::Normal,
            true,
            Id::unique("menu apps"),
        );
    kit.text(
        pos2(rect.center().x, rect.bottom() - 40.0),
        Align2::CENTER_BOTTOM,
        Text::new("The left menu button opens and closes this menu.", 24.0).color(TEXT_2),
    );
    if disconnect {
        lobby.cancel();
    } else if resume {
        lobby.resume();
    } else if open_settings {
        lobby.show_page(Page::Settings);
    } else if open_apps {
        lobby.show_page(Page::Apps);
    }
}

/// The three boxes with the stream's latency, the display's measured
/// refresh rate and the bitrate.
fn stats(kit: &Kit<'_>, lobby: &Lobby, settings: &Settings, menu: Rect) {
    let none = || "\u{2013}".to_owned();
    let latency = lobby
        .stats()
        .latency
        .map_or_else(none, |latency| format!("{} ms", latency.as_millis()));
    let refresh = lobby.display_refresh_millihertz().map_or_else(none, hertz);
    let bitrate = settings
        .bitrate_bps
        .map_or_else(none, |bps| format!("{} Mbit/s", bps / 1_000_000));
    let bitrate_label = if settings.bitrate_mode == Some(BitrateMode::Fixed) {
        "Bitrate"
    } else {
        "Bitrate limit"
    };
    let width = (menu.width() - 96.0 - 32.0) / 3.0;
    for (index, (value, label)) in [
        (latency, "Arrival to display"),
        (refresh, "Refresh rate"),
        (bitrate, bitrate_label),
    ]
    .into_iter()
    .enumerate()
    {
        #[expect(clippy::cast_precision_loss, reason = "three boxes")]
        let left = menu.left() + 48.0 + index as f32 * (width + 16.0);
        let stat = Rect::from_min_size(pos2(left, menu.top() + 152.0), vec2(width, 120.6));
        kit.fill(stat, 20, ROW);
        let value = kit.text(
            pos2(left + 26.0, stat.top() + 20.0),
            Align2::LEFT_TOP,
            Text::new(&value, 40.0).bold(),
        );
        kit.text(
            pos2(left + 26.0, value.bottom() + 6.0),
            Align2::LEFT_TOP,
            Text::new(label, 24.0).color(TEXT_2),
        );
    }
}
