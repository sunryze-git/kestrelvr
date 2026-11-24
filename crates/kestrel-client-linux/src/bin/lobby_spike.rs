//! Headset lobby spike (docs/spikes/headset-lobby.md). Shows a mock lobby
//! as an OpenXR quad layer, drawn with egui on the client's Vulkan device.
//! A script or the right controller drives the pointer. At the end it prints
//! what the frames cost and, with `--png`, saves the quad's image.
//!
//! On the Steam Frame, start it inside Steam Linux Runtime 4 as
//! `kestrel-client`, the name `SteamVR` keeps the client's settings under.

use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use clap::{Parser, ValueEnum};
use kestrel_client::xr::lobby::egui::{self, Pos2, Rect, Vec2};
use kestrel_client::xr::lobby::{
    LobbyFrame, LobbyImage, LobbyOptions, PointerInput, QuadPlacement,
};
use kestrel_client::xr::{Headset, HeadsetOptions};
use kestrel_client::{FrameSink as _, PoseSource as _};
use kestrel_proto::input::InputRecord;
use kestrel_proto::{Hand, PoseFlags};
use tracing_subscriber::EnvFilter;

/// The font inside Steam Linux Runtime 4.
const DEFAULT_FONT: &str = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";

/// Where the scripted ray starts: below and right of the quad, like a right
/// hand, this far in front of it.
const SCRIPT_RAY_DISTANCE_M: f32 = 0.5;

#[derive(Debug, Parser)]
#[command(about = "Headset lobby spike: an egui quad layer in the OpenXR session")]
struct Args {
    /// Frames to show.
    #[arg(long, default_value_t = 900)]
    frames: u32,
    /// TrueType or OpenType font for all text.
    #[arg(long, default_value = DEFAULT_FONT)]
    font: PathBuf,
    /// Save the quad's image as a PNG, read back after the scripted click.
    #[arg(long, value_name = "FILE")]
    png: Option<PathBuf>,
    /// What drives the pointer.
    #[arg(long, value_enum, default_value_t = PointerSource::Script)]
    pointer: PointerSource,
    /// Swapchain width in pixels; the height follows the quad's aspect.
    #[arg(long, default_value_t = 1280)]
    width_px: u32,
    /// Pixels per egui point.
    #[arg(long, default_value_t = 2.0)]
    pixels_per_point: f32,
    /// Quad width in metres; it is 1.6 times as wide as it is high.
    #[arg(long, default_value_t = 1.0)]
    width_m: f32,
    /// Distance from the head to the quad in metres.
    #[arg(long, default_value_t = 1.2)]
    distance_m: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum PointerSource {
    /// A scripted ray that moves to the Pair button, clicks it and moves on.
    Script,
    /// The right controller's aim pose and trigger.
    Controller,
}

const ASPECT: f32 = 1.6;

/// Frames of the script: move to the Pair button, press, release, move to
/// the second PC's row and capture, then sweep the quad.
const SCRIPT_ARRIVE: u32 = 60;
const SCRIPT_PRESS: u32 = 70;
const SCRIPT_RELEASE: u32 = 76;
const SCRIPT_HOVER: u32 = 110;
const SCRIPT_CAPTURE: u32 = 120;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();
    let font = std::fs::read(&args.font)
        .with_context(|| format!("cannot read the font {}", args.font.display()))?;

