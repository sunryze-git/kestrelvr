//! Runs the lobby's egui frames: routes controller input to the panel,
//! draws the screen when something changed and places the panel and the
//! aim ray.

use std::time::{Duration, Instant};

use egui::{
    ClippedPrimitive, Color32, Id, LayerId, Order, Pos2, RawInput, Rect, TexturesDelta, ViewportId,
};
use kestrel_proto::{Hand, Pose};

use super::fonts::Fonts;
use super::input::{ControllerState, PointerRouter, QuadPlacement, ray_quad};
use super::kit::{Kit, PANEL, WELL};
use super::model::{Lobby, Screen};
use super::screens::{self, ScreenState};

/// The panel's width in metres; its height follows its aspect.
pub const PANEL_WIDTH_M: f32 = 1.0;

/// How far in front of the head the panel appears, in metres.
pub const PANEL_DISTANCE_M: f32 = 1.2;

/// How far below the head's height the panel sits while the foveation
/// calibration shows the band, in radians. Its top edge, about 26.6
/// degrees down, then stays below the largest band Light foveated encoding
/// allows, 40% of the view, which reaches 25.5 degrees below the center of
/// Monado's 100-degree views (`server/monado/hmd.cpp`).
const CALIBRATION_PITCH: f32 = 0.72;

/// Where the panel stands before the head is tracked: 1.5 m up and
/// [`PANEL_DISTANCE_M`] ahead in the reference space.
const DEFAULT_PANEL: Pose = Pose {
    orientation: [0.0, 0.0, 0.0, 1.0],
    position: [0.0, 1.5, -PANEL_DISTANCE_M],
};

/// How often animations such as the searching rings are drawn.
const ANIMATION_INTERVAL: Duration = Duration::from_millis(33);

/// egui's distance a press may move and still click, in points. A held
/// controller trembles further than a mouse.
const MAX_CLICK_DISTANCE: f32 = 24.0;

/// The pointer dot's radius and the width of its dark ring.
const POINTER_RADIUS: f32 = 13.0;
const POINTER_RING: f32 = 4.0;

/// egui's output for the panel, tessellated.
#[derive(Debug)]
pub struct Drawn {
    pub textures: TexturesDelta,
    pub primitives: Vec<ClippedPrimitive>,
    pub pixels_per_point: f32,
}

/// What a lobby frame shows and costs.
#[derive(Debug, Default)]
pub struct UiFrame {
    /// The panel's new image, or `None` to keep the last one.
    pub drawn: Option<Drawn>,
    /// Where the panel is, or `None` while it is hidden.
    pub panel: Option<QuadPlacement>,
    /// The aim ray's quad: its pose and its width and length in metres.
    pub ray: Option<(Pose, [f32; 2])>,
    /// A hand to tick: the pointer moved onto another control.
    pub tick: Option<Hand>,
    /// egui's input, layout and shapes.
    pub run: Duration,
    /// egui's tessellation.
    pub tessellate: Duration,
}

/// The lobby's egui context and pointer.
pub struct LobbyUi {
    ctx: egui::Context,
    router: PointerRouter,
    placement: QuadPlacement,
    /// Whether the panel was placed in front of a tracked head since it
    /// last appeared.
    placed: bool,
    /// Whether it was placed below the head, for the calibration.
    lowered: bool,
    screens: ScreenState,
    started: Instant,
    last_frame: Option<Instant>,
    /// When an animation or countdown needs the next draw.
    next_draw: Option<Instant>,
    hovered: Option<Id>,
    visible: bool,
    max_texture_side: usize,
}

impl std::fmt::Debug for LobbyUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LobbyUi")
            .field("placement", &self.placement)
            .field("visible", &self.visible)
            .finish_non_exhaustive()
    }
}

impl LobbyUi {
    /// A context with only `fonts`, for a GPU whose textures are at most
    /// `max_texture_side` pixels on a side.
    #[must_use]
    pub fn new(fonts: &Fonts, max_texture_side: usize, now: Instant) -> Self {
        let ctx = egui::Context::default();
        ctx.set_fonts(fonts.definitions());
        ctx.options_mut(|options| options.input_options.max_click_dist = MAX_CLICK_DISTANCE);
        let size_m = [PANEL_WIDTH_M, PANEL_WIDTH_M * PANEL.y / PANEL.x];
        Self {
            ctx,
            router: PointerRouter::default(),
            placement: QuadPlacement {
                pose: DEFAULT_PANEL,
                size_m,
                size_points: PANEL,
            },
            placed: false,
            lowered: false,
            screens: ScreenState::default(),
            started: now,
            last_frame: None,
            next_draw: None,
            hovered: None,
            visible: false,
            max_texture_side,
        }
    }

