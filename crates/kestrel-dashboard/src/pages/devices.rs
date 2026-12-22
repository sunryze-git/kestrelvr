//! The devices page: the paired headsets, each of which can be unpaired.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use kestrel_dbus::Device;

use super::{PairingPage, holds_focus};
use crate::bridge::{Command, Snapshot};
use crate::format;
use crate::window::Context;

#[derive(Debug)]
pub struct DevicesPage {
    context: Context,
    pairing: Rc<PairingPage>,
    empty: adw::PreferencesGroup,
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<adw::ActionRow>>,
    /// What the rows show: the devices and the key of the streaming
    /// headset.
    shown: RefCell<Option<(Vec<Device>, String)>>,
}

impl DevicesPage {
    pub fn new(context: &Context, pairing: &Rc<PairingPage>) -> Rc<Self> {
        let empty = adw::PreferencesGroup::new();
        empty.add(
            &adw::ActionRow::builder()
                .title("No paired headsets")
                .build(),
        );
        let group = adw::PreferencesGroup::builder()
            .title("Paired headsets")
            .build();
        pairing.widget().add(&empty);
        pairing.widget().add(&group);
        Rc::new(Self {
            context: context.clone(),
            pairing: Rc::clone(pairing),
            empty,
            group,
            rows: RefCell::default(),
            shown: RefCell::default(),
        })
    }

    pub fn update(&self, snapshot: &Snapshot) {
        self.empty.set_visible(
            snapshot.devices.is_empty() && !snapshot.pairing && snapshot.requests.is_empty(),
        );
        self.group.set_visible(!snapshot.devices.is_empty());
        let shown = (
            snapshot.devices.clone(),
            snapshot.headset.public_key.clone(),
        );
        if self.shown.borrow().as_ref() == Some(&shown) {
            return;
        }
        let old_rows = self.rows.take();
        let focused = old_rows.iter().position(holds_focus);
        for device in &snapshot.devices {
            let row = self.device_row(device, device.public_key == snapshot.headset.public_key);
            self.group.add(&row);
            self.rows.borrow_mut().push(row);
        }
        // The new rows take the focus before the old ones go, so GTK does
        // not move it elsewhere.
        if let Some(index) = focused {
            match self.rows.borrow().get(index).or(self.rows.borrow().last()) {
                Some(row) => {
                    row.grab_focus();
                }
                None => self.pairing.take_focus(),
            }
        }
        for row in old_rows {
            self.group.remove(&row);
        }
        *self.shown.borrow_mut() = Some(shown);
    }

    fn device_row(&self, device: &Device, streaming: bool) -> adw::ActionRow {
        let name = format::device_name(&device.name).to_owned();
        let row = adw::ActionRow::builder()
            .title(name.as_str())
            .use_markup(false)
            .subtitle(format!("Paired {}", format::paired_at(&device.paired_at)))
            .tooltip_text(format!("Key {}", format::short_key(&device.public_key)))
            .build();
        if streaming {
            let badge = gtk::Label::builder()
                .label("Streaming")
                .valign(gtk::Align::Center)
                .css_classes(["success", "caption-heading"])
                .build();
            row.add_suffix(&badge);
        }
        let copy = gtk::Button::builder()
            .label("Copy key")
            .valign(gtk::Align::Center)
            .tooltip_text("Copy Key")
            .css_classes(["flat"])
            .build();
        copy.update_property(&[gtk::accessible::Property::Label(&format!(
            "Copy the key of {name}"
        ))]);
        copy.connect_clicked({
            let key = device.public_key.clone();
            let context = self.context.clone();
            move |button| {
                button.clipboard().set_text(&key);
                context.toast("Key copied");
            }
        });
        let unpair = gtk::Button::builder()
            .label("_Unpair")
            .use_underline(true)
            .valign(gtk::Align::Center)
            .css_classes(["flat", "destructive-action"])
            .build();
        // The mnemonic label names the button through a relation, which
        // GTK prefers to the label property.
        unpair.reset_relation(gtk::AccessibleRelation::LabelledBy);
        unpair.update_property(&[gtk::accessible::Property::Label(&format!("Unpair {name}"))]);
        unpair.connect_clicked({
            let context = self.context.clone();
            let public_key = device.public_key.clone();
            move |button| confirm_unpair(&context, button, &public_key, &name, streaming)
        });
        let actions = gtk::Box::new(gtk::Orientation::Vertical, 3);
        actions.append(&copy);
        actions.append(&unpair);
        let popover = gtk::Popover::builder().child(&actions).build();
        for button in [&copy, &unpair] {
            let popover = popover.downgrade();
            button.connect_clicked(move |_| {
                if let Some(popover) = popover.upgrade() {
                    popover.popdown();
                }
            });
        }
        let menu = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(format!("Manage {}", format::device_name(&device.name)))
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .popover(&popover)
            .build();
        row.set_activatable_widget(Some(&menu));
        row.add_suffix(&menu);
        row
    }
}

fn confirm_unpair(
    context: &Context,
    parent: &gtk::Button,
    public_key: &str,
    name: &str,
    streaming: bool,
) {
    let mut body = format!("{name} has to pair again before it can connect to this PC.");
    if streaming {
        body.push_str(" Its session ends now.");
    }
    let dialog = adw::AlertDialog::builder()
        .heading(format!("Unpair {name}?"))
        .body(body)
        .default_response("cancel")
        .close_response("cancel")
        .build();
    dialog.add_responses(&[("cancel", "_Cancel"), ("unpair", "_Unpair")]);
    dialog.set_response_appearance("unpair", adw::ResponseAppearance::Destructive);
    dialog.connect_response(None, {
        let context = context.clone();
        let command = Command::RevokeDevice {
            public_key: public_key.to_owned(),
            name: name.to_owned(),
        };
        move |_, response| {
            if response == "unpair" {
                context.bridge.send(command.clone());
            }
        }
    });
    dialog.present(Some(parent));
}
