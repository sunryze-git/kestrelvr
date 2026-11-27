//! The lobby's colours, type and controls, drawn with egui's painter at
//! fixed positions. Sizes are egui points, the design's pixels; the panel
//! is 1280 by 800 points.

use std::f32::consts::{FRAC_PI_2, TAU};
use std::sync::Arc;

use egui::epaint::{CornerRadius, Mesh, Vertex, WHITE_UV};
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use egui::{
    Align2, Color32, FontFamily, FontId, Galley, Id, Painter, Pos2, Rect, Response, Sense, Shape,
    Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};

use super::fonts::BOLD_FAMILY;

pub const PANEL: Vec2 = vec2(1280.0, 800.0);

pub const SURFACE: Color32 = Color32::from_rgba_unmultiplied_const(36, 39, 43, 242);
pub const ROW: Color32 = Color32::from_rgb(0x2f, 0x33, 0x38);
pub const ROW_HOVER: Color32 = Color32::from_rgb(0x38, 0x3d, 0x43);
pub const LINE: Color32 = Color32::from_rgb(0x41, 0x46, 0x4c);
pub const TEXT: Color32 = Color32::from_rgb(0xee, 0xf0, 0xf1);
pub const TEXT_2: Color32 = Color32::from_rgb(0xaa, 0xb1, 0xb6);
pub const TEXT_3: Color32 = Color32::from_rgb(0x80, 0x87, 0x8d);
pub const GROUP_TITLE: Color32 = Color32::from_rgb(0xc6, 0xcc, 0xd0);
pub const ACCENT: Color32 = Color32::from_rgb(0x0a, 0x7f, 0x5c);
/// Darker than [`ACCENT`], so white text keeps its contrast while hovered.
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x07, 0x6a, 0x4b);
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(0x4c, 0xc8, 0x9b);
pub const BUTTON: Color32 = Color32::from_rgb(0x3b, 0x40, 0x46);
pub const BUTTON_HOVER: Color32 = Color32::from_rgb(0x4a, 0x50, 0x57);
/// The edge of a button and of a text field, at least 3:1 against the rows
/// and wells behind them (WCAG 1.4.11).
pub const EDGE: Color32 = Color32::from_rgb(0x80, 0x87, 0x8d);
pub const WELL: Color32 = Color32::from_rgb(0x1d, 0x1f, 0x22);
pub const DISABLED: Color32 = Color32::from_rgb(0x33, 0x37, 0x3c);
pub const DISABLED_TEXT: Color32 = Color32::from_rgb(0x6c, 0x73, 0x78);
pub const SEGMENT_OFF: Color32 = Color32::from_rgb(0x5d, 0x63, 0x69);
pub const SWITCH_OFF: Color32 = Color32::from_rgb(0x7b, 0x82, 0x88);
pub const KNOB_OFF: Color32 = Color32::from_rgb(0xe6, 0xe8, 0xea);
pub const TAG_LINE: Color32 = Color32::from_rgb(0x5a, 0x60, 0x66);
pub const TAG_TEXT: Color32 = Color32::from_rgb(0xdf, 0xe3, 0xe6);
pub const ERROR: Color32 = Color32::from_rgb(0xe0, 0x67, 0x5b);
pub const ERROR_TEXT: Color32 = Color32::from_rgb(0xf0, 0xa3, 0x9b);
pub const SCROLLBAR: Color32 = Color32::from_rgb(0x6a, 0x70, 0x76);
pub const MARK: Color32 = Color32::from_rgb(0x05, 0x96, 0x69);
const HOVER_OUTLINE: Color32 = Color32::from_rgba_unmultiplied_const(255, 255, 255, 191);

/// CSS `line-height: normal` for Adwaita Sans: its ascent and descent over
/// its em. `DejaVu` Sans, the fallback, has 1.164.
pub const NORMAL_LINE: f32 = 1.210;