    /// The panel's size in pixels, for its swapchain.
    #[must_use]
    pub fn size_px() -> [u32; 2] {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the panel's size is a small whole number"
        )]
        let size = [PANEL.x as u32, PANEL.y as u32];
        size
    }

    /// Places the panel in front of `head` once it is tracked, each time the
    /// panel appears, and when the calibration starts or stops showing the
    /// band, which puts it below the head.
    fn place(&mut self, lobby: &Lobby, head: Option<Pose>) {
        let lowered = lobby.is_calibrating();
        if lowered != self.lowered {
            self.lowered = lowered;
            self.placed = false;
        }
        let Some(head) = head.filter(|_| !self.placed) else {
            return;
        };
        let QuadPlacement {
            size_m,
            size_points,
            ..
        } = self.placement;
        self.placement = if lowered {
            QuadPlacement::facing_below(
                &head,
                PANEL_DISTANCE_M,
                CALIBRATION_PITCH,
                size_m,
                size_points,
            )
        } else {
            QuadPlacement::facing(&head, PANEL_DISTANCE_M, size_m, size_points)
        };
        self.placed = true;
    }

    /// Runs one frame at `now` with `input`, and draws the screen if it
    /// changed.
    pub fn frame(&mut self, lobby: &mut Lobby, input: &ControllerState, now: Instant) -> UiFrame {
        let elapsed = self
            .last_frame
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last));
        self.last_frame = Some(now);
        let mut frame = UiFrame::default();

        let routed = self.router.update(&self.placement, input, elapsed);
        if routed.menu_pressed {
            lobby.menu_button();
        }
        let visible = lobby.screen() != Screen::Hidden;
        let appeared = visible && !self.visible;
        self.visible = visible;
        if !visible {
            self.placed = false;
            return frame;
        }
        self.place(lobby, input.head);
        frame.panel = Some(self.placement);
        frame.ray = routed.ray.map(|(aim, reach)| {
            let eye = input.head.map_or(aim.position, |head| head.position);
            ray_quad(&aim, reach, eye)
        });

        let due = self.next_draw.is_some_and(|at| at <= now);
        let changed = lobby.take_changed();
        if !(appeared || changed || due || !routed.events.is_empty() || routed.scroll != 0.0) {
            return frame;
        }
        let mut raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, PANEL)),
            time: Some(now.saturating_duration_since(self.started).as_secs_f64()),
            predicted_dt: elapsed.as_secs_f32(),
            max_texture_side: Some(self.max_texture_side),
            events: routed.events,
            focused: true,
            ..RawInput::default()
        };
        raw.viewports
            .entry(ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(1.0);
        let time = now.saturating_duration_since(self.started).as_secs_f64();
        let mut hovered = None;
        let mut next_draw = None;
        let started = Instant::now();
        let output = self.ctx.run_ui(raw, |ui| {
            let mut kit = Kit::new(ui, time);
            screens::draw(&mut kit, lobby, &mut self.screens, routed.scroll, now);
            hovered = kit.hovered;
            next_draw = match (kit.animating, kit.repaint_after) {
                (true, after) => {
                    Some(after.map_or(ANIMATION_INTERVAL, |after| after.min(ANIMATION_INTERVAL)))
                }
                (false, after) => after,
            };
            if let Some(pointer) = routed.pointer {
                let painter = ui
                    .ctx()
                    .layer_painter(LayerId::new(Order::Foreground, Id::unique("pointer")));
                painter.circle_filled(pointer, POINTER_RADIUS, WELL);
                painter.circle_filled(pointer, POINTER_RADIUS - POINTER_RING, Color32::WHITE);
            }
        });
        frame.run = started.elapsed();
        let egui_delay = output
            .viewport_output
            .get(&ViewportId::ROOT)
            .map_or(Duration::MAX, |viewport| viewport.repaint_delay);
        let delay = next_draw.map_or(egui_delay, |delay| delay.min(egui_delay));
        self.next_draw = (delay < Duration::MAX).then(|| now + delay);

        if hovered.is_some() && hovered != self.hovered {
            frame.tick = Some(self.router.owner());
        }
        self.hovered = hovered;

        let started = Instant::now();
        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        frame.tessellate = started.elapsed();
        frame.drawn = Some(Drawn {
            textures: output.textures_delta,
            primitives,
            pixels_per_point: output.pixels_per_point,
        });
        frame
    }
}

