//! What the VR View page and the pop-out window show: the headset's view,
//! or why there is none. The display watches the feed while it is mapped.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::{gdk, glib};

use crate::view_feed::{FeedState, ViewFeed, WatchGuard};

const NO_APP_TITLE: &str = "No VR App Running";
const UNLINKED_TITLE: &str = "No View From the Session";
const FAILED_TITLE: &str = "Cannot Show the VR View";

/// The view of the headset, or the state that keeps it from showing.
#[derive(Debug)]
pub struct ViewDisplay {
    feed: ViewFeed,
    stack: gtk::Stack,
    picture: gtk::Picture,
    failed: adw::StatusPage,
    app_running: Cell<bool>,
    state: RefCell<FeedState>,
    watch: RefCell<Option<WatchGuard>>,
}

/// The child of the display's stack each state shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    NoApp,
    Waiting,
    Unlinked,
    Failed,
    Showing,
}

impl Shown {
    fn of(app_running: bool, state: &FeedState) -> Self {
        match state {
            _ if !app_running => Self::NoApp,
            FeedState::Waiting => Self::Waiting,
            FeedState::Showing => Self::Showing,
            FeedState::Unlinked => Self::Unlinked,
            FeedState::Failed(_) => Self::Failed,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::NoApp => "no-app",
            Self::Waiting => "waiting",
            Self::Unlinked => "unlinked",
            Self::Failed => "failed",
            Self::Showing => "showing",
        }
    }
}

impl ViewDisplay {
    pub fn new(feed: &ViewFeed) -> Rc<Self> {
        let no_app = adw::StatusPage::builder()
            .icon_name("video-display-symbolic")
            .title(NO_APP_TITLE)
            .description(
                "The view shows the headset eye the Eye setting picks while an OpenXR or OpenVR \
                 app runs in KestrelVR's session.",
            )
            .build();
        let waiting = adw::StatusPage::builder()
            .paintable(&adw::SpinnerPaintable::new(None::<&gtk::Widget>))
            .title("Waiting for a Frame")
            .description("The view appears with the app's next frame.")
            .build();
        let unlinked = adw::StatusPage::builder()
            .icon_name("action-unavailable-symbolic")
            .title(UNLINKED_TITLE)
            .description(
                "The session is not publishing its PipeWire node, <tt>kestrelvr.view</tt>. Its \
                 log says why: <tt>journalctl --user -u kestrel-server</tt>. The next session \
                 tries again, after <tt>systemctl --user restart kestrel-server</tt>.",
            )
            .build();
        let retry = gtk::Button::builder()
            .label("_Try Again")
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        retry.connect_clicked({
            let feed = feed.clone();
            move |_| feed.restart()
        });
        let failed = adw::StatusPage::builder()
            .icon_name("dialog-error-symbolic")
            .title(FAILED_TITLE)
            .child(&retry)
            .build();
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Contain)
            .can_shrink(true)
            .hexpand(true)
            .vexpand(true)
            .build();
        picture.update_property(&[gtk::accessible::Property::Label("Headset view")]);