/// Controls a ray can hit are at least this tall: 73 mm, 3.2 degrees, on
/// the panel 1.3 m wide at 1.3 m.
pub const CONTROL_HEIGHT: f32 = 72.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weight {
    Regular,
    Bold,
    Mono,
}

#[must_use]
pub fn font(size: f32, weight: Weight) -> FontId {
    let family = match weight {
        Weight::Regular => FontFamily::Proportional,
        Weight::Bold => FontFamily::Name(BOLD_FAMILY.into()),
        Weight::Mono => FontFamily::Monospace,
    };
    FontId::new(size, family)
}

/// A button's look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    Normal,
    Primary,
}

/// A line of text in the panel: what it says, how big, in which weight
/// and colour, and how wide it may be before it ends in an ellipsis.
#[derive(Debug, Clone, Copy)]
pub struct Text<'a> {
    pub string: &'a str,
    pub size: f32,
    pub weight: Weight,
    pub color: Color32,
    pub max_width: f32,
}

impl<'a> Text<'a> {
    #[must_use]
    pub fn new(string: &'a str, size: f32) -> Self {
        Self {
            string,
            size,
            weight: Weight::Regular,
            color: TEXT,
            max_width: f32::INFINITY,
        }
    }

    #[must_use]
    pub fn bold(self) -> Self {
        Self {
            weight: Weight::Bold,
            ..self
        }
    }

    #[must_use]
    pub fn color(self, color: Color32) -> Self {
        Self { color, ..self }
    }

    /// Cuts the text with an ellipsis where it would grow wider than
    /// `max_width`, as for names a PC advertises.
    #[must_use]
    pub fn max_width(self, max_width: f32) -> Self {
        Self { max_width, ..self }
    }
}

/// Draws one frame of the panel and notes which control the pointer is
/// over.
pub struct Kit<'a> {
    ui: &'a Ui,
    painter: Painter,
    /// Controls outside this take no input.
    clip: Rect,
    /// The control under the pointer.
    pub hovered: Option<Id>,
    /// Seconds since the lobby started, for animations.
    pub time: f64,
    /// Whether something animates and needs drawing again soon.
    pub animating: bool,
    /// When the screen changes next without input, such as a countdown.
    pub repaint_after: Option<std::time::Duration>,
}

impl<'a> Kit<'a> {
    #[must_use]
    pub fn new(ui: &'a Ui, time: f64) -> Self {
        let clip = ui.clip_rect();
        Self {
            ui,
            painter: ui.painter().clone(),
            clip,
            hovered: None,
            time,
            animating: false,
            repaint_after: None,
        }
    }

    #[must_use]
    pub fn painter(&self) -> &Painter {
        &self.painter
    }

    /// Runs `draw` with painting and input limited to `clip`.
    pub fn clipped<R>(&mut self, clip: Rect, draw: impl FnOnce(&mut Self) -> R) -> R {
        let saved = (self.painter.clip_rect(), self.clip);
        self.painter.set_clip_rect(clip.intersect(saved.0));
        self.clip = clip.intersect(saved.1);
        let result = draw(self);
        self.painter.set_clip_rect(saved.0);
        self.clip = saved.1;
        result
    }

    /// Asks for the screen to be drawn again within `delay`.
    pub fn repaint_in(&mut self, delay: std::time::Duration) {
        self.repaint_after = Some(self.repaint_after.map_or(delay, |after| after.min(delay)));
    }

    /// Whether the pointer is over the visible part of `rect`.
    #[must_use]
    pub fn is_pointer_over(&self, rect: Rect) -> bool {
        self.ui
            .ctx()
            .pointer_latest_pos()
            .is_some_and(|pointer| rect.intersect(self.clip).contains(pointer))
    }

