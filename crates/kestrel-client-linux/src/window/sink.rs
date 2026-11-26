//! Shows both eyes side by side with a status bar below them.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use kestrel_client::{EyeView, FrameSink, FrameTiming, SinkError, Summary};
use kestrel_decode::{FrameStorage, Nv12Planes};
use kestrel_proto::frame::Foveation;
use kestrel_transport::XrClock;
use softbuffer::{SoftBufferError, Surface};
use winit::window::Window;

use super::canvas::{Canvas, GLYPH_SIZE, text_width};
use super::convert::{Scale, nv12_to_rgb};
use crate::pacer::Pacer;

const LETTERBOX: u32 = 0x0023_2a33;
const BAR: u32 = 0x0012_171d;
const TEXT: u32 = 0x00e6_ebf0;
const TEXT_DIM: u32 = 0x0086_93a3;
const STREAMING: u32 = 0x005f_b3a1;
const WAITING: u32 = 0x00d9_b36c;
const STOPPED: u32 = 0x00d9_776c;

const BAR_HEIGHT: usize = GLYPH_SIZE + 16;
const PADDING: usize = 12;
/// Space between the two eyes.
const GUTTER: usize = 8;

/// What the status bar says about the connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Connection {
    Connecting,
    /// The pairing code, as the user types it on the PC.
    Pairing(String),
    Streaming,
    Reconnecting,
    Stopped(String),
}

/// What the window says about the stream.
#[derive(Debug)]
pub struct Hud {
    server: String,
    pub connection: Connection,
    pub summary: Option<Summary>,
}

#[derive(Debug)]
pub struct WindowSink {
    window: Arc<Window>,
    surface: Surface<Arc<Window>, Arc<Window>>,
    pacer: Pacer,
    clock: XrClock,
    eyes: [EyeImage; 2],
    pub hud: Hud,
}

/// One eye's decoded picture in system memory.
#[derive(Debug, Clone, Copy)]
struct EyePicture<'a> {
    planes: &'a Nv12Planes,
    size: (usize, usize),
    is_new: bool,
    foveation: Option<Foveation>,
}

/// An eye converted to RGB at the size it is shown.
#[derive(Debug, Default)]
struct EyeImage {
    pixels: Vec<u32>,
    width: usize,
    height: usize,
}

impl WindowSink {
    pub fn new(
        window: Arc<Window>,
        surface: Surface<Arc<Window>, Arc<Window>>,
        clock: XrClock,
        server: String,
    ) -> Self {
        Self {
            window,
            surface,
            pacer: Pacer::new(clock.clone(), 90_000),
            clock,
            eyes: [EyeImage::default(), EyeImage::default()],
            hud: Hud {
                server,
                connection: Connection::Connecting,
                summary: None,
            },
        }
    }

    fn draw(&mut self, eyes: [Option<EyeView<'_>>; 2]) -> Result<(), SinkError> {
        let size = self.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(());
        };
        self.surface
            .resize(width, height)
            .map_err(|error| drawing(&error))?;
        let mut buffer = self.surface.buffer_mut().map_err(|error| drawing(&error))?;
        let mut canvas = Canvas {
            pixels: &mut buffer,
            width: width.get() as usize,
            height: height.get() as usize,
        };
        let pictures = eyes.map(|view| {
            let view = view?;
            let decoded = &view.frame.decoded;
            match &decoded.storage {
                FrameStorage::Cpu(planes) => Some(EyePicture {
                    planes,
                    size: (decoded.width as usize, decoded.height as usize),
                    is_new: view.is_new,
                    foveation: view.frame.metadata.foveation,
                }),
                _ => None,
            }
        });
        compose(&mut canvas, &mut self.eyes, pictures, &self.hud);
        buffer.present().map_err(|error| drawing(&error))
    }
}

