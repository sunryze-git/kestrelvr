//! The VR View's frames, shared by the page and the pop-out window. A
//! [`kestrel_view::Viewer`] runs while anything watches the feed.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::{gdk, glib};
use kestrel_view::{Frame, Viewer, ViewerEvent};

/// Frames waiting for the GTK thread. When it falls behind, newer frames
/// are dropped.
const QUEUED_FRAMES: usize = 2;

/// What the feed shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum FeedState {
    /// Linked or looking for the node, with no frame yet.
    #[default]
    Waiting,
    /// The latest frame is the feed's texture.
    Showing,
    /// No session publishes `kestrelvr.view`.
    Unlinked,
    /// The viewer stopped, with the reason.
    Failed(String),
}

type Subscriber = Rc<dyn Fn(&FeedState, Option<&gdk::Texture>)>;

/// The VR View's frames as textures. Clones share the feed.
#[derive(Clone, Default)]
pub struct ViewFeed {
    inner: Rc<Inner>,
}

impl std::fmt::Debug for ViewFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViewFeed")
            .field("state", &self.inner.state.borrow())
            .field("watchers", &self.inner.subscribers.borrow().len())
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Inner {
    viewer: RefCell<Option<Viewer>>,
    /// Counts viewer starts, so messages from a stopped viewer are ignored.
    generation: Cell<u64>,
    state: RefCell<FeedState>,
    texture: RefCell<Option<gdk::Texture>>,
    subscribers: RefCell<Vec<(u64, Subscriber)>>,
    next_subscriber: Cell<u64>,
}

/// Keeps the feed running and its subscriber called. The feed stops when
/// the last guard drops.
#[must_use = "the feed stops when the guard drops"]
pub struct WatchGuard {
    feed: ViewFeed,
    id: u64,
}

impl std::fmt::Debug for WatchGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchGuard")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        let inner = &self.feed.inner;
        inner
            .subscribers
            .borrow_mut()
            .retain(|(id, _)| *id != self.id);
        if inner.subscribers.borrow().is_empty() {
            self.feed.stop();
        }
    }
}

/// What the viewer thread sends the GTK thread.
enum Message {
    Frame(gdk::Texture),
    Unlinked,
    Failed(String),
}

impl ViewFeed {
    /// Calls `on_change` with the feed's state and its latest texture, now
    /// and after each change, until the guard drops. The first guard starts
    /// the viewer.
    pub fn watch(
        &self,
        on_change: impl Fn(&FeedState, Option<&gdk::Texture>) + 'static,
    ) -> WatchGuard {
        let id = self.inner.next_subscriber.get();
        self.inner.next_subscriber.set(id + 1);
        let first = self.inner.subscribers.borrow().is_empty();
        self.inner
            .subscribers
            .borrow_mut()
            .push((id, Rc::new(on_change)));
        if first {
            self.start();
        } else if let Some((_, subscriber)) = self.inner.subscribers.borrow().last() {
            subscriber(
                &self.inner.state.borrow(),
                self.inner.texture.borrow().as_ref(),
            );
        }
        WatchGuard {
            feed: self.clone(),
            id,
        }
    }

    /// Starts the viewer again, as after a failure. Does nothing while
    /// nothing watches.
    pub fn restart(&self) {
        if !self.inner.subscribers.borrow().is_empty() {
            self.stop();
            self.start();
        }
    }

    fn start(&self) {
        let generation = self.inner.generation.get() + 1;
        self.inner.generation.set(generation);
        let (sender, receiver) = async_channel::bounded(QUEUED_FRAMES);
        let started = Viewer::start(move |event| {
            let message = match event {
                ViewerEvent::Frame(frame) => match texture(frame) {
                    Some(texture) => Message::Frame(texture),
                    None => return,
                },
                ViewerEvent::Unlinked => Message::Unlinked,
                ViewerEvent::Failed(message) => Message::Failed(message),
            };
            // Only frames may be dropped: a change of state replaces the
            // oldest queued message instead. Sending fails only once the
            // feed has stopped this viewer.
            if matches!(message, Message::Frame(_)) {
                let _ = sender.try_send(message);
            } else {
                let _ = sender.force_send(message);
            }
        });
        match started {
            Ok(viewer) => {
                *self.inner.viewer.borrow_mut() = Some(viewer);
                self.set(FeedState::Waiting, None);
                let feed = Rc::downgrade(&self.inner);
                glib::spawn_future_local(async move {
                    while let Ok(message) = receiver.recv().await {
                        let Some(inner) = feed.upgrade() else {
                            return;
                        };
                        if inner.generation.get() != generation {
                            return;
                        }
                        let feed = ViewFeed { inner };
                        match message {
                            Message::Frame(texture) => feed.set(FeedState::Showing, Some(texture)),
                            Message::Unlinked => feed.set(FeedState::Unlinked, None),
                            Message::Failed(message) => feed.set(FeedState::Failed(message), None),
                        }
                    }
                });
            }
            Err(error) => self.set(FeedState::Failed(error.to_string()), None),
        }
    }

    fn stop(&self) {
        self.inner.generation.set(self.inner.generation.get() + 1);
        let viewer = self.inner.viewer.borrow_mut().take();
        drop(viewer);
        *self.inner.state.borrow_mut() = FeedState::Waiting;
        *self.inner.texture.borrow_mut() = None;
    }

    fn set(&self, state: FeedState, texture: Option<gdk::Texture>) {
        *self.inner.state.borrow_mut() = state;
        *self.inner.texture.borrow_mut() = texture;
        let subscribers: Vec<Subscriber> = self
            .inner
            .subscribers
            .borrow()
            .iter()
            .map(|(_, subscriber)| Rc::clone(subscriber))
            .collect();
        let state = self.inner.state.borrow().clone();
        let texture = self.inner.texture.borrow().clone();
        for subscriber in subscribers {
            subscriber(&state, texture.as_ref());
        }
    }
}

/// `frame` as a texture, or `None` if its size does not match its data,
/// which `gdk_memory_texture_new` would refuse.
fn texture(frame: Frame) -> Option<gdk::Texture> {
    if !fits(&frame) {
        return None;
    }
    let width = i32::try_from(frame.size.width).ok()?;
    let height = i32::try_from(frame.size.height).ok()?;
    let stride = frame.size.stride() as usize;
    let texture = gdk::MemoryTexture::new(
        width,
        height,
        gdk::MemoryFormat::B8g8r8x8,
        &glib::Bytes::from_owned(frame.data),
        stride,
    );
    Some(texture.into())
}

fn fits(frame: &Frame) -> bool {
    let Frame { size, data } = frame;
    size.width > 0 && size.height > 0 && data.len() >= size.bytes()
}

#[cfg(test)]
mod tests {
    use kestrel_view::Size;

    use super::*;

    fn frame(width: u32, height: u32, len: usize) -> Frame {
        Frame {
            size: Size { width, height },
            data: vec![0; len],
        }
    }

    #[test]
    fn a_frame_fits_when_its_data_holds_every_row() {
        assert!(fits(&frame(4, 2, 32)));
    }

    #[test]
    fn a_frame_does_not_fit_with_short_data_or_no_pixels() {
        assert!(!fits(&frame(4, 2, 31)));
        assert!(!fits(&frame(0, 2, 0)));
        assert!(!fits(&frame(4, 0, 0)));
    }
}