    /// Senses clicks on `rect`, made at least [`CONTROL_HEIGHT`] tall,
    /// where it is not clipped.
    pub fn interact(&mut self, rect: Rect, id: Id, enabled: bool) -> Option<Response> {
        let target = Rect::from_center_size(
            rect.center(),
            vec2(rect.width(), rect.height().max(CONTROL_HEIGHT)),
        );
        let visible = target.intersect(self.clip);
        if !enabled || !visible.is_positive() {
            return None;
        }
        let response = self.ui.interact(visible, id, Sense::click());
        if response.hovered() {
            self.hovered = Some(id);
        }
        Some(response)
    }

    // Text.

    #[must_use]
    pub fn galley(&self, text: Text<'_>) -> Arc<Galley> {
        let mut job = LayoutJob::simple_singleline(
            text.string.to_owned(),
            font(text.size, text.weight),
            text.color,
        );
        job.wrap = TextWrapping::truncate_at_width(text.max_width);
        self.painter.layout_job(job)
    }

    #[must_use]
    pub fn width(&self, text: Text<'_>) -> f32 {
        self.galley(text).size().x
    }

    /// Draws `text` on one line with its box anchored at `pos`, the box
    /// being as tall as CSS's normal line height. Returns the box.
    pub fn text(&self, pos: Pos2, anchor: Align2, text: Text<'_>) -> Rect {
        let galley = self.galley(text);
        let size = vec2(galley.size().x, text.size * NORMAL_LINE);
        let rect = anchor.anchor_size(pos, size);
        let top = rect.center().y - galley.size().y / 2.0;
        self.painter
            .galley(pos2(rect.left(), top), galley, text.color);
        rect
    }

    // Shapes.

    pub fn fill(&self, rect: Rect, radius: impl Into<CornerRadius>, color: Color32) {
        self.painter.rect_filled(rect, radius, color);
    }

    pub fn hline(&self, x: std::ops::RangeInclusive<f32>, top: f32, color: Color32) {
        self.fill(
            Rect::from_x_y_ranges(x, top..=top + 2.0),
            CornerRadius::ZERO,
            color,
        );
    }

    /// The thin edge that sets a button apart from the row behind it.
    pub fn edge(&self, rect: Rect, radius: f32) {
        self.painter
            .rect_stroke(rect, radius, Stroke::new(1.5, EDGE), StrokeKind::Inside);
    }

    /// The outline of a hovered control: 3 pixels wide, 3 pixels out.
    pub fn hover_outline(&self, rect: Rect, radius: f32) {
        self.painter.rect_stroke(
            rect.expand(3.0),
            radius + 3.0,
            Stroke::new(3.0, HOVER_OUTLINE),
            StrokeKind::Outside,
        );
    }

    /// The outline of a panel held with the grip: 3 pixels wide, inside
    /// its edge.
    pub fn held_outline(&self, rect: Rect, radius: f32) {
        self.painter.rect_stroke(
            rect,
            radius,
            Stroke::new(3.0, HOVER_OUTLINE),
            StrokeKind::Inside,
        );
    }

    /// Strokes `points`, given in a 24-unit icon box at `rect`, with round
    /// ends and joins as SVG's `stroke-linecap: round` draws them.
    pub fn icon_path(&self, rect: Rect, points: &[[f32; 2]], width: f32, color: Color32) {
        let scale = rect.width() / 24.0;
        let at = |[x, y]: [f32; 2]| rect.min + vec2(x, y) * scale;
        let width = width * scale;
        for pair in points.windows(2) {
            self.painter
                .line_segment([at(pair[0]), at(pair[1])], Stroke::new(width, color));
        }
        for point in points {
            self.painter.circle_filled(at(*point), width / 2.0, color);
        }
    }