        let stack = gtk::Stack::builder()
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&no_app, Some(Shown::NoApp.name()));
        stack.add_named(&waiting, Some(Shown::Waiting.name()));
        stack.add_named(&unlinked, Some(Shown::Unlinked.name()));
        stack.add_named(&failed, Some(Shown::Failed.name()));
        stack.add_named(&picture, Some(Shown::Showing.name()));
        stack.set_visible_child_name(Shown::NoApp.name());

        let display = Rc::new(Self {
            feed: feed.clone(),
            stack,
            picture,
            failed,
            app_running: Cell::new(false),
            state: RefCell::default(),
            watch: RefCell::default(),
        });
        display.stack.connect_map({
            let display = Rc::downgrade(&display);
            move |_| {
                if let Some(display) = display.upgrade() {
                    display.start_watching();
                }
            }
        });
        display.stack.connect_unmap({
            let display = Rc::downgrade(&display);
            move |_| {
                if let Some(display) = display.upgrade() {
                    display.watch.borrow_mut().take();
                    display.picture.set_paintable(None::<&gdk::Paintable>);
                }
            }
        });
        display
    }

    pub fn widget(&self) -> &gtk::Widget {
        self.stack.upcast_ref()
    }

    pub fn picture(&self) -> &gtk::Picture {
        &self.picture
    }

    /// Calls `on_change` after the display switches between the view and a
    /// state without it.
    pub fn connect_showing_changed(&self, on_change: impl Fn(bool) + 'static) {
        self.stack.connect_visible_child_name_notify(move |stack| {
            on_change(stack.visible_child_name().as_deref() == Some(Shown::Showing.name()));
        });
    }

    pub fn set_app_running(&self, running: bool) {
        self.app_running.set(running);
        self.refresh(false);
    }

    fn start_watching(self: &Rc<Self>) {
        let display: Weak<Self> = Rc::downgrade(self);
        let guard = self.feed.watch(move |state, texture| {
            if let Some(display) = display.upgrade() {
                display.show(state, texture);
            }
        });
        *self.watch.borrow_mut() = Some(guard);
    }

    fn show(&self, state: &FeedState, texture: Option<&gdk::Texture>) {
        self.picture.set_paintable(texture);
        if let FeedState::Failed(message) = state {
            self.failed
                .set_description(Some(&glib::markup_escape_text(&sentence(message))));
        }
        *self.state.borrow_mut() = state.clone();
        self.refresh(matches!(state, FeedState::Failed(_)));
    }

    /// Shows the state's child and announces it when it changes, or with
    /// `announce_again` also when it stays, as after Try Again fails again.
    fn refresh(&self, announce_again: bool) {
        let state = self.state.borrow();
        let shown = Shown::of(self.app_running.get(), &state);
        if self.stack.visible_child_name().as_deref() == Some(shown.name()) && !announce_again {
            return;
        }
        self.stack.set_visible_child_name(shown.name());
        let announcement = match (shown, &*state) {
            (Shown::NoApp, _) => NO_APP_TITLE.to_owned(),
            (Shown::Unlinked, _) => UNLINKED_TITLE.to_owned(),
            (Shown::Failed, FeedState::Failed(message)) => {
                format!("{FAILED_TITLE}. {}", sentence(message))
            }
            (Shown::Showing, _) => "Showing the headset view".to_owned(),
            _ => return,
        };
        if self.stack.is_mapped() {
            self.stack
                .announce(&announcement, gtk::AccessibleAnnouncementPriority::Medium);
        }
    }
}

/// `message` with a capital first letter and a full stop, as the status
/// page's description.
fn sentence(message: &str) -> String {
    let mut chars = message.trim().chars();
    let mut sentence: String = chars
        .next()
        .map_or_default(|first| first.to_uppercase().chain(chars).collect());
    if !sentence.is_empty() && !sentence.ends_with(['.', '!', '?']) {
        sentence.push('.');
    }
    sentence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_app_hides_every_feed_state() {
        for state in [
            FeedState::Waiting,
            FeedState::Showing,
            FeedState::Unlinked,
            FeedState::Failed("gone".to_owned()),
        ] {
            assert_eq!(Shown::of(false, &state), Shown::NoApp);
        }
    }

    #[test]
    fn a_running_app_shows_the_feed_state() {
        assert_eq!(Shown::of(true, &FeedState::Waiting), Shown::Waiting);
        assert_eq!(Shown::of(true, &FeedState::Showing), Shown::Showing);
        assert_eq!(Shown::of(true, &FeedState::Unlinked), Shown::Unlinked);
        assert_eq!(
            Shown::of(true, &FeedState::Failed("gone".to_owned())),
            Shown::Failed
        );
    }

    #[test]
    fn a_message_becomes_a_sentence() {
        assert_eq!(sentence("stream error"), "Stream error.");
        assert_eq!(
            sentence("PipeWire failed: no memory; check it"),
            "PipeWire failed: no memory; check it."
        );
        assert_eq!(sentence("done."), "Done.");
        assert_eq!(sentence(""), "");
    }
}
