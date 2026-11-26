//! Human-readable rendering of a [`Report`].

use std::io::{self, Write};

use crate::{
    decode::DecodeReport,
    report::{Report, Section},
    v4l2::{Device, DeviceKind, FrameSize, V4l2Report},
    vulkan::{PhysicalDevice, VulkanReport},
    xr::{HmdSystem, OpenXrReport},
};

pub fn write(out: &mut impl Write, report: &Report) -> io::Result<()> {
    writeln!(out, "kestrel-probe {}", report.probe_version)?;
    writeln!(out, "arch: {}", report.arch)?;
    section(out, 0, "kernel", &report.kernel, |out, kernel| {
        writeln!(out, "kernel: {kernel}")
    })?;
    writeln!(out)?;
    section(out, 0, "OpenXR", &report.openxr, openxr)?;
    writeln!(out)?;
    section(out, 0, "Vulkan", &report.vulkan, vulkan)?;
    writeln!(out)?;
    section(out, 0, "V4L2", &report.v4l2, v4l2)?;
    for decode_report in report.decode.iter().flatten() {
        writeln!(out)?;
        section(out, 0, "decode test", decode_report, decode)?;
    }
    Ok(())
}

/// Writes `label: unavailable: <reason>` for a missing section, or lets `body` write it.
fn section<W: Write, T>(
    out: &mut W,
    indent: usize,
    label: &str,
    section: &Section<T>,
    body: impl FnOnce(&mut W, &T) -> io::Result<()>,
) -> io::Result<()> {
    match section {
        Section::Available(value) => body(out, value),
        Section::Unavailable { unavailable } => {
            writeln!(out, "{:indent$}{label}: unavailable: {unavailable}", "")
        }
    }
}

fn openxr(out: &mut impl Write, xr: &OpenXrReport) -> io::Result<()> {
    writeln!(out, "OpenXR")?;
    writeln!(out, "  runtime: {} {}", xr.runtime_name, xr.runtime_version)?;
    writeln!(out, "  extensions ({}):", xr.extensions.len())?;
    for name in &xr.extensions {
        writeln!(out, "    {name}")?;
    }
    section(out, 2, "system", &xr.system, hmd_system)
}

fn hmd_system(out: &mut impl Write, system: &HmdSystem) -> io::Result<()> {
    writeln!(
        out,
        "  system: {} (vendor {:#06x})",
        system.name, system.vendor_id
    )?;
    writeln!(
        out,
        "    tracking: orientation {}, position {}",
        system.orientation_tracking, system.position_tracking
    )?;
    writeln!(
        out,
        "    max swapchain: {}x{}, max layers: {}",
        system.max_swapchain_width, system.max_swapchain_height, system.max_layer_count
    )?;
    writeln!(
        out,
        "    view configurations: {}",
        system.view_configurations.join(", ")
    )?;
    section(out, 4, "stereo views", &system.stereo, |out, stereo| {
        writeln!(
            out,
            "    stereo views (fov mutable: {}):",
            stereo.fov_mutable
        )?;
        for (index, view) in stereo.views.iter().enumerate() {
            writeln!(
                out,
                "      {index}: recommended {}x{} ({} samples), max {}x{} ({} samples)",
                view.recommended_width,
                view.recommended_height,
                view.recommended_samples,
                view.max_width,
                view.max_height,
                view.max_samples
            )?;
        }
        Ok(())
    })?;
    section(out, 4, "blend modes", &system.blend_modes, |out, modes| {
        writeln!(out, "    blend modes: {}", modes.join(", "))
    })?;
    section(
        out,
        4,
        "refresh rates",
        &system.refresh_rates,
        |out, rates| {
            let supported: Vec<String> = rates.supported.iter().map(|hz| format!("{hz}")).collect();
            writeln!(
                out,
                "    refresh rates: {} Hz (current {} Hz)",
                supported.join(", "),
                rates.current
            )
        },
    )
}

