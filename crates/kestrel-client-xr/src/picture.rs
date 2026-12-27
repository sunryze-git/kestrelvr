//! The formats of decoded pictures the renderer samples, and where they
//! come from.

use ash::vk;
#[cfg(target_os = "linux")]
use kestrel_decode::{DRM_FORMAT_NV12, DRM_FORMAT_P010};

/// A two-plane 4:2:0 picture format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PictureFormat {
    /// 8-bit, from H.264 and H.265 Main streams.
    Nv12,
    /// 10-bit in the top bits of 16, from H.265 Main 10 streams.
    P010,
}

impl PictureFormat {
    /// The format's position in arrays indexed by format.
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Nv12 => 0,
            Self::P010 => 1,
        }
    }

    /// The multi-planar Vulkan format the renderer's images and imports use.
    /// The sampler's `Y'CbCr` conversion scales P010's 10-bit codes by 1023,
    /// as `VK_SAMPLER_YCBCR_RANGE_ITU_FULL` defines for 10-bit components.
    pub(crate) fn vk_format(self) -> vk::Format {
        match self {
            Self::Nv12 => vk::Format::G8_B8R8_2PLANE_420_UNORM,
            Self::P010 => vk::Format::G10X6_B10X6R10X6_2PLANE_420_UNORM_3PACK16,
        }
    }

    /// The tiling of the images that pictures in system memory are copied
    /// into.
    pub(crate) fn upload_tiling(self) -> vk::ImageTiling {
        match self {
            Self::Nv12 => vk::ImageTiling::OPTIMAL,
            // Workaround: Turnip in Mesa 27.0.0-devel corrupts copies into
            // UBWC-compressed P010 images, and linear images are never compressed.
            Self::P010 => vk::ImageTiling::LINEAR,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::P010 => "P010",
        }
    }

    /// Bytes per luma sample.
    pub(crate) fn sample_bytes(self) -> usize {
        match self {
            Self::Nv12 => 1,
            Self::P010 => 2,
        }
    }

    /// The format of a dmabuf with DRM fourcc `fourcc`.
    #[cfg(target_os = "linux")]
    pub(crate) fn of_drm_fourcc(fourcc: u32) -> Option<Self> {
        match fourcc {
            DRM_FORMAT_NV12 => Some(Self::Nv12),
            DRM_FORMAT_P010 => Some(Self::P010),
            _ => None,
        }
    }
}

/// Where a decoder leaves its pictures, which decides how the renderer
/// reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureMemory {
    /// Planes in system memory, which the renderer uploads.
    System,
    /// Linear dmabufs, which the renderer imports and samples in place.
    Dmabuf,
    /// Android hardware buffers, which the renderer imports and samples in
    /// place.
    HardwareBuffer,
}

/// A `Y'CbCr` conversion and the format features it needs of every image
/// sampled through it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Conversion {
    pub conversion: vk::SamplerYcbcrConversion,
    pub features: vk::FormatFeatureFlags,
}
