//! Compare the headset panel with the CPU render of each lobby screen.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use kestrel_client_core::FrameSink as _;
use kestrel_client_xr::panel::{DrawStats, PanelOptions, QuadPose};
use kestrel_client_xr::{Headset, HeadsetOptions};

use crate::raster::{Canvas, Textures, save_png};
use crate::{Fonts, LobbyUi, scenes};

/// One frame's lobby work.
#[derive(Default)]
struct FrameCost {
    /// egui's input, layout, shapes and tessellation, when it drew.
    ui: Option<Duration>,
    draw: Option<DrawStats>,
}

/// Times in milliseconds: median, 95th percentile and maximum.
fn summary(mut values: Vec<Duration>) -> String {
    if values.is_empty() {
        return "-".to_owned();
    }
    values.sort_unstable();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "indexes into a short list"
    )]
    let at = |quantile: f64| {
        let index = ((values.len() - 1) as f64 * quantile).round() as usize;
        format!("{:.3}", values[index].as_secs_f64() * 1000.0)
    };
    format!("{} / {} / {}", at(0.5), at(0.95), at(1.0))
}

fn report(name: &str, costs: &[FrameCost]) {
    let drawn: Vec<&FrameCost> = costs.iter().filter(|cost| cost.ui.is_some()).collect();
    let cpu = drawn
        .iter()
        .map(|cost| {
            let draw = cost.draw.unwrap_or_default();
            cost.ui.unwrap_or_default() + draw.prepare + draw.submit
        })
        .collect();
    let gpu = drawn
        .iter()
        .filter_map(|cost| cost.draw.and_then(|draw| draw.previous_gpu))
        .collect();
    let wait = drawn
        .iter()
        .filter_map(|cost| cost.draw.map(|draw| draw.wait))
        .collect();
    println!(
        "{name}: {} of {} frames drawn; CPU {} ms, GPU {} ms, fence wait {} ms \
         (median / p95 / max)",
        drawn.len(),
        costs.len(),
        summary(cpu),
        summary(gpu),
        summary(wait),
    );
}

/// Runs each lobby screen through the panel on the headset: the scene's
/// frames, then a read back of the panel saved as a PNG in
/// `KESTREL_LOBBY_SHOTS`, compared with the CPU render of the same
/// output. Then times frames on a still screen, the searching list and
/// a pointer sweeping the panel. Needs an OpenXR runtime; on the desktop
/// run it with `monado-service` (docs/lobby.md).
#[test]
#[ignore = "needs an OpenXR runtime"]
fn lobby_screens_on_the_headset() {
    let fonts = Fonts::load().expect("the lobby's fonts");
    let shots = std::env::var_os("KESTREL_LOBBY_SHOTS").map(PathBuf::from);
    if let Some(dir) = &shots {
        std::fs::create_dir_all(dir).expect("the shots directory can be created");
    }
    let mut headset = Headset::new(&HeadsetOptions::default()).expect("an OpenXR session");
    headset
        .add_panel(PanelOptions {
            size_px: LobbyUi::size_px(),
            capture: true,
        })
        .expect("the panel");
    let [width, height] = LobbyUi::size_px().map(|side| side as usize);
    let config = tempfile::tempdir().expect("a temporary directory");
    let started = Instant::now();
    for mut scene in scenes::all(config.path(), started) {
        let mut frames = scenes::frames(&mut scene, &fonts, started);
        let mut cpu = Textures::default();
        let count = frames.len();
        let panel = headset.sink.panel_mut().expect("the panel");
        let mut last = None;
        for (index, frame) in frames.iter_mut().enumerate() {
            if index + 1 == count {
                panel.capture_next_draw();
                let mut canvas = Canvas::new(width, height);
                // The CPU render needs the textures before this frame's
                // changes are cleared by the panel.
                let mut copy = frame.textures.clone();
                copy.free.clear();
                cpu.apply(&mut copy);
                canvas.draw(&cpu, &frame.primitives, frame.pixels_per_point);
                last = Some(canvas);
            } else {
                cpu.apply(&mut frame.textures.clone());
            }
            panel
                .draw(
                    &mut frame.textures,
                    &frame.primitives,
                    frame.pixels_per_point,
                )
                .expect("the panel draws");
        }
        panel.show(Some(QuadPose {
            pose: scenes::placement().pose,
            size_m: scenes::placement().size_m,
        }));
        let image = panel.take_capture().expect("the last draw was read back");
        let timing = headset.sink.wait_frame().expect("a frame");
        headset
            .sink
            .present(&timing, [None, None])
            .expect("the frame ends with the panel");
        let straight = image.straight_alpha();
        let canvas = last.expect("the scene drew");
        let mut differ = 0usize;
        let mut most = 0u8;
        for (index, pixel) in straight.as_chunks::<4>().0.iter().enumerate() {
            let expected = canvas.srgba(index % width, index / width);
            let difference = pixel
                .iter()
                .zip(expected)
                .map(|(a, b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            if difference > 2 {
                differ += 1;
            }
            most = most.max(difference);
        }
        println!(
            "{}: {differ} of {} pixels differ from the CPU render by more than 2, \
             at most by {most}",
            scene.name,
            width * height
        );
        // The GPU's rasterisation and filtering differ from the CPU
        // render's at some edges, so up to 1% of the pixels may differ.
        assert!(
            differ < width * height / 100,
            "{}: {differ} pixels differ",
            scene.name
        );
        if let Some(dir) = &shots {
            save_png(
                &dir.join(format!("{}.png", scene.name)),
                image.width,
                image.height,
                &straight,
            );
        }
    }
    timed_frames(&mut headset, &fonts, config.path());
}

/// Times the lobby's frames as lobby mode runs them.
fn timed_frames(headset: &mut Headset, fonts: &Fonts, config: &std::path::Path) {
    let started = Instant::now();
    let mut scenes = scenes::all(config, started);
    for (name, index, sweep) in [
        ("settings, pointer still", 6, false),
        ("PCs, searching", 0, false),
        ("PCs, pointer sweeping", 0, true),
    ] {
        let scene = &mut scenes[index];
        let mut ui = LobbyUi::new(fonts, 8192, Instant::now());
        let mut costs = Vec::new();
        let placement = scenes::placement();
        for frame in 0..300u16 {
            let timing = headset.sink.wait_frame().expect("a frame");
            let pointer = if sweep {
                let phase = f32::from(frame) / 40.0;
                Some(egui::pos2(
                    640.0 + 500.0 * phase.sin(),
                    400.0 + 300.0 * (2.0 * phase).sin(),
                ))
            } else {
                scene.pointer
            };
            let input = scenes::input(pointer, false);
            let mut output = ui.frame(&mut scene.lobby, &input, Instant::now());
            let mut cost = FrameCost::default();
            let panel = headset.sink.panel_mut().expect("the panel");
            if let Some(drawn) = &mut output.drawn {
                cost.ui = Some(output.run + output.tessellate);
                cost.draw = Some(
                    panel
                        .draw(
                            &mut drawn.textures,
                            &drawn.primitives,
                            drawn.pixels_per_point,
                        )
                        .expect("the panel draws"),
                );
            }
            panel.show(Some(QuadPose {
                pose: placement.pose,
                size_m: placement.size_m,
            }));
            panel.show_ray(output.ray.map(|(pose, size_m)| QuadPose { pose, size_m }));
            headset
                .sink
                .present(&timing, [None, None])
                .expect("the frame ends with the panel");
            costs.push(cost);
        }
        report(name, &costs);
    }
}