fn vulkan(out: &mut impl Write, vulkan: &VulkanReport) -> io::Result<()> {
    writeln!(out, "Vulkan")?;
    writeln!(out, "  loader: {}", vulkan.loader_version)?;
    if vulkan.devices.is_empty() {
        writeln!(out, "  no physical devices")?;
    }
    for device in &vulkan.devices {
        physical_device(out, device)?;
    }
    Ok(())
}

fn physical_device(out: &mut impl Write, device: &PhysicalDevice) -> io::Result<()> {
    writeln!(
        out,
        "  {} ({}, {:#06x}:{:#06x}, Vulkan {})",
        device.name, device.device_type, device.vendor_id, device.device_id, device.api_version
    )?;
    section(out, 4, "driver", &device.driver, |out, driver| {
        writeln!(
            out,
            "    driver: {} {} ({})",
            driver.name, driver.info, driver.id
        )
    })?;
    writeln!(out, "    client extensions:")?;
    for extension in &device.client_extensions {
        writeln!(
            out,
            "      {}: {}",
            extension.name,
            yes_no(extension.supported)
        )?;
    }
    writeln!(
        out,
        "    samplerYcbcrConversion feature: {}",
        yes_no(device.sampler_ycbcr_conversion)
    )?;
    section(
        out,
        4,
        "video decode queues",
        &device.video_decode_queues,
        |out, queues| {
            if queues.is_empty() {
                return writeln!(out, "    video decode queues: none");
            }
            writeln!(out, "    video decode queues:")?;
            for queue in queues {
                writeln!(
                    out,
                    "      family {}: {} queues, codecs: {}",
                    queue.family_index,
                    queue.queue_count,
                    queue.codecs.join(", ")
                )?;
            }
            Ok(())
        },
    )
}

fn v4l2(out: &mut impl Write, v4l2: &V4l2Report) -> io::Result<()> {
    writeln!(out, "V4L2")?;
    if v4l2.devices.is_empty() {
        writeln!(out, "  no /dev/video* devices")?;
    }
    for entry in &v4l2.devices {
        let label = entry.path.display().to_string();
        section(out, 2, &label, &entry.device, |out, device| {
            v4l2_device(out, &label, device)
        })?;
    }
    Ok(())
}

fn v4l2_device(out: &mut impl Write, label: &str, device: &Device) -> io::Result<()> {
    let kind = match device.kind {
        DeviceKind::M2mMultiplanar => "M2M, multi-planar",
        DeviceKind::M2m => "M2M",
        DeviceKind::Other => "not M2M",
    };
    writeln!(
        out,
        "  {label}: {} ({}, {}) {kind}",
        device.card, device.driver, device.bus_info
    )?;
    for format in &device.output_formats {
        let compressed = if format.compressed {
            ", compressed"
        } else {
            ""
        };
        writeln!(
            out,
            "    OUTPUT {} ({}{compressed})",
            format.fourcc, format.description
        )?;
        section(out, 6, "frame sizes", &format.frame_sizes, |out, sizes| {
            let sizes: Vec<String> = sizes.iter().map(frame_size).collect();
            let sizes = if sizes.is_empty() {
                "none reported".to_owned()
            } else {
                sizes.join(", ")
            };
            writeln!(out, "      frame sizes: {sizes}")
        })?;
        section(
            out,
            6,
            "CAPTURE",
            &format.capture_formats,
            |out, formats| {
                let formats: Vec<String> = formats
                    .iter()
                    .map(|format| format!("{} ({})", format.fourcc, format.description))
                    .collect();
                writeln!(out, "      CAPTURE: {}", formats.join(", "))
            },
        )?;
    }
    Ok(())
}

