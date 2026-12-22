//! The pairing page: takes the code of each headset that asks to pair. With a
//! server that passes requests on only while pairing is on, it also turns
//! pairing on and off.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::rc::Rc;

use adw::prelude::*;
use kestrel_dbus::PairingRequest;

use super::{holds_focus, set_invalid};
use crate::bridge::{Command, PAIRING_SECONDS, Snapshot};
use crate::format;
use crate::window::Context;

#[derive(Debug)]
pub struct PairingPage {
    context: Context,
    page: adw::PreferencesPage,
    description: gtk::Label,
    start: gtk::Button,
    stop: gtk::Button,
    requests_group: adw::PreferencesGroup,
    no_requests: adw::ActionRow,
    requests: RefCell<BTreeMap<u64, RequestRow>>,
    /// This window turned pairing on, so closing it turns pairing off.
    started_here: Cell<bool>,
    port: RefCell<Option<u16>>,
}

#[derive(Debug)]
struct RequestRow {
    request: PairingRequest,
    row: adw::EntryRow,
    spinner: adw::Spinner,
    reject: gtk::Button,
}

impl PairingPage {
    pub fn new(context: &Context) -> Rc<Self> {
        let title = gtk::Label::builder()
            .label("Headsets")
            .hexpand(true)
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-1"])
            .accessible_role(gtk::AccessibleRole::Heading)
            .build();
        let description = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let start = gtk::Button::builder()
            .label("P_air a headset")
            .use_underline(true)
            .css_classes(["suggested-action"])
            .build();
        start.connect_clicked({
            let context = context.clone();
            move |_| context.bridge.send(Command::StartPairing)
        });
        let stop = gtk::Button::builder()
            .label("S_top pairing")
            .use_underline(true)
            .valign(gtk::Align::Center)
            .build();
        stop.connect_clicked({
            let context = context.clone();
            move |_| context.bridge.send(Command::StopPairing)
        });
        let actions = gtk::Box::builder()
            .spacing(12)
            .valign(gtk::Align::Center)
            .build();
        actions.append(&title);
        actions.append(&start);
        actions.append(&stop);
        let hero = gtk::Box::new(gtk::Orientation::Vertical, 6);
        hero.append(&actions);
        hero.append(&description);
        let hero_group = adw::PreferencesGroup::new();
        hero_group.add(&hero);

        let no_requests = adw::ActionRow::builder()
            .title("Waiting for a headset")
            .build();
        let requests_group = adw::PreferencesGroup::builder()
            .title("Pairing requests")
            .description("Enter the six-digit code within 2 minutes.")
            .build();
        requests_group.add(&no_requests);

        let page = adw::PreferencesPage::new();
        page.add(&hero_group);
        page.add(&requests_group);
        Rc::new(Self {
            context: context.clone(),
            page,
            description,
            start,
            stop,
            requests_group,
            no_requests,
            requests: RefCell::default(),
            started_here: Cell::new(false),
            port: RefCell::default(),
        })
    }

    pub fn widget(&self) -> &adw::PreferencesPage {
        &self.page
    }

    pub fn update(self: &Rc<Self>, snapshot: &Snapshot) {
        if !snapshot.pairing {
            self.started_here.set(false);
        }
        *self.port.borrow_mut() = format::port(&snapshot.address);
        if snapshot.takes_requests {
            self.description.set_visible(true);
            self.description.set_label(
                "To pair a headset, open KestrelVR on it and choose this PC. The headset shows a \
                 code to enter here.",
            );
        } else {
            self.show_state(snapshot.pairing);
        }
        let toggle_focused = holds_focus(&self.start) || holds_focus(&self.stop);
        self.start
            .set_visible(!snapshot.takes_requests && !snapshot.pairing);
        self.stop
            .set_visible(!snapshot.takes_requests && snapshot.pairing);
        if toggle_focused {
            self.take_focus();
        }
        self.requests_group
            .set_visible(!snapshot.requests.is_empty() || self.stop.get_visible());
        self.no_requests.set_visible(snapshot.requests.is_empty());

        let mut rows = self.requests.borrow_mut();
        // A server that restarted numbers its requests from 1 again.
        let is_open = |row: &RequestRow| snapshot.requests.contains(&row.request);
        // GTK would move the focus of a removed row on its own, possibly to
        // another page, so it moves to the next request first.
        if rows
            .values()
            .any(|row| !is_open(row) && holds_focus(&row.row))
        {
            match rows.values().find(|row| is_open(row)) {
                Some(row) => {
                    row.row.grab_focus();
                }
                None => self.take_focus(),
            }
        }
        rows.retain(|_, row| {
            let open = is_open(row);
            if !open {
                self.requests_group.remove(&row.row);
            }
            open
        });
        for request in &snapshot.requests {
            if !rows.contains_key(&request.id) {
                let row = self.request_row(request);
                self.requests_group.add(&row.row);
                if rows.is_empty() && self.context.is_showing("headsets") {
                    row.row.grab_focus();
                }
                rows.insert(request.id, row);
            }
        }
    }