/// Draws the eyes, or a message while there are none, and the status bar.
/// An eye is converted again only when it is new or its size on screen
/// changed.
fn compose(
    canvas: &mut Canvas<'_>,
    images: &mut [EyeImage; 2],
    pictures: [Option<EyePicture<'_>>; 2],
    hud: &Hud,
) {
    let (width, height) = (canvas.width, canvas.height);
    canvas.fill(0, 0, width, height, LETTERBOX);
    let video_height = height.saturating_sub(BAR_HEIGHT);
    let half = width / 2;
    let area = (half.saturating_sub(GUTTER / 2), video_height);
    let mut shown = false;
    for (index, (picture, image)) in pictures.into_iter().zip(images).enumerate() {
        let Some(picture) = picture else { continue };
        let target = fit(
            Scale::eye_size(picture.size, picture.foveation.as_ref()),
            area,
        );
        if picture.is_new || (image.width, image.height) != target {
            image.pixels.resize(target.0 * target.1, 0);
            (image.width, image.height) = target;
            let scale = Scale {
                source: picture.size,
                target,
                foveation: picture.foveation,
            };
            nv12_to_rgb(picture.planes, scale, &mut image.pixels);
        }
        // The eyes meet at the gutter in the middle of the window.
        let x = if index == 0 {
            area.0 - target.0
        } else {
            half + GUTTER / 2
        };
        let y = (video_height - target.1) / 2;
        canvas.blit(x, y, target.0, &image.pixels);
        shown = true;
    }
    if !shown {
        let message = hud.idle_message();
        let x = width.saturating_sub(text_width(&message)) / 2;
        let y = video_height.saturating_sub(GLYPH_SIZE) / 2;
        canvas.text(x, y, &message, TEXT_DIM);
    }
    hud.draw_bar(canvas);
}

impl Hud {
    fn idle_message(&self) -> String {
        match &self.connection {
            Connection::Connecting => format!("Connecting to {}", self.server),
            Connection::Pairing(code) => format!("Enter {code} on the PC to pair"),
            Connection::Streaming => "Waiting for the first keyframe".to_owned(),
            Connection::Reconnecting => format!("Link lost. Reconnecting to {}", self.server),
            Connection::Stopped(reason) => format!("Stopped: {reason}"),
        }
    }

    fn draw_bar(&self, canvas: &mut Canvas<'_>) {
        let top = canvas.height.saturating_sub(BAR_HEIGHT);
        canvas.fill(0, top, canvas.width, BAR_HEIGHT, BAR);
        let y = top + (BAR_HEIGHT - GLYPH_SIZE) / 2;

        let (color, label) = match &self.connection {
            Connection::Connecting => (WAITING, "Connecting"),
            Connection::Pairing(_) => (WAITING, "Pairing"),
            Connection::Streaming => (STREAMING, "Streaming"),
            Connection::Reconnecting => (WAITING, "Reconnecting"),
            Connection::Stopped(_) => (STOPPED, "Stopped"),
        };
        let dot = GLYPH_SIZE / 2;
        canvas.fill(PADDING, y + dot / 2, dot, dot, color);
        let x = canvas.text(PADDING + dot + PADDING, y, label, TEXT);
        let status_end = canvas.text(x + GLYPH_SIZE, y, &self.server, TEXT_DIM);

        // Numbers from before a lost link would read as current.
        let (Connection::Streaming, Some(summary)) = (&self.connection, &self.summary) else {
            return;
        };
        let segments = readout(summary);
        let total: usize = segments.iter().map(|(text, _)| text_width(text)).sum();
        let Some(mut x) = canvas
            .width
            .checked_sub(total + PADDING)
            .filter(|&x| x >= status_end + GLYPH_SIZE)
        else {
            return;
        };
        for (text, bright) in &segments {
            x = canvas.text(x, y, text, if *bright { TEXT } else { TEXT_DIM });
        }
    }
}

/// The numbers on the right of the status bar, with values bright and
/// units dim.
fn readout(summary: &Summary) -> Vec<(String, bool)> {
    let millis = |time: Option<Duration>| {
        time.map_or_else(
            || "-".to_owned(),
            |time| format!("{:.1}", time.as_secs_f64() * 1e3),
        )
    };
    vec![
        (format!("{:.0}", summary.fps), true),
        (" fps  decode ".to_owned(), false),
        (millis(summary.decode), true),
        (" ms  latency ".to_owned(), false),
        (millis(summary.latency), true),
        (" ms  missing ".to_owned(), false),
        (summary.missing.to_string(), true),
    ]
}

/// softbuffer's error holds raw handles and is not `Send`, so only its
/// message is kept.
fn drawing(error: &SoftBufferError) -> SinkError {
    format!("cannot draw to the window: {error}").into()
}

/// The largest size with `source`'s aspect ratio that fits in `area`.
fn fit(source: (usize, usize), area: (usize, usize)) -> (usize, usize) {
    if source.0 == 0 || source.1 == 0 {
        return (0, 0);
    }
    let width = area.0.min(area.1 * source.0 / source.1);
    (width, width * source.1 / source.0)
}

impl FrameSink for WindowSink {
    fn set_refresh_rate(&mut self, millihertz: u32) {
        self.pacer.set_rate(millihertz);
    }

    fn wait_frame(&mut self) -> Result<FrameTiming, SinkError> {
        Ok(FrameTiming {
            predicted_display_time: self.pacer.wait(),
            predicted_display_period_ns: self.pacer.interval_ns(),
        })
    }

    fn present(
        &mut self,
        _timing: &FrameTiming,
        eyes: [Option<EyeView<'_>>; 2],
    ) -> Result<i64, SinkError> {
        self.draw(eyes)?;
        Ok(self.clock.now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hud(connection: Connection) -> Hud {
        Hud {
            server: "127.0.0.1:9870".into(),
            connection,
            summary: Some(Summary {
                fps: 90.0,
                presented: 180,
                superseded: 0,
                missing: 0,
                decode: Some(Duration::from_micros(3700)),
                latency: Some(Duration::from_micros(15_100)),
                client: Some(Duration::from_micros(12_500)),
            }),
        }
    }

    /// A picture of one luma value with neutral chroma.
    fn grey(size: (usize, usize), luma: u8) -> Nv12Planes {
        Nv12Planes {
            y: vec![luma; size.0 * size.1],
            uv: vec![128; size.0 * size.1 / 2],
            y_stride: size.0,
            uv_stride: size.0,
        }
    }

    fn compose_into(
        size: (usize, usize),
        pictures: [Option<EyePicture<'_>>; 2],
        hud: &Hud,
    ) -> Vec<u32> {
        let mut pixels = vec![0; size.0 * size.1];
        let mut canvas = Canvas {
            pixels: &mut pixels,
            width: size.0,
            height: size.1,
        };
        compose(&mut canvas, &mut Default::default(), pictures, hud);
        pixels
    }

    #[test]
    fn eyes_sit_side_by_side_above_the_status_bar() {
        let size = (1280, 720);
        let eye = (1832, 1920);
        let (left, right) = (grey(eye, 60), grey(eye, 200));
        let picture = |planes| {
            Some(EyePicture {
                planes,
                size: eye,
                is_new: true,
                foveation: None,
            })
        };
        let pixels = compose_into(
            size,
            [picture(&left), picture(&right)],
            &hud(Connection::Streaming),
        );
        let at = |x: usize, y: usize| pixels[y * size.0 + x];
        let middle = (720 - BAR_HEIGHT) / 2;
        assert_eq!(at(640 - GUTTER / 2 - 10, middle), 0x003c_3c3c);
        assert_eq!(at(640 + GUTTER / 2 + 10, middle), 0x00c8_c8c8);
        assert_eq!(at(640, middle), LETTERBOX);
        assert_eq!(at(5, 2), LETTERBOX);
        assert_eq!(at(1, 719), BAR);
        let bar = &pixels[(720 - BAR_HEIGHT) * size.0..];
        assert!(bar.contains(&STREAMING));
        assert!(bar.contains(&TEXT));
    }

    #[test]
    fn without_frames_the_window_says_why() {
        let size = (1280, 720);
        let pixels = compose_into(size, [None, None], &hud(Connection::Connecting));
        let video = &pixels[..(720 - BAR_HEIGHT) * size.0];
        assert!(video.contains(&TEXT_DIM));
        let bar = &pixels[(720 - BAR_HEIGHT) * size.0..];
        assert!(bar.contains(&WAITING));
    }

    #[test]
    fn fit_keeps_the_aspect_ratio() {
        assert_eq!(fit((1832, 1920), (636, 688)), (636, 666));
        assert_eq!(fit((1832, 1920), (900, 400)), (381, 399));
        assert_eq!(fit((0, 10), (100, 100)), (0, 0));
    }
}