#[cfg(test)]
mod tests {
    use egui::pos2;

    use super::super::model::PAIRING_TIME;

    use super::super::scenes;
    use super::*;

    /// Once the pairing code ran out, the screen waits for the PC.
    #[test]
    fn an_expired_pairing_code_is_not_drawn_again() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "2-pairing")
            .expect("the pairing scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let input = scenes::input(None, false);
        let expired = started + PAIRING_TIME;
        // egui draws its first frames more than once.
        let draws_in_second = |ui: &mut LobbyUi, lobby: &mut Lobby, second: u64| {
            (0..100)
                .filter(|step| {
                    let now = expired + Duration::from_millis(second * 1000 + step * 10);
                    let drawn = ui.frame(lobby, &input, now).drawn;
                    drawn.map(|mut drawn| drawn.textures.clear()).is_some()
                })
                .count()
        };
        assert!(draws_in_second(&mut ui, &mut scene.lobby, 0) > 0);
        assert_eq!(draws_in_second(&mut ui, &mut scene.lobby, 1), 0);
    }

    /// The back button is 57 pixels tall, from 23 to 80. A ray 6 pixels
    /// above it still clicks it.
    #[test]
    fn a_ray_just_off_a_short_control_still_clicks_it() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "3a-connecting")
            .expect("the connecting scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let mut input = scenes::input(Some(pos2(80.0, 17.0)), false);
        let mut now = started;
        for trigger in [0.0, 1.0, 0.0] {
            input.hands[1].trigger = trigger;
            if let Some(mut drawn) = ui.frame(&mut scene.lobby, &input, now).drawn {
                drawn.textures.clear();
            }
            now += Duration::from_millis(100);
        }
        assert_eq!(scene.lobby.screen(), Screen::Pcs);
    }

    /// A hard trigger pull tilts the controller, so the pointer moves well
    /// past egui's click distance between press and release.
    #[test]
    fn a_press_that_moves_the_pointer_still_clicks() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "3a-connecting")
            .expect("the connecting scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let mut now = started;
        for (pointer, trigger) in [
            (pos2(80.0, 25.0), 0.0),
            (pos2(80.0, 25.0), 1.0),
            (pos2(80.0, 160.0), 1.0),
            (pos2(80.0, 160.0), 0.0),
        ] {
            let mut input = scenes::input(Some(pointer), false);
            input.hands[1].trigger = trigger;
            if let Some(mut drawn) = ui.frame(&mut scene.lobby, &input, now).drawn {
                drawn.textures.clear();
            }
            now += Duration::from_millis(100);
        }
        assert_eq!(scene.lobby.screen(), Screen::Pcs);
    }

    /// The controller tilts while the trigger travels to the press point,
    /// so the press lands where the pointer was when the pull began.
    #[test]
    fn a_press_lands_where_the_pull_began() {
        let Some(fonts) = Fonts::for_test() else {
            return;
        };
        let config = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let mut scene = scenes::all(config.path(), started)
            .into_iter()
            .find(|scene| scene.name == "3a-connecting")
            .expect("the connecting scene");
        let mut ui = LobbyUi::new(&fonts, 8192, started);
        let mut now = started;
        for (pointer, trigger) in [
            (pos2(80.0, 25.0), 0.0),
            (pos2(80.0, 90.0), 0.4),
            (pos2(80.0, 160.0), 1.0),
            (pos2(80.0, 160.0), 0.0),
        ] {
            let mut input = scenes::input(Some(pointer), false);
            input.hands[1].trigger = trigger;
            if let Some(mut drawn) = ui.frame(&mut scene.lobby, &input, now).drawn {
                drawn.textures.clear();
            }
            now += Duration::from_millis(100);
        }
        assert_eq!(scene.lobby.screen(), Screen::Pcs);
    }
}