    let mut headset =
        Headset::new(HeadsetOptions::default()).context("cannot start the OpenXR session")?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "swapchain sizes are small positive numbers"
    )]
    let height_px = (args.width_px as f32 / ASPECT).round() as u32;
    let size_m = [args.width_m, args.width_m / ASPECT];
    // Declared after `headset`, so it is dropped first.
    let mut lobby = headset
        .lobby(LobbyOptions {
            size_px: [args.width_px, height_px],
            pixels_per_point: args.pixels_per_point,
            size_m,
            font,
            capture: args.png.is_some(),
        })
        .context("cannot create the lobby")?;

    let mut mock = MockLobby::default();
    let mut frames = Vec::with_capacity(args.frames as usize);
    let mut records = Vec::new();
    let mut placed = false;
    let mut tracked_controller_frames = 0u32;
    let mut display_period_ns = 0;
    let started = Instant::now();
    for index in 0..args.frames {
        let timing = headset
            .sink
            .wait_frame()
            .map_err(|error| anyhow::anyhow!(error))?;
        display_period_ns = timing.predicted_display_period_ns;
        records.clear();
        headset
            .poses
            .sample(timing.predicted_display_time, &mut records);
        if !placed && let Some(head) = valid_head(&records) {
            let placement = QuadPlacement::facing(
                &head,
                args.distance_m,
                size_m,
                lobby.placement().size_points,
            );
            lobby.place(placement.pose);
            tracing::info!("quad placed {} m ahead of the head", args.distance_m);
            placed = true;
        }
        let controller = right_controller(&records);
        if controller.aim.is_some() {
            tracked_controller_frames += 1;
        }
        let input = match args.pointer {
            PointerSource::Controller => controller,
            PointerSource::Script => script(index, lobby.placement(), &mock),
        };
        if args.png.is_some() && index == SCRIPT_CAPTURE {
            lobby.capture_next_frame();
        }
        let frame = lobby.frame(&mut headset.sink, &timing, input, |ui| mock.show(ui))?;
        frames.push(frame);
        if let (Some(path), Some(image)) = (&args.png, lobby.take_capture()) {
            save_png(path, &image)?;
            println!("saved {}", path.display());
        }
    }
    let elapsed = started.elapsed();
    drop(lobby);

    println!(
        "{} frames in {:.1} s, display period {:.2} ms",
        frames.len(),
        elapsed.as_secs_f64(),
        Duration::from_nanos(display_period_ns.unsigned_abs()).as_secs_f64() * 1000.0,
    );
    println!(
        "{} frames, {} with should_render, right controller tracked in {}, Pair clicked {} times",
        frames.len(),
        frames.iter().filter(|frame| frame.should_render).count(),
        tracked_controller_frames,
        mock.pair_clicks,
    );
    print_summary(&frames);
    Ok(())
}

/// The head pose, if it has a valid position and orientation.
fn valid_head(records: &[InputRecord]) -> Option<kestrel_proto::Pose> {
    records.iter().find_map(|record| match record {
        InputRecord::HeadPose(head)
            if head
                .flags
                .contains(PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID) =>
        {
            Some(head.pose)
        }
        _ => None,
    })
}

fn right_controller(records: &[InputRecord]) -> PointerInput {
    let mut input = PointerInput {
        aim: None,
        trigger: 0.0,
    };
    for record in records {
        match record {
            InputRecord::ControllerPose(pose)
                if pose.hand == Hand::Right
                    && pose
                        .flags
                        .contains(PoseFlags::ORIENTATION_VALID | PoseFlags::POSITION_VALID) =>
            {
                input.aim = Some(pose.aim);
            }
            InputRecord::ControllerInput(controller) if controller.hand == Hand::Right => {
                input.trigger = controller.trigger;
            }
            _ => {}
        }
    }
    input
}