    pub fn icon(&self, rect: Rect, icon: Icon, color: Color32) {
        let scale = rect.width() / 24.0;
        match icon {
            Icon::Monitor => {
                let screen = Rect::from_min_size(
                    rect.min + vec2(3.0, 4.0) * scale,
                    vec2(18.0, 12.0) * scale,
                );
                self.painter.rect_stroke(
                    screen,
                    2.0 * scale,
                    Stroke::new(1.8 * scale, color),
                    StrokeKind::Middle,
                );
                self.icon_path(rect, &[[9.0, 20.0], [15.0, 20.0]], 1.8, color);
                self.icon_path(rect, &[[12.0, 16.0], [12.0, 20.0]], 1.8, color);
            }
            Icon::Check => {
                self.icon_path(rect, &[[5.0, 12.5], [9.5, 17.0], [19.0, 7.5]], 2.6, color);
            }
            Icon::Back => {
                self.icon_path(rect, &[[15.0, 6.0], [9.0, 12.0], [15.0, 18.0]], 2.4, color);
            }
            Icon::Forward => {
                self.icon_path(rect, &[[9.0, 6.0], [15.0, 12.0], [9.0, 18.0]], 2.4, color);
            }
            Icon::Minus => self.icon_path(rect, &[[5.0, 12.0], [19.0, 12.0]], 2.4, color),
            Icon::Plus => {
                self.icon_path(rect, &[[5.0, 12.0], [19.0, 12.0]], 2.4, color);
                self.icon_path(rect, &[[12.0, 5.0], [12.0, 19.0]], 2.4, color);
            }
            Icon::Alert => {
                self.painter.circle_stroke(
                    rect.center(),
                    9.5 * scale,
                    Stroke::new(1.6 * scale, color),
                );
                self.icon_path(rect, &[[12.0, 7.0], [12.0, 13.5]], 1.6, color);
                self.icon_path(rect, &[[12.0, 16.8]], 1.6, color);
            }
            Icon::Backspace => {
                self.icon_path(
                    rect,
                    &[
                        [9.0, 5.0],
                        [20.0, 5.0],
                        [21.0, 6.0],
                        [21.0, 18.0],
                        [20.0, 19.0],
                        [9.0, 19.0],
                        [3.0, 12.0],
                        [9.0, 5.0],
                    ],
                    1.9,
                    color,
                );
                self.icon_path(rect, &[[12.0, 9.5], [17.0, 14.5]], 1.9, color);
                self.icon_path(rect, &[[17.0, 9.5], [12.0, 14.5]], 1.9, color);
            }
            Icon::Play => {
                self.painter.circle_stroke(
                    rect.center(),
                    9.5 * scale,
                    Stroke::new(1.8 * scale, color),
                );
                self.icon_path(
                    rect,
                    &[[10.0, 8.5], [16.0, 12.0], [10.0, 15.5], [10.0, 8.5]],
                    1.8,
                    color,
                );
            }
        }
    }

    // Controls.

    /// The width of a button with `label` and `padding` on each side.
    #[must_use]
    pub fn button_width(&self, label: &str, kind: ButtonKind, padding: f32) -> f32 {
        let text = Text::new(label, 28.0);
        let text = if kind == ButtonKind::Primary {
            text.bold()
        } else {
            text
        };
        self.width(text) + 2.0 * padding
    }

    /// A button filling `rect`. Returns whether it was clicked.
    pub fn button(
        &mut self,
        rect: Rect,
        label: &str,
        kind: ButtonKind,
        enabled: bool,
        id: Id,
    ) -> bool {
        let response = self.interact(rect, id, enabled);
        let hovered = response.as_ref().is_some_and(Response::hovered);
        let (fill, text) = match (kind, enabled, hovered) {
            (ButtonKind::Primary, true, false) => {
                (ACCENT, Text::new(label, 28.0).bold().color(Color32::WHITE))
            }
            (ButtonKind::Primary, true, true) => (
                ACCENT_HOVER,
                Text::new(label, 28.0).bold().color(Color32::WHITE),
            ),
            (ButtonKind::Primary, false, _) => {
                (DISABLED, Text::new(label, 28.0).bold().color(DISABLED_TEXT))
            }
            (ButtonKind::Normal, true, _) => (BUTTON, Text::new(label, 28.0)),
            (ButtonKind::Normal, false, _) => {
                (DISABLED, Text::new(label, 28.0).color(DISABLED_TEXT))
            }
        };
        self.fill(rect, 16, fill);
        if kind == ButtonKind::Normal && enabled {
            self.edge(rect, 16.0);
        }
        self.text(rect.center(), Align2::CENTER_CENTER, text);
        if hovered {
            self.hover_outline(rect, 16.0);
        }
        response.is_some_and(|response| response.clicked())
    }

