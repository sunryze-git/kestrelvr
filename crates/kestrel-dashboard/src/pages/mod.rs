//! The pages of the main window.

mod apps;
mod devices;
mod pairing;
mod settings;
mod status;
mod vr_view;

use adw::prelude::*;

pub use apps::AppsPage;
pub use devices::DevicesPage;
pub use pairing::PairingPage;
pub use settings::SettingsPage;
pub use status::StatusPage;
pub use vr_view::VrViewPage;

/// A row with a title and a read-only value on its right.
#[derive(Debug, Clone)]
struct ValueRow {
    row: adw::ActionRow,
    value: gtk::Label,
}

impl ValueRow {
    fn new(title: &str) -> Self {
        let value = gtk::Label::builder()
            .xalign(1.0)
            .justify(gtk::Justification::Right)
            .wrap(true)
            .natural_wrap_mode(gtk::NaturalWrapMode::None)
            .css_classes(["numeric"])
            .build();
        let row = adw::ActionRow::builder().title(title).build();
        row.add_suffix(&value);
        Self { row, value }
    }

    /// Shows `text`, also to screen readers, which read a row's title and
    /// description but not its suffix.
    fn set(&self, text: &str) {
        if self.value.label() != text {
            self.value.set_label(text);
            set_description(&self.row, text);
        }
    }
}

/// Sets the accessible description of `row`. `AdwActionRow` points its
/// description at its subtitle, and GTK prefers that relation to the
/// description property, so the relation goes.
fn set_description(row: &adw::ActionRow, text: &str) {
    let row = row.upcast_ref::<gtk::Widget>();
    row.reset_relation(gtk::AccessibleRelation::DescribedBy);
    row.update_property(&[gtk::accessible::Property::Description(text)]);
}

/// Whether the window's focus is on `widget` or inside it.
fn holds_focus(widget: &impl IsA<gtk::Widget>) -> bool {
    let widget = widget.upcast_ref::<gtk::Widget>();
    widget
        .root()
        .and_then(|root| root.focus())
        .is_some_and(|focus| focus == *widget || focus.is_ancestor(widget))
}

/// Marks `row` as holding a value that was turned down, in its style and,
/// on the text field that has the focus, to screen readers.
fn set_invalid(row: &adw::EntryRow, invalid: bool) {
    let text = row.delegate();
    let text = text.as_ref().map(Cast::upcast_ref::<gtk::Widget>);
    if invalid {
        row.add_css_class("error");
        if let Some(text) = text {
            text.update_state(&[gtk::accessible::State::Invalid(
                gtk::AccessibleInvalidState::True,
            )]);
        }
    } else {
        row.remove_css_class("error");
        if let Some(text) = text {
            text.reset_state(gtk::AccessibleState::Invalid);
        }
    }
}