    /// Moves the focus from a widget about to go to the pairing button on
    /// show, or to nothing without one.
    pub(super) fn take_focus(&self) {
        if let Some(button) = [&self.start, &self.stop]
            .into_iter()
            .find(|button| button.get_visible())
        {
            button.grab_focus();
        } else if let Some(root) = self.page.root() {
            root.set_focus(None::<&gtk::Widget>);
        }
    }

    fn show_state(&self, on: bool) {
        let port = self
            .port
            .borrow()
            .map_or_else(|| "its port".to_owned(), |port| format!("port {port}"));
        self.description.set_visible(on);
        if on {
            let mut text = format!("On the headset, connect to this PC on {port} and choose Pair.");
            if self.started_here.get() {
                let _ = write!(
                    text,
                    " Pairing stops after {} minutes or when you close this window.",
                    PAIRING_SECONDS / 60
                );
            }
            self.description.set_label(&text);
        }
    }

    /// What became of a command this page sent.
    pub fn done(&self, command: &Command, result: &Result<(), String>) {
        match command {
            Command::StartPairing if result.is_ok() => {
                self.started_here.set(true);
                self.show_state(true);
            }
            Command::EnterPairingCode { id, .. } => {
                if let Some(row) = self.requests.borrow().get(id) {
                    row.set_busy(false);
                }
            }
            _ => {}
        }
    }

    fn request_row(self: &Rc<Self>, request: &PairingRequest) -> RequestRow {
        let name = format::device_name(&request.name);
        let row = adw::EntryRow::builder()
            .title(format!(
                "Code shown on {name} ({})",
                format::ip(&request.address)
            ))
            .use_markup(false)
            .show_apply_button(true)
            .input_purpose(gtk::InputPurpose::Digits)
            .max_length(7)
            .build();
        let spinner = adw::Spinner::builder().visible(false).build();
        let reject = gtk::Button::builder()
            .label("_Reject")
            .use_underline(true)
            .valign(gtk::Align::Center)
            .tooltip_text(format!("Turn away the request from {name}"))
            .css_classes(["flat"])
            .build();
        row.add_suffix(&spinner);
        row.add_suffix(&reject);
        let id = request.id;
        reject.connect_clicked({
            let context = self.context.clone();
            move |_| context.bridge.send(Command::RejectPairingRequest(id))
        });
        let submit = {
            let page = Rc::downgrade(self);
            move |row: &adw::EntryRow| {
                let Some(page) = page.upgrade() else { return };
                page.submit(id, row);
            }
        };
        row.connect_apply(submit.clone());
        row.connect_entry_activated(submit);
        row.connect_changed(|row| set_invalid(row, false));
        RequestRow {
            request: request.clone(),
            row,
            spinner,
            reject,
        }
    }

    fn submit(&self, id: u64, row: &adw::EntryRow) {
        let Some(code) = format::pairing_code(&row.text()) else {
            set_invalid(row, true);
            self.context
                .toast("A pairing code is six digits, such as 483 920.");
            return;
        };
        if let Some(request) = self.requests.borrow().get(&id) {
            request.set_busy(true);
        }
        self.context
            .bridge
            .send(Command::EnterPairingCode { id, code });
    }
}

impl RequestRow {
    fn set_busy(&self, busy: bool) {
        self.spinner.set_visible(busy);
        self.row.set_editable(!busy);
        self.reject.set_sensitive(!busy);
    }
}
