//! The desktop window. winit owns the main thread for window events; the
//! client's render loop runs on its own thread and draws with softbuffer,
//! as an OpenXR render loop would run apart from the platform's event loop.

mod canvas;
pub mod convert;
mod sink;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};

use anyhow::{Context, anyhow};
use kestrel_client::{Client, FrameSink, State};
use kestrel_transport::XrClock;
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowId};

use crate::poses::{DesktopPoses, Look};
use crate::telemetry::Telemetry;
use sink::{Connection, WindowSink};

/// Head rotation per pixel of mouse drag, in radians.
const LOOK_PER_PIXEL: f32 = 0.004;

/// How far mouse look tilts the head up or down, in radians.
const MAX_PITCH: f32 = 1.4;

/// What the render thread needs, handed over when the window exists.
struct Renderer {
    client: Client,
    clock: XrClock,
    motion: bool,
    telemetry: Telemetry,
    server: String,
}

struct App {
    renderer: Option<Renderer>,
    look: Arc<Mutex<Look>>,
    closing: Arc<AtomicBool>,
    window: Option<Arc<Window>>,
    render_thread: Option<JoinHandle<anyhow::Result<()>>>,
    /// Cursor position while the left button is held.
    drag: Option<PhysicalPosition<f64>>,
    cursor: PhysicalPosition<f64>,
    error: Option<anyhow::Error>,
}

/// Opens the window and streams until it is closed.
pub fn run(
    client: Client,
    clock: XrClock,
    motion: bool,
    telemetry: Telemetry,
    server: String,
) -> anyhow::Result<()> {
    let event_loop = EventLoop::new().context("cannot connect to the display server")?;
    let mut app = App {
        renderer: Some(Renderer {
            client,
            clock,
            motion,
            telemetry,
            server,
        }),
        look: Arc::default(),
        closing: Arc::default(),
        window: None,
        render_thread: None,
        drag: None,
        cursor: PhysicalPosition::default(),
        error: None,
    };
    event_loop.run_app(&mut app)?;
    app.closing.store(true, Ordering::Relaxed);
    if let Some(error) = app.error {
        return Err(error);
    }
    match app.render_thread.map(JoinHandle::join) {
        Some(Ok(result)) => result,
        Some(Err(_)) => Err(anyhow!("the render thread panicked")),
        None => Ok(()),
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Some(renderer) = self.renderer.take() else {
            return;
        };
        let attributes = Window::default_attributes()
            .with_title(format!("KestrelVR client: {}", renderer.server))
            .with_inner_size(LogicalSize::new(1280, 720));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                self.error = Some(anyhow!("cannot open a window: {error}"));
                event_loop.exit();
                return;
            }
        };
        let thread = thread::Builder::new().name("kestrel-render".into()).spawn({
            let window = Arc::clone(&window);
            let look = Arc::clone(&self.look);
            let closing = Arc::clone(&self.closing);
            move || render(&window, renderer, look, &closing)
        });
        match thread {
            Ok(thread) => self.render_thread = Some(thread),
            Err(error) => {
                self.error = Some(anyhow!("cannot start the render thread: {error}"));
                event_loop.exit();
            }
        }
        self.window = Some(window);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => {
                self.drag = (state == ElementState::Pressed).then_some(self.cursor);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = position;
                if let Some(previous) = self.drag.replace(position) {
                    #[expect(clippy::cast_possible_truncation, reason = "cursor deltas are small")]
                    let (dx, dy) = (
                        (position.x - previous.x) as f32,
                        (position.y - previous.y) as f32,
                    );
                    let mut look = self.look.lock().unwrap_or_else(PoisonError::into_inner);
                    // Dragging right turns the head right, which is a
                    // negative yaw about +Y; dragging up looks up.
                    look.yaw -= dx * LOOK_PER_PIXEL;
                    look.pitch = (look.pitch - dy * LOOK_PER_PIXEL).clamp(-MAX_PITCH, MAX_PITCH);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self
            .render_thread
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            event_loop.exit();
        }
    }
}

/// The render loop. After the client stops, it keeps the window showing why
/// until the window is closed.
fn render(
    window: &Arc<Window>,
    renderer: Renderer,
    look: Arc<Mutex<Look>>,
    closing: &AtomicBool,
) -> anyhow::Result<()> {
    let Renderer {
        mut client,
        clock,
        motion,
        mut telemetry,
        server,
    } = renderer;
    let context = softbuffer::Context::new(Arc::clone(window))
        .map_err(|error| anyhow!("cannot draw to the window: {error}"))?;
    let surface = softbuffer::Surface::new(&context, Arc::clone(window))
        .map_err(|error| anyhow!("cannot draw to the window: {error}"))?;
    let mut sink = WindowSink::new(Arc::clone(window), surface, clock, server);
    let mut poses = DesktopPoses::new(motion, look);
    let mut running = true;
    let mut code_announced = false;
    while !closing.load(Ordering::Relaxed) {
        if running {
            match client.run_frame(&mut sink, &mut poses) {
                Ok(()) => {
                    telemetry.add(&client.take_records())?;
                    if let Some(interval) = telemetry.summary_due(client.reassembly_stats())? {
                        sink.hud.summary = Some(interval.frames);
                    }
                    crate::announce_pairing(client.state(), &mut code_announced);
                    sink.hud.connection = match client.state() {
                        State::Connecting => Connection::Connecting,
                        State::Pairing(code) => Connection::Pairing(code.to_string()),
                        State::Streaming(_) => Connection::Streaming,
                        State::Reconnecting => Connection::Reconnecting,
                        State::Closed(cause) => Connection::Stopped(
                            kestrel_client::Error::Closed(cause.clone()).to_string(),
                        ),
                    };
                }
                Err(error) => {
                    tracing::error!("{error}");
                    sink.hud.connection = Connection::Stopped(error.to_string());
                    running = false;
                }
            }
        } else {
            let timing = sink
                .wait_frame()
                .map_err(|error| anyhow!("cannot draw to the window: {error}"))?;
            sink.present(&timing, [None, None])
                .map_err(|error| anyhow!("cannot draw to the window: {error}"))?;
        }
    }
    telemetry.flush(client.reassembly_stats())
}