/// The scripted ray for frame `index`.
fn script(index: u32, quad: &QuadPlacement, mock: &MockLobby) -> PointerInput {
    let size = quad.size_points;
    let start = Pos2::new(size.x * 0.1, size.y * 0.1);
    let pair = mock
        .pair_button
        .map_or(size.to_pos2() * 0.5, |rect| rect.center());
    let row = mock
        .second_row
        .map_or(size.to_pos2() * 0.5, |rect| rect.center());
    let (target, trigger) = match index {
        index if index < SCRIPT_ARRIVE => (start.lerp(pair, fraction(index, SCRIPT_ARRIVE)), 0.0),
        index if index < SCRIPT_PRESS => (pair, 0.0),
        index if index < SCRIPT_RELEASE => (pair, 1.0),
        index if index < SCRIPT_HOVER => (
            pair.lerp(
                row,
                fraction(index - SCRIPT_RELEASE, SCRIPT_HOVER - SCRIPT_RELEASE),
            ),
            0.0,
        ),
        index if index <= SCRIPT_CAPTURE + 2 => (row, 0.0),
        index => {
            // Sweep a figure of eight over the quad.
            #[expect(clippy::cast_precision_loss, reason = "frame counts are small")]
            let phase = index as f32 / 90.0;
            let offset = Vec2::new(phase.sin() * 0.4, (2.0 * phase).sin() * 0.3) * size;
            (size.to_pos2() * 0.5 + offset, 0.0)
        }
    };
    let from = Pos2::new(size.x * 0.75, size.y * 1.3);
    PointerInput {
        aim: Some(quad.ray_between(from, SCRIPT_RAY_DISTANCE_M, target)),
        trigger,
    }
}

fn fraction(step: u32, steps: u32) -> f32 {
    #[expect(clippy::cast_precision_loss, reason = "frame counts are small")]
    let fraction = step as f32 / steps as f32;
    fraction
}

/// Static lobby content with the controls the real lobby needs.
struct MockLobby {
    selected: usize,
    pairing: bool,
    pair_clicks: u32,
    refresh_hz: u32,
    bitrate_mbps: f32,
    address: String,
    /// Where the Pair button and the second PC's row were last drawn, for
    /// the script.
    pair_button: Option<Rect>,
    second_row: Option<Rect>,
}

impl Default for MockLobby {
    fn default() -> Self {
        Self {
            selected: 1,
            pairing: false,
            pair_clicks: 0,
            refresh_hz: 90,
            bitrate_mbps: 100.0,
            address: String::new(),
            pair_button: None,
            second_row: None,
        }
    }
}

/// Name, address and whether it is paired.
const PCS: [(&str, &str, bool); 3] = [
    ("desk-pc", "192.168.1.20:9870", true),
    ("workshop", "192.168.1.31:9870", false),
    ("living-room", "192.168.1.44:9870", false),
];

impl MockLobby {
    fn show(&mut self, ui: &mut egui::Ui) {
        let panel = egui::Frame::new()
            .fill(egui::Color32::from_rgb(28, 30, 34))
            .corner_radius(16.0)
            .inner_margin(20.0);
        panel.show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            ui.horizontal(|ui| {
                ui.heading("KestrelVR");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(if self.pairing {
                        "Pairing"
                    } else {
                        "Not connected"
                    });
                });
            });
            ui.separator();
            ui.columns(2, |columns| {
                self.pc_list(&mut columns[0]);
                self.details(&mut columns[1]);
            });
            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Refresh rate");
                for hz in [72, 90, 120] {
                    ui.radio_value(&mut self.refresh_hz, hz, format!("{hz} Hz"));
                }
            });
            ui.horizontal(|ui| {
                ui.label("Bitrate");
                ui.add(egui::Slider::new(&mut self.bitrate_mbps, 20.0..=200.0).suffix(" Mbit/s"));
            });
        });
    }

    fn pc_list(&mut self, ui: &mut egui::Ui) {
        ui.strong("PCs on this network");
        for (index, (name, address, paired)) in PCS.into_iter().enumerate() {
            let text = format!(
                "{name}\n{address}  {}",
                if paired { "Paired" } else { "Not paired" }
            );
            let row = ui.selectable_label(self.selected == index, text);
            if row.clicked() {
                self.selected = index;
                self.pairing = false;
            }
            if index == 1 {
                self.second_row = Some(row.rect);
            }
        }
        ui.add_space(8.0);
        ui.label("Add a PC by address");
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.address)
                    .hint_text("192.168.1.50:9870")
                    .desired_width(140.0),
            );
            let _ = ui.button("Add");
        });
    }

    fn details(&mut self, ui: &mut egui::Ui) {
        let (name, address, paired) = PCS[self.selected];
        ui.strong(name);
        ui.label(address);
        ui.add_space(8.0);
        if paired {
            let _ = ui.button("Connect");
            ui.add_space(8.0);
            ui.colored_label(
                egui::Color32::from_rgb(240, 120, 110),
                "Last connection failed: desk-pc did not answer. Check that kestrel-server is \
                 running on it.",
            );
        } else if self.pairing {
            ui.label("Pairing code");
            ui.label(egui::RichText::new("483 920").size(40.0).strong());
            ui.label("Enter this code on the PC with kestrel pair or in the dashboard.");
            if ui.button("Cancel").clicked() {
                self.pairing = false;
            }
        } else {
            let pair = ui.button("Pair");
            if pair.clicked() {
                self.pairing = true;
                self.pair_clicks += 1;
            }
            self.pair_button = Some(pair.rect);
        }
    }
}

