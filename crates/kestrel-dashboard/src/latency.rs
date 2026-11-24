//! The status page's latency strip: the median frame's time from commit to
//! composited as one bar, split into the stages it passed.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;

use crate::format::{self, Breakdown};

/// Opacity of the accent colour for each segment, from first to last. The
/// legend's swatches use the same values in style.css.
const SEGMENT_ALPHA: [f64; 4] = [1.0, 0.75, 0.5, 0.3];

const BAR_HEIGHT: i32 = 14;
const GAP: f64 = 2.0;

#[derive(Debug)]
pub struct LatencyStrip {
    root: gtk::Box,
    total: gtk::Label,
    bar: gtk::DrawingArea,
    legend: Vec<gtk::Label>,
    breakdown: Rc<RefCell<Option<Breakdown>>>,
}

impl LatencyStrip {
    pub fn new() -> Self {
        let total = gtk::Label::builder()
            .xalign(0.0)
            .css_classes(["title-1", "numeric"])
            .build();
        let caption = gtk::Label::builder()
            .label("from commit to composited, median of the last second")
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label"])
            .build();
        let breakdown: Rc<RefCell<Option<Breakdown>>> = Rc::default();
        let bar = gtk::DrawingArea::builder()
            .content_height(BAR_HEIGHT)
            .hexpand(true)
            .margin_top(12)
            .accessible_role(gtk::AccessibleRole::Img)
            .build();
        bar.set_draw_func({
            let breakdown = Rc::clone(&breakdown);
            move |_, cairo, width, height| {
                if let Some(breakdown) = &*breakdown.borrow() {
                    draw(cairo, f64::from(width), f64::from(height), breakdown);
                }
            }
        });
        adw::StyleManager::default().connect_accent_color_notify({
            let bar = bar.clone();
            move |_| bar.queue_draw()
        });

        let legend_box = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(4)
            .min_children_per_line(2)
            .column_spacing(18)
            .row_spacing(6)
            .margin_top(10)
            .homogeneous(true)
            .build();
        let mut legend = Vec::new();
        for index in 0..SEGMENT_ALPHA.len() {
            let swatch = gtk::Box::builder()
                .width_request(10)
                .height_request(10)
                .valign(gtk::Align::Center)
                .css_classes(["latency-swatch", &format!("latency-swatch-{index}")])
                .build();
            let label = gtk::Label::builder()
                .xalign(0.0)
                .css_classes(["numeric"])
                .build();
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            item.append(&swatch);
            item.append(&label);
            legend_box.insert(&item, -1);
            legend.push(label);
        }
        // The legend's items are not interactive.
        let mut child = legend_box.first_child();
        while let Some(item) = child {
            item.set_focusable(false);
            child = item.next_sibling();
        }

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&total);
        root.append(&caption);
        root.append(&bar);
        root.append(&legend_box);
        Self {
            root,
            total,
            bar,
            legend,
            breakdown,
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set(&self, breakdown: Breakdown) {
        self.total
            .set_label(&format::milliseconds(breakdown.total_ms));
        let mut description = Vec::new();
        for (label, (name, ms)) in self.legend.iter().zip(breakdown.segments) {
            label.set_label(&format!("{name} {}", format::milliseconds(ms)));
            description.push(format!("{name} {}", format::milliseconds(ms)));
        }
        self.bar
            .update_property(&[gtk::accessible::Property::Label(&format!(
                "Median frame: {} from commit to composited. {}.",
                format::milliseconds(breakdown.total_ms),
                description.join(", ")
            ))]);
        *self.breakdown.borrow_mut() = Some(breakdown);
        self.bar.queue_draw();
    }
}

/// Segments in proportion to their time, with a gap between them so they
/// stay apart without relying on colour.
fn draw(cairo: &gtk::cairo::Context, width: f64, height: f64, breakdown: &Breakdown) {
    let accent = adw::StyleManager::default().accent_color_rgba();
    let sum: f64 = breakdown.segments.iter().map(|(_, ms)| ms).sum();
    if sum <= 0.0 {
        return;
    }
    let shown = breakdown
        .segments
        .iter()
        .filter(|(_, ms)| *ms > 0.0)
        .count();
    #[expect(clippy::cast_precision_loss, reason = "at most four segments")]
    let usable = width - GAP * shown.saturating_sub(1) as f64;
    let mut x = 0.0;
    for ((_, ms), alpha) in breakdown.segments.iter().zip(SEGMENT_ALPHA) {
        if *ms <= 0.0 {
            continue;
        }
        let segment = usable * ms / sum;
        cairo.set_source_rgba(
            f64::from(accent.red()),
            f64::from(accent.green()),
            f64::from(accent.blue()),
            alpha,
        );
        rounded_rect(cairo, x, 0.0, segment, height, 3.0);
        let _ = cairo.fill();
        x += segment + GAP;
    }
}

fn rounded_rect(cairo: &gtk::cairo::Context, x: f64, y: f64, width: f64, height: f64, radius: f64) {
    let radius = radius.min(width / 2.0).min(height / 2.0);
    let degrees = std::f64::consts::PI / 180.0;
    cairo.new_sub_path();
    cairo.arc(x + width - radius, y + radius, radius, -90.0 * degrees, 0.0);
    cairo.arc(
        x + width - radius,
        y + height - radius,
        radius,
        0.0,
        90.0 * degrees,
    );
    cairo.arc(
        x + radius,
        y + height - radius,
        radius,
        90.0 * degrees,
        180.0 * degrees,
    );
    cairo.arc(
        x + radius,
        y + radius,
        radius,
        180.0 * degrees,
        270.0 * degrees,
    );
    cairo.close_path();
}
