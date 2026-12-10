//! A consumer of the `kestrelvr.view` node.
//!
//! The viewer watches the registry for the node and connects a stream to it
//! whenever it appears. The session manager fails a stream with
//! `node.dont-fallback` whose target is missing, so the viewer does not
//! connect one before the node exists, and starts a new one when the node
//! comes back.

use std::cell::RefCell;
use std::rc::Rc;

use pipewire as pw;
use pw::core::CoreRc;
use pw::main_loop::MainLoopRc;
use pw::properties::properties;
use pw::registry::RegistryRc;
use pw::spa::param::ParamType;
use pw::spa::utils::Direction;
use pw::stream::{Stream, StreamFlags, StreamListener, StreamRc, StreamState};
use pw::types::ObjectType;

use crate::format::{self, Negotiated};
use crate::thread::LoopThread;
use crate::{Error, Frame, NODE_NAME, Size};

/// What a [`Viewer`] reports, on its thread.
#[derive(Debug)]
pub enum ViewerEvent {
    /// The newest frame.
    Frame(Frame),
    /// No publisher is linked (none runs, or it went away).
    Unlinked,
    /// The stream failed; the viewer has stopped.
    Failed(String),
}

/// A consumer of `kestrelvr.view`. Its thread runs a PipeWire main loop
/// until this drops.
#[derive(Debug)]
pub struct Viewer {
    _thread: LoopThread,
}

impl Viewer {
    /// Starts watching for the node. `on_event` runs on the viewer's thread
    /// with each frame and each change of the link. If no publisher runs,
    /// the first event is [`ViewerEvent::Unlinked`].
    ///
    /// # Errors
    ///
    /// Fails if PipeWire is not running.
    pub fn start(on_event: impl FnMut(ViewerEvent) + Send + 'static) -> Result<Self, Error> {
        let thread = LoopThread::start(
            "kestrel-view-viewer",
            move |main_loop, core| Watcher::start(main_loop, core, Box::new(on_event)),
            |_| {},
        )?;
        Ok(Self { _thread: thread })
    }
}

type OnEvent = Box<dyn FnMut(ViewerEvent)>;

/// Sends events, without repeating `Unlinked` and with nothing after
/// `Failed`: destroying the failed stream changes its state and format again.
struct Reporter {
    on_event: OnEvent,
    unlinked: bool,
    failed: bool,
}

impl Reporter {
    fn frame(&mut self, frame: Frame) {
        if !self.failed {
            self.unlinked = false;
            (self.on_event)(ViewerEvent::Frame(frame));
        }
    }

    fn unlinked(&mut self) {
        if !self.unlinked && !self.failed {
            self.unlinked = true;
            (self.on_event)(ViewerEvent::Unlinked);
        }
    }

    fn failed(&mut self, message: String) {
        if !self.failed {
            self.failed = true;
            (self.on_event)(ViewerEvent::Failed(message));
        }
    }
}

/// What the viewer's thread holds: the registry, its listeners and the
/// stream to the node while it exists.
struct Watcher {
    _registry: RegistryRc,
    _registry_listener: pw::registry::Listener,
    _core_listener: pw::core::Listener,
    _state: Rc<RefCell<WatchState>>,
}

struct WatchState {
    main_loop: MainLoopRc,
    core: CoreRc,
    reporter: Rc<RefCell<Reporter>>,
    /// The node's global id while it exists.
    node: Option<u32>,
    stream: Option<(StreamRc, StreamListener<StreamData>)>,
}

/// The stream's own state, on the viewer's thread.
struct StreamData {
    reporter: Rc<RefCell<Reporter>>,
    main_loop: MainLoopRc,
    size: Option<Size>,
    streaming: bool,
}

impl Watcher {
    fn start(main_loop: &MainLoopRc, core: &CoreRc, on_event: OnEvent) -> Result<Self, Error> {
        let reporter = Rc::new(RefCell::new(Reporter {
            on_event,
            unlinked: false,
            failed: false,
        }));
        let state = Rc::new(RefCell::new(WatchState {
            main_loop: main_loop.clone(),
            core: core.clone(),
            reporter: Rc::clone(&reporter),
            node: None,
            stream: None,
        }));
        let registry = core.get_registry_rc()?;
        let registry_listener = registry
            .add_listener_local()
            .global({
                let state = Rc::clone(&state);
                move |global| {
                    let is_view = global.type_ == ObjectType::Node
                        && global
                            .props
                            .and_then(|props| props.get(*pw::keys::NODE_NAME))
                            == Some(NODE_NAME);
                    if is_view {
                        state.borrow_mut().node_appeared(global.id);
                    }
                }
            })
            .global_remove({
                let state = Rc::clone(&state);
                move |id| {
                    let mut state = state.borrow_mut();
                    if state.node == Some(id) {
                        state.node_removed();
                    }
                }
            })
            .register();
        // The registry lists the globals that exist before the server
        // answers this sync, so if the node was not among them, none runs.
        let pending = core.sync(0)?;
        let core_listener = core
            .add_listener_local()
            .done({
                let state = Rc::clone(&state);
                move |id, seq| {
                    if id == pw::core::PW_ID_CORE && seq == pending {
                        let state = state.borrow();
                        if state.node.is_none() {
                            state.reporter.borrow_mut().unlinked();
                        }
                    }
                }
            })
            .register();
        Ok(Self {
            _registry: registry,
            _registry_listener: registry_listener,
            _core_listener: core_listener,
            _state: state,
        })
    }
}

