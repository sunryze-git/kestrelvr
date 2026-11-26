use serde::Serialize;

use crate::{decode::DecodeReport, v4l2::V4l2Report, vulkan::VulkanReport, xr::OpenXrReport};

/// A part of the report that is either filled in or explains why it could not be.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum Section<T> {
    Available(T),
    Unavailable { unavailable: String },
}

impl<T> From<anyhow::Result<T>> for Section<T> {
    fn from(result: anyhow::Result<T>) -> Self {
        match result {
            Ok(value) => Self::Available(value),
            Err(err) => Self::Unavailable {
                unavailable: format!("{err:#}"),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub probe_version: &'static str,
    pub arch: &'static str,
    pub kernel: Section<String>,
    pub openxr: Section<OpenXrReport>,
    pub vulkan: Section<VulkanReport>,
    pub v4l2: Section<V4l2Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decode: Option<Vec<Section<DecodeReport>>>,
}

impl Report {
    /// Probes everything, and with `decode` also runs the decode test on
    /// each bundled clip.
    pub fn collect(decode: bool) -> Self {
        Self {
            probe_version: env!("CARGO_PKG_VERSION"),
            arch: std::env::consts::ARCH,
            kernel: kernel_release().into(),
            openxr: crate::xr::probe().into(),
            vulkan: crate::vulkan::probe().into(),
            v4l2: crate::v4l2::probe().into(),
            decode: decode.then(|| {
                crate::decode::CLIPS
                    .iter()
                    .map(|clip| crate::decode::run(clip).into())
                    .collect()
            }),
        }
    }
}

fn kernel_release() -> anyhow::Result<String> {
    let uts = nix::sys::utsname::uname()?;
    Ok(uts.release().to_string_lossy().into_owned())
}