    /// A segmented control whose right edge is at `right`, centred on `y`.
    /// Returns the option clicked.
    pub fn segmented(
        &mut self,
        right: f32,
        y: f32,
        segments: &Segments<'_>,
        id: Id,
    ) -> Option<usize> {
        let Segments {
            options,
            selected,
            small,
            enabled,
        } = *segments;
        let padding = if small { 20.0 } else { 26.0 };
        let height = 5.0 + 12.0 + 28.0 * NORMAL_LINE + 12.0 + 5.0;
        let widths: Vec<f32> = options
            .iter()
            .enumerate()
            .map(|(index, (label, _))| {
                let text = Text::new(label, 28.0);
                let text = if Some(index) == selected {
                    text.bold()
                } else {
                    text
                };
                self.width(text) + 2.0 * padding
            })
            .collect();
        #[expect(clippy::cast_precision_loss, reason = "a few options")]
        let gaps = 4.0 * options.len().saturating_sub(1) as f32;
        let width = 10.0 + widths.iter().sum::<f32>() + gaps;
        let outer = Rect::from_min_size(pos2(right - width, y - height / 2.0), vec2(width, height));
        self.fill(outer, 16, WELL);
        let mut x = outer.left() + 5.0;
        let mut clicked = None;
        for (index, ((label, available), width)) in options.iter().zip(widths).enumerate() {
            let rect = Rect::from_min_size(pos2(x, outer.top() + 5.0), vec2(width, height - 10.0));
            x += width + 4.0;
            let on = Some(index) == selected;
            let can_choose = enabled && *available && !on;
            let response = self.interact(rect, id.with(index), can_choose);
            let hovered = response.as_ref().is_some_and(Response::hovered);
            let text = Text::new(label, 28.0);
            let text = match (on, *available && enabled) {
                (true, _) => {
                    self.fill(rect, 12, if enabled { ACCENT } else { DISABLED });
                    text.bold().color(if enabled {
                        Color32::WHITE
                    } else {
                        DISABLED_TEXT
                    })
                }
                (false, true) => text.color(TEXT_2),
                (false, false) => text.color(SEGMENT_OFF),
            };
            if hovered {
                self.fill(rect, 12, BUTTON);
            }
            self.text(rect.center(), Align2::CENTER_CENTER, text);
            if hovered {
                self.hover_outline(rect, 12.0);
            }
            if response.is_some_and(|response| response.clicked()) {
                clicked = Some(index);
            }
        }
        clicked
    }