/// Writes `image` as an 8-bit RGBA PNG with straight alpha.
fn save_png(path: &PathBuf, image: &LobbyImage) -> anyhow::Result<()> {
    let rgba: Vec<u8> = image
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|&[red, green, blue, alpha]| {
            let straight = |value: u8| {
                if alpha == 0 {
                    0
                } else {
                    let value = u16::from(value) * 255 / u16::from(alpha);
                    u8::try_from(value).unwrap_or(u8::MAX)
                }
            };
            [straight(red), straight(green), straight(blue), alpha]
        })
        .collect();
    let file = File::create(path).with_context(|| format!("cannot create {}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&rgba)?;
    writer.finish()?;
    Ok(())
}

/// Reads one stage's time from a frame.
type Stage = fn(&LobbyFrame) -> Option<Duration>;

/// Prints the median, 95th percentile and maximum of each stage, leaving
/// out the first frame, which builds the font atlas; that one is printed on
/// its own.
fn print_summary(frames: &[LobbyFrame]) {
    let Some((first, rest)) = frames.split_first() else {
        return;
    };
    let stages: [(&str, Stage); 8] = [
        ("run_ui", |frame| Some(frame.run_ui)),
        ("tessellate", |frame| Some(frame.tessellate)),
        ("cpu total", |frame| {
            Some(frame.run_ui + frame.tessellate + frame.prepare)
        }),
        ("acquire", |frame| Some(frame.acquire)),
        ("prepare", |frame| Some(frame.prepare)),
        ("submit", |frame| Some(frame.submit)),
        ("fence wait", |frame| Some(frame.wait)),
        ("gpu", |frame| frame.gpu),
    ];
    println!(
        "stage          first   median      p95      max   (ms, frames 2 to {})",
        frames.len()
    );
    for (name, stage) in stages {
        let mut values: Vec<Duration> = rest.iter().filter_map(stage).collect();
        values.sort_unstable();
        let first = stage(first).map_or_else(|| "-".to_owned(), ms);
        if values.is_empty() {
            println!("{name:<12} {first:>7}        -        -        -");
            continue;
        }
        let at = |quantile: f64| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "indexes into a short list"
            )]
            let index = ((values.len() - 1) as f64 * quantile).round() as usize;
            ms(values[index])
        };
        println!(
            "{name:<12} {first:>7} {:>8} {:>8} {:>8}",
            at(0.5),
            at(0.95),
            at(1.0)
        );
    }
    let last = frames.last().unwrap_or(first);
    println!(
        "last frame: {} vertices, {} indices, {} draws; first frame uploaded {} bytes of textures",
        last.vertices, last.indices, last.draws, first.uploaded_bytes
    );
}

fn ms(duration: Duration) -> String {
    format!("{:.3}", duration.as_secs_f64() * 1000.0)
}
