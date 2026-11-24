//! The four pages of the main window.

mod devices;
mod pairing;
mod settings;
mod status;

use adw::prelude::*;

pub use devices::DevicesPage;
pub use pairing::PairingPage;
pub use settings::SettingsPage;
pub use status::StatusPage;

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
            self.row
                .upcast_ref::<gtk::Widget>()
                .update_property(&[gtk::accessible::Property::Description(text)]);
        }
    }
}