    /// A stepper whose right edge is at `right`, centred on `y`: minus,
    /// the value and plus. Returns -1 or 1 when a step is clicked.
    pub fn stepper(
        &mut self,
        right: f32,
        y: f32,
        value: &str,
        can_step: [bool; 2],
        enabled: bool,
        id: Id,
    ) -> Option<i32> {
        let value_width = self.stepper_value_width(value);
        let plus = Rect::from_center_size(pos2(right - 36.0, y), vec2(72.0, 72.0));
        let value_rect = Rect::from_min_max(
            pos2(plus.left() - 8.0 - value_width, y - 36.0),
            pos2(plus.left() - 8.0, y + 36.0),
        );
        let minus =
            Rect::from_center_size(pos2(value_rect.left() - 8.0 - 36.0, y), vec2(72.0, 72.0));
        let dim = |color: Color32| if enabled { color } else { dimmed(color) };
        let mut stepped = None;
        for (rect, icon, step, can) in [
            (minus, Icon::Minus, -1, can_step[0]),
            (plus, Icon::Plus, 1, can_step[1]),
        ] {
            let response = self.interact(rect, id.with(step), enabled && can);
            let hovered = response.as_ref().is_some_and(Response::hovered);
            let fill = if hovered { BUTTON_HOVER } else { BUTTON };
            let color = if can { TEXT } else { DISABLED_TEXT };
            self.fill(rect, 16, dim(fill));
            if enabled && can {
                self.edge(rect, 16.0);
            }
            self.icon(
                Rect::from_center_size(rect.center(), vec2(32.0, 32.0)),
                icon,
                dim(color),
            );
            if hovered {
                self.hover_outline(rect, 16.0);
            }
            if response.is_some_and(|response| response.clicked()) {
                stepped = Some(step);
            }
        }
        self.text(
            value_rect.center(),
            Align2::CENTER_CENTER,
            Text::new(value, 28.0).color(dim(TEXT)),
        );
        stepped
    }

    /// The width of a stepper showing `value`.
    pub fn stepper_width(&self, value: &str) -> f32 {
        72.0 + 8.0 + self.stepper_value_width(value) + 8.0 + 72.0
    }

    fn stepper_value_width(&self, value: &str) -> f32 {
        (self.width(Text::new(value, 28.0)) + 2.0 * 24.0).max(190.0)
    }

    /// A switch whose right edge is at `right`, centred on `y`. Returns
    /// whether it was clicked.
    pub fn switch(&mut self, right: f32, y: f32, on: bool, enabled: bool, id: Id) -> bool {
        let rect = Rect::from_min_size(pos2(right - 96.0, y - 26.0), vec2(96.0, 52.0));
        let response = self.interact(rect, id, enabled);
        let hovered = response.as_ref().is_some_and(Response::hovered);
        let dim = |color: Color32| if enabled { color } else { dimmed(color) };
        let (track, knob, knob_x) = if on {
            (ACCENT, Color32::WHITE, rect.left() + 50.0)
        } else {
            (SWITCH_OFF, KNOB_OFF, rect.left() + 6.0)
        };
        self.fill(rect, 26, dim(track));
        self.painter
            .circle_filled(pos2(knob_x + 20.0, rect.center().y), 20.0, dim(knob));
        if hovered {
            self.hover_outline(rect, 26.0);
        }
        response.is_some_and(|response| response.clicked())
    }

    /// The "Next stream" tag, with its left edge at `left`, centred on `y`.
    pub fn tag(&self, left: f32, y: f32, label: &str) -> Rect {
        let width = self.width(Text::new(label, 22.0)) + 28.0 + 4.0;
        let rect = Rect::from_min_size(pos2(left, y - 20.0), vec2(width, 40.0));
        self.painter
            .rect_stroke(rect, 10.0, Stroke::new(2.0, TAG_LINE), StrokeKind::Inside);
        self.text(
            rect.center(),
            Align2::CENTER_CENTER,
            Text::new(label, 22.0).color(TAG_TEXT),
        );
        rect
    }

    /// The searching indicator in a 48-pixel box at `rect`: a dot with two
    /// rings that grow and fade over 2 seconds.
    pub fn searching(&mut self, rect: Rect) {
        let center = rect.center();
        #[expect(clippy::cast_possible_truncation, reason = "a phase between 0 and 1")]
        let phase = (self.time / 2.0).fract() as f32;
        for offset in [0.0, 0.5] {
            let phase = (phase + offset).fract();
            let size = 12.0 + 34.0 * phase;
            let alpha = 0.9 * (1.0 - phase);
            self.painter.circle_stroke(
                center,
                (size - 4.0) / 2.0,
                Stroke::new(4.0, ACCENT_TEXT.gamma_multiply(alpha)),
            );
        }
        self.painter.circle_filled(center, 6.0, ACCENT_TEXT);
        self.animating = true;
    }

