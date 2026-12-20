//! The status page's latency strip: the median frame's time from commit to
//! composited as one bar, split into the stages it passed.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;

use crate::format::{self, Breakdown};

const COLORS: [(f64, f64, f64); 4] = [
    (0.38, 0.67, 0.98),
    (0.28, 0.77, 0.64),
    (0.70, 0.59, 0.93),
    (0.93, 0.67, 0.37),
];

const BAR_HEIGHT: i32 = 14;
const GAP: f64 = 2.0;

#[derive(Debug)]
pub struct LatencyStrip {
    root: gtk::Box,
    bar: gtk::DrawingArea,
    legend: Vec<(gtk::Label, gtk::Label)>,
    breakdown: Rc<RefCell<Option<Breakdown>>>,
}

impl LatencyStrip {
    pub fn new() -> Self {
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
        let legend_box = gtk::Box::new(gtk::Orientation::Vertical, 10);
        legend_box.set_margin_top(16);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.add_css_class("dim-label");
        let stage = gtk::Label::builder()
            .label("Frame stage")
            .hexpand(true)
            .xalign(0.0)
            .build();
        header.append(&stage);
        header.append(&gtk::Label::new(Some("Median contribution")));
        legend_box.append(&header);
        let mut legend = Vec::new();
        for index in 0..COLORS.len() {
            let swatch = gtk::Box::builder()
                .width_request(10)
                .height_request(10)
                .valign(gtk::Align::Center)
                .css_classes(["latency-swatch", &format!("latency-swatch-{index}")])
                .build();
            let name = gtk::Label::builder()
                .hexpand(true)
                .xalign(0.0)
                .wrap(true)
                .build();
            let label = gtk::Label::builder()
                .xalign(0.0)
                .css_classes(["numeric"])
                .build();
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            item.append(&swatch);
            item.append(&name);
            item.append(&label);
            legend_box.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            legend_box.append(&item);
            legend.push((name, label));
        }
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("card");
        root.add_css_class("frame-breakdown");
        root.append(&bar);
        root.append(&legend_box);
        Self {
            root,
            bar,
            legend,
            breakdown,
        }
    }

    pub fn widget(&self) -> &gtk::Box {
        &self.root
    }

    pub fn set(&self, breakdown: Breakdown) {
        let mut description = Vec::new();
        for ((stage, label), (name, ms)) in self.legend.iter().zip(breakdown.segments) {
            stage.set_label(name);
            label.set_label(&format::milliseconds(ms));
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
    for ((_, ms), (red, green, blue)) in breakdown.segments.iter().zip(COLORS) {
        if *ms <= 0.0 {
            continue;
        }
        let segment = usable * ms / sum;
        cairo.set_source_rgb(red, green, blue);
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
