//! The pairing page: turns pairing on and off, and takes the code of each
//! headset that asks to pair.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use adw::prelude::*;
use kestrel_dbus::PairingRequest;

use super::holds_focus;
use crate::bridge::{Command, PAIRING_SECONDS, Snapshot};
use crate::format;
use crate::window::Context;

#[derive(Debug)]
pub struct PairingPage {
    context: Context,
    page: adw::PreferencesPage,
    title: gtk::Label,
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
    row: adw::EntryRow,
    spinner: adw::Spinner,
    reject: gtk::Button,
}

impl PairingPage {
    pub fn new(context: &Context) -> Rc<Self> {
        let title = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-1"])
            .accessible_role(gtk::AccessibleRole::Heading)
            .build();
        let description = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();
        let start = gtk::Button::builder()
            .label("St_art Pairing")
            .use_underline(true)
            .css_classes(["pill", "suggested-action"])
            .build();
        start.connect_clicked({
            let context = context.clone();
            move |_| context.bridge.send(Command::StartPairing)
        });
        let stop = gtk::Button::builder()
            .label("S_top Pairing")
            .use_underline(true)
            .css_classes(["pill"])
            .build();
        stop.connect_clicked({
            let context = context.clone();
            move |_| context.bridge.send(Command::StopPairing)
        });
        let actions = gtk::Box::builder()
            .spacing(12)
            .margin_top(18)
            .halign(gtk::Align::Start)
            .build();
        actions.append(&start);
        actions.append(&stop);
        let hero = gtk::Box::new(gtk::Orientation::Vertical, 6);
        hero.append(&title);
        hero.append(&description);
        hero.append(&actions);
        let hero_group = adw::PreferencesGroup::new();
        hero_group.add(&hero);

        let no_requests = adw::ActionRow::builder()
            .title("No requests yet")
            .subtitle("A request appears here when a headset asks to pair.")
            .build();
        let requests_group = adw::PreferencesGroup::builder()
            .title("Requests")
            .description(
                "Enter the code the headset shows. A request waits 2 minutes for its code.",
            )
            .build();
        requests_group.add(&no_requests);

        let page = adw::PreferencesPage::new();
        page.add(&hero_group);
        page.add(&requests_group);
        Rc::new(Self {
            context: context.clone(),
            page,
            title,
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

    pub fn widget(&self) -> &gtk::Widget {
        self.page.upcast_ref()
    }

    pub fn update(self: &Rc<Self>, snapshot: &Snapshot) {
        if !snapshot.pairing {
            self.started_here.set(false);
        }
        *self.port.borrow_mut() = format::port(&snapshot.address);
        self.show_state(snapshot.pairing);
        let toggle_focused = holds_focus(&self.start) || holds_focus(&self.stop);
        self.start.set_visible(!snapshot.pairing);
        self.stop.set_visible(snapshot.pairing);
        if toggle_focused {
            self.toggle().grab_focus();
        }
        self.requests_group
            .set_visible(snapshot.pairing || !snapshot.requests.is_empty());
        self.no_requests.set_visible(snapshot.requests.is_empty());

        let mut rows = self.requests.borrow_mut();
        let is_open = |id: u64| snapshot.requests.iter().any(|request| request.id == id);
        // GTK would move the focus of a removed row on its own, possibly to
        // another page, so it moves to the next request first.
        if rows
            .iter()
            .any(|(id, row)| !is_open(*id) && holds_focus(&row.row))
        {
            match rows.iter().find(|(id, _)| is_open(**id)) {
                Some((_, row)) => row.row.grab_focus(),
                None => self.toggle().grab_focus(),
            };
        }
        rows.retain(|id, row| {
            let open = is_open(*id);
            if !open {
                self.requests_group.remove(&row.row);
            }
            open
        });
        for request in &snapshot.requests {
            if !rows.contains_key(&request.id) {
                let row = self.request_row(request);
                self.requests_group.add(&row.row);
                if rows.is_empty() {
                    row.row.grab_focus();
                }
                rows.insert(request.id, row);
            }
        }
    }

    /// The pairing button on show: Start Pairing or Stop Pairing.
    fn toggle(&self) -> &gtk::Button {
        if self.stop.get_visible() {
            &self.stop
        } else {
            &self.start
        }
    }

    fn show_state(&self, on: bool) {
        let port = self
            .port
            .borrow()
            .map_or_else(|| "its port".to_owned(), |port| format!("port {port}"));
        if on {
            self.title.set_label("Pairing is on");
            let mut text = format!(
                "On the headset, connect to this PC on {port} and choose to pair. \
                 Pairing turns off once a headset pairs."
            );
            if self.started_here.get() {
                text.push_str(" Closing this window turns it off too.");
            }
            self.description.set_label(&text);
        } else {
            self.title.set_label("Pairing is off");
            self.description.set_label(&format!(
                "Turn pairing on, then choose to pair on the headset. Pairing stays on for {} \
                 minutes or until a headset pairs.",
                PAIRING_SECONDS / 60
            ));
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
        row.connect_changed(|row| row.remove_css_class("error"));
        RequestRow {
            row,
            spinner,
            reject,
        }
    }

    fn submit(&self, id: u64, row: &adw::EntryRow) {
        let Some(code) = format::pairing_code(&row.text()) else {
            row.add_css_class("error");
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