    /// The connecting spinner, 88 pixels across at `rect`, a quarter ring
    /// turning once a second.
    pub fn spinner(&mut self, rect: Rect) {
        let center = rect.center();
        let radius = 40.0;
        self.painter
            .circle_stroke(center, radius, Stroke::new(8.0, BUTTON));
        #[expect(clippy::cast_possible_truncation, reason = "an angle")]
        let turn = (self.time.fract() as f32) * TAU;
        let start = -FRAC_PI_2 - FRAC_PI_2 / 2.0 + turn;
        let points: Vec<Pos2> = (0..=24)
            .map(|step| {
                #[expect(clippy::cast_precision_loss, reason = "a small count")]
                let angle = start + FRAC_PI_2 * step as f32 / 24.0;
                center + vec2(angle.cos(), angle.sin()) * radius
            })
            .collect();
        self.painter
            .add(Shape::line(points, Stroke::new(8.0, ACCENT_TEXT)));
        self.animating = true;
    }

    /// A vertical gradient over `rect` from `top` to `bottom`.
    pub fn gradient(&self, rect: Rect, top: Color32, bottom: Color32) {
        let mut mesh = Mesh::default();
        for (pos, color) in [
            (rect.left_top(), top),
            (rect.right_top(), top),
            (rect.right_bottom(), bottom),
            (rect.left_bottom(), bottom),
        ] {
            mesh.vertices.push(Vertex {
                pos,
                uv: WHITE_UV,
                color,
            });
        }
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        self.painter.add(Shape::mesh(mesh));
    }
}

/// `color` at 35% opacity over a row, mixed in sRGB as the design's CSS
/// does. An opaque colour keeps an icon's overlapping strokes even.
fn dimmed(color: Color32) -> Color32 {
    ROW.lerp_to_gamma(color, 0.35)
}

/// A segmented control's options: their labels and whether each can be
/// chosen.
#[derive(Debug, Clone, Copy)]
pub struct Segments<'a> {
    pub options: &'a [(&'a str, bool)],
    pub selected: Option<usize>,
    /// Narrower padding, for rows with many options.
    pub small: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Monitor,
    Check,
    Back,
    Forward,
    Minus,
    Plus,
    Alert,
    Backspace,
    Play,
}

/// A text format for paragraphs.
#[must_use]
pub fn format(size: f32, weight: Weight, color: Color32, line_height: f32) -> TextFormat {
    TextFormat {
        font_id: font(size, weight),
        color,
        line_height: Some(size * line_height),
        ..TextFormat::default()
    }
}

#[cfg(test)]
mod tests {
    use egui::RawInput;

    use super::super::fonts::Fonts;
    use super::*;

    /// A PC may advertise a 63-byte name.
    #[test]
    fn a_long_name_ends_in_an_ellipsis_within_its_width() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts.definitions());
        let name = "W".repeat(63);
        let mut galleys = None;
        let mut output = ctx.run_ui(RawInput::default(), |ui| {
            let kit = Kit::new(ui, 0.0);
            galleys = Some((
                kit.galley(Text::new(&name, 30.0).bold()),
                kit.galley(Text::new(&name, 30.0).bold().max_width(400.0)),
            ));
        });
        output.textures_delta.clear();
        let (whole, cut) = galleys.expect("the frame ran");
        assert!(whole.size().x > 1000.0, "{}", whole.size().x);
        assert!(cut.size().x <= 400.0, "{}", cut.size().x);
        assert_eq!(cut.rows.len(), 1);
        let last = cut.rows[0].glyphs.last().expect("a glyph");
        assert_eq!(last.chr, '\u{2026}');
    }
}
