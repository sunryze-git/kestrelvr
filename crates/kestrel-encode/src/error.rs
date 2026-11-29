use ash::vk;

/// Errors from device setup and encoding.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The Vulkan loader could not be loaded.
    #[error("cannot load the Vulkan loader (libvulkan.so.1): {0}")]
    Loading(#[from] ash::LoadingError),
    /// A Vulkan call failed.
    #[error("{call} failed: {result}")]
    Vulkan {
        /// The Vulkan command that failed.
        call: &'static str,
        /// What it returned.
        result: vk::Result,
    },
    /// No physical device has the queues and extensions H.265 encoding needs.
    #[error(
        "no Vulkan device supports H.265 encode with Vulkan 1.3; check that the GPU driver exposes VK_KHR_video_encode_h265"
    )]
    NoDevice,
    /// The device or driver lacks something the encoder needs.
    #[error("{0}")]
    Unsupported(String),
    /// The encoder configuration or an input image does not fit the encode session.
    #[error("{0}")]
    InvalidInput(String),
    /// The GPU did not finish a frame in time.
    #[error("the GPU took longer than {0:?} to finish a frame; it may be hung or overloaded")]
    Timeout(std::time::Duration),
    /// The driver reported that encoding a frame failed.
    #[error("the driver reported encode status {0:?} for a frame")]
    EncodeFailed(vk::QueryResultStatusKHR),
}

/// Attaches the failing Vulkan command's name to a `VkResult`.
pub(crate) trait VkResultExt<T> {
    fn call(self, call: &'static str) -> Result<T, Error>;
}

impl<T> VkResultExt<T> for ash::VkResult<T> {
    fn call(self, call: &'static str) -> Result<T, Error> {
        self.map_err(|result| Error::Vulkan { call, result })
    }
}