impl WatchState {
    fn node_appeared(&mut self, id: u32) {
        self.node = Some(id);
        if self.stream.is_some() {
            return;
        }
        match self.connect() {
            Ok(stream) => self.stream = Some(stream),
            Err(error) => {
                self.reporter.borrow_mut().failed(error.to_string());
                self.main_loop.quit();
            }
        }
    }

    fn node_removed(&mut self) {
        self.node = None;
        self.stream = None;
        self.reporter.borrow_mut().unlinked();
    }

    fn connect(&self) -> Result<(StreamRc, StreamListener<StreamData>), Error> {
        let stream = StreamRc::new(
            self.core.clone(),
            "KestrelVR view viewer",
            properties! {
                *pw::keys::NODE_NAME => "kestrelvr.view-viewer",
                *pw::keys::MEDIA_TYPE => "Video",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
                *pw::keys::TARGET_OBJECT => NODE_NAME,
                // Without this, WirePlumber links the stream to another
                // video source, such as a webcam, when the node is missing.
                "node.dont-fallback" => "true",
            },
        )?;
        let listener = stream
            .add_local_listener_with_user_data(StreamData {
                reporter: Rc::clone(&self.reporter),
                main_loop: self.main_loop.clone(),
                size: None,
                streaming: false,
            })
            .state_changed(|_, data, old, new| {
                tracing::debug!("the VR View viewer went from {old:?} to {new:?}");
                match new {
                    StreamState::Streaming => data.streaming = true,
                    StreamState::Error(error) => {
                        data.reporter.borrow_mut().failed(error);
                        data.main_loop.quit();
                    }
                    _ if data.streaming => {
                        data.streaming = false;
                        data.reporter.borrow_mut().unlinked();
                    }
                    _ => {}
                }
            })
            .param_changed(|_, data, id, param| {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                data.size = match param.map(Negotiated::parse) {
                    Some(Ok(negotiated)) => Some(negotiated.size),
                    Some(Err(error)) => {
                        tracing::warn!("the VR View sent a format the viewer cannot use: {error}");
                        None
                    }
                    None => None,
                };
                if data.size.is_none() {
                    data.reporter.borrow_mut().unlinked();
                }
            })
            .process(|stream, data| {
                if let Some(frame) = data.size.and_then(|size| receive_frame(stream, size)) {
                    data.reporter.borrow_mut().frame(frame);
                }
            })
            .register()?;
        let formats = format::viewer_formats()?;
        stream.connect(
            Direction::Input,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut [format::pod(&formats)?],
        )?;
        Ok((stream, listener))
    }
}

/// Copies the stream's next buffer into a frame of `size` with rows
/// `size.width * 4` bytes apart.
fn receive_frame(stream: &Stream, size: Size) -> Option<Frame> {
    let mut buffer = stream.dequeue_buffer()?;
    let data = buffer.datas_mut().first_mut()?;
    let chunk = data.chunk();
    let offset = chunk.offset() as usize;
    let length = chunk.size() as usize;
    let row = size.stride() as usize;
    let stride = usize::try_from(chunk.stride())
        .ok()
        .filter(|&stride| stride >= row)
        .unwrap_or(row);
    let bytes = data.data()?.get(offset..offset.checked_add(length)?)?;
    let pixels = copy_frame_pixels(bytes, size, stride)?;
    Some(Frame { size, data: pixels })
}

/// Copies packed `BGRx` pixels from `bytes` (with row stride `stride`) into a
/// contiguous buffer, taking a single bulk copy when rows are already packed.
fn copy_frame_pixels(bytes: &[u8], size: Size, stride: usize) -> Option<Vec<u8>> {
    let row = size.stride() as usize;
    let rows = size.height as usize;
    if rows == 0 || bytes.len() < stride.checked_mul(rows - 1)?.checked_add(row)? {
        return None;
    }
    if stride == row {
        return Some(bytes.get(..size.bytes())?.to_vec());
    }
    let mut pixels = Vec::with_capacity(size.bytes());
    for line in bytes.chunks(stride).take(rows) {
        pixels.extend_from_slice(line.get(..row)?);
    }
    Some(pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_packed_and_strided_frames() {
        let size = Size {
            width: 2,
            height: 2,
        };
        let packed = vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255];
        assert_eq!(copy_frame_pixels(&packed, size, 8), Some(packed.clone()));

        let mut strided = Vec::new();
        strided.extend_from_slice(&packed[..8]);
        strided.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
        strided.extend_from_slice(&packed[8..]);
        assert_eq!(copy_frame_pixels(&strided, size, 12), Some(packed));
        assert_eq!(copy_frame_pixels(&strided[..19], size, 12), None);
    }
}