fn decode(out: &mut impl Write, report: &DecodeReport) -> io::Result<()> {
    writeln!(out, "decode test")?;
    writeln!(
        out,
        "  device: {} ({}, {})",
        report.device, report.card, report.driver
    )?;
    writeln!(out, "  clip: {}", report.clip)?;
    writeln!(
        out,
        "  pictures: {} of {} access units, first after {:.1} ms",
        report.pictures, report.access_units, report.first_picture_ms
    )?;
    let timing = &report.decode_ms;
    writeln!(
        out,
        "  decode time: median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
        timing.median, timing.p95, timing.max
    )?;
    if let Some(layout) = &report.layout {
        let planes: Vec<String> = layout
            .planes
            .iter()
            .map(|[offset, stride]| format!("offset {offset} stride {stride}"))
            .collect();
        writeln!(
            out,
            "  layout: {} {}x{}, modifier {:#x}, {}",
            layout.fourcc,
            layout.width,
            layout.height,
            layout.modifier,
            planes.join("; ")
        )?;
    }
    section(
        out,
        2,
        "pictures match",
        &report.pictures_match,
        |out, check| {
            writeln!(
                out,
                "  pictures match the software decode: {}, differ: {:?}",
                check.matched, check.mismatched
            )
        },
    )?;
    section(
        out,
        2,
        "resume after flush",
        &report.resume_after_flush,
        |out, check| {
            writeln!(
                out,
                "  resume after flush: {} drained, first picture {}, {} pictures",
                check.drained,
                frame_number(check.first_picture),
                check.pictures
            )
        },
    )?;
    section(
        out,
        2,
        "corrupt input",
        &report.corrupt_input,
        |out, check| {
            writeln!(
                out,
                "  corrupt frame 1: keyframe requested at {}, {} pictures before the keyframe, \
             recovered at {}",
                frame_number(check.keyframe_requested_at),
                check.pictures_before_keyframe,
                frame_number(check.recovered_at)
            )
        },
    )
}

fn frame_number(frame: Option<u64>) -> String {
    frame.map_or_else(|| "none".to_owned(), |frame| format!("frame {frame}"))
}

fn frame_size(size: &FrameSize) -> String {
    match *size {
        FrameSize::Discrete { width, height } => format!("{width}x{height}"),
        FrameSize::Range {
            min_width,
            max_width,
            step_width,
            min_height,
            max_height,
            step_height,
        } => format!(
            "{min_width}x{min_height} to {max_width}x{max_height} (step {step_width}x{step_height})"
        ),
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unavailable<T>(reason: &str) -> Section<T> {
        Section::Unavailable {
            unavailable: reason.to_owned(),
        }
    }

    #[test]
    fn missing_sections_name_the_reason() {
        let report = Report {
            probe_version: "0.1.0",
            arch: "aarch64",
            kernel: Section::Available("6.11.11".to_owned()),
            openxr: unavailable("cannot load libopenxr_loader.so.1"),
            vulkan: unavailable("cannot load libvulkan.so.1"),
            v4l2: Section::Available(V4l2Report {
                devices: Vec::new(),
            }),
            decode: None,
        };
        let mut text = Vec::new();
        write(&mut text, &report).expect("writing to a Vec cannot fail");
        let text = String::from_utf8(text).expect("report text is UTF-8");
        assert_eq!(
            text,
            "kestrel-probe 0.1.0\n\
             arch: aarch64\n\
             kernel: 6.11.11\n\
             \n\
             OpenXR: unavailable: cannot load libopenxr_loader.so.1\n\
             \n\
             Vulkan: unavailable: cannot load libvulkan.so.1\n\
             \n\
             V4L2\n  no /dev/video* devices\n"
        );
    }

    #[test]
    fn frame_size_ranges_show_steps() {
        let range = FrameSize::Range {
            min_width: 96,
            max_width: 8192,
            step_width: 16,
            min_height: 96,
            max_height: 4352,
            step_height: 16,
        };
        assert_eq!(frame_size(&range), "96x96 to 8192x4352 (step 16x16)");
    }
}
