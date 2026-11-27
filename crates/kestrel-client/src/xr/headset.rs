//! OpenXR instance, Vulkan session, swapchains and actions.

use std::ptr;

use ash::vk::{self, Handle as _};
use kestrel_proto::ViewSize;
use kestrel_proto::control::TrackingSet;
use kestrel_transport::XrClock;
use openxr as xr;

use super::gpu::Gpu;
use super::input::XrPoses;
#[cfg(feature = "lobby")]
use super::panel::{Panel, PanelOptions};
use super::picture::{PictureFormat, PictureMemory};
use super::renderer::{Renderer, TARGET_FORMATS, Target, color_range};
use super::sink::{EyeSwapchain, EyeSwapchainFormat, SinkParts, VIEW_CONFIGURATION, XrSink};
use super::{Call as _, Error};
use crate::display::EyeBase;

/// How the headset is set up.
#[derive(Debug, Clone)]
#[cfg_attr(not(target_os = "android"), derive(Default))]
pub struct HeadsetOptions {
    /// Create swapchains the GPU can copy from, so that
    /// [`XrSink::capture_next_frame`] works.
    pub capture: bool,
    /// The native size per eye of the displays the platform can read, from
    /// a [`PanelSource`](crate::display::PanelSource).
    pub panels: Vec<ViewSize>,
    /// The activity the OpenXR loader and instance are created for.
    #[cfg(target_os = "android")]
    pub activity: AndroidActivity,
}

/// The Java VM and the activity of an Android app. The OpenXR loader needs
/// them through `XR_KHR_loader_init_android`, and the instance through
/// `XR_KHR_android_create_instance`.
#[cfg(target_os = "android")]
#[derive(Debug, Clone, Copy)]
pub struct AndroidActivity {
    vm: *mut std::ffi::c_void,
    activity: *mut std::ffi::c_void,
}

#[cfg(target_os = "android")]
impl AndroidActivity {
    /// Wraps the pointers that `android-activity`'s `AndroidApp::vm_as_ptr`
    /// and `AndroidApp::activity_as_ptr` return.
    ///
    /// # Safety
    ///
    /// `vm` must point to the process's JNI `JavaVM`. `activity` must be a
    /// JNI global reference to the `android.app.Activity` that drives the
    /// session's lifecycle. Both must stay valid for as long as this value,
    /// any copy of it, or any [`Headset`] created from it exists.
    #[must_use]
    pub unsafe fn new(vm: *mut std::ffi::c_void, activity: *mut std::ffi::c_void) -> Self {
        Self { vm, activity }
    }

    fn platform_info(self) -> xr::AndroidPlatformInfo {
        // SAFETY: the contract of `AndroidActivity::new` is the one `AndroidPlatformInfo::new`
        // states.
        unsafe { xr::AndroidPlatformInfo::new(self.vm, self.activity) }
    }
}

/// An OpenXR session on the headset, split into the frame sink and the pose
/// source the [`Client`](crate::Client) drives.
pub struct Headset {
    pub sink: XrSink,
    pub poses: XrPoses,
    instance: xr::Instance,
    runtime_name: String,
    system_name: String,
    vendor_id: u32,
    eye_base: EyeBase,
    refresh_rates_millihertz: Vec<u32>,
    eye_gaze: bool,
    /// Where the renderer reads 10-bit pictures from.
    ten_bit_memory: Vec<PictureMemory>,
    /// Declared last: the session and everything drawn with the device must
    /// be gone before the device is destroyed.
    _gpu: Gpu,
}

impl Headset {
    /// Loads the OpenXR loader, checks the runtime's extensions and creates
    /// an instance, a Vulkan session on the runtime's GPU, one swapchain per
    /// eye and the controller actions. The session begins when the runtime
    /// reports it ready, inside [`XrSink`]'s `wait_frame`.
    ///
    /// # Errors
    ///
    /// Fails if the loader cannot be loaded, the runtime lacks
    /// `XR_KHR_vulkan_enable2`, `XR_KHR_convert_timespec_time` or, on
    /// Android, `XR_KHR_android_create_instance`, there is no stereo
    /// headset, or the GPU lacks what the renderer needs.
    pub fn new(options: &HeadsetOptions) -> Result<Self, Error> {
        #[cfg(not(target_os = "android"))]
        let platform = ();
        #[cfg(target_os = "android")]
        let platform = options.activity.platform_info();
        let instance = create_instance(&platform)?;
        let runtime_name = instance
            .properties()
            .call("xrGetInstanceProperties")?
            .runtime_name;
        let system = instance
            .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
            .call("xrGetSystem")?;
        let properties = instance
            .system_properties(system)
            .call("xrGetSystemProperties")?;
        tracing::info!(
            "OpenXR system {:?}, vendor id {:#06x}",
            properties.system_name,
            properties.vendor_id
        );
        let views = view_sizes(&instance, system)?;
        let eye_base = EyeBase::choose(&options.panels, views.recommended);
        tracing::info!(
            "eye size base {}x{} ({:?}); the runtime recommends {}x{}",
            eye_base.size.width,
            eye_base.size.height,
            eye_base.source,
            views.recommended.width,
            views.recommended.height
        );
        let swapchain_size = eye_swapchain_size(eye_base.size, views.max);
        let blend_modes = blend_modes(&instance, system)?;
        let eye_gaze = tracks_eye_gaze(&instance, system);

        let gpu = Gpu::through_openxr(&instance, system)?;
        // SAFETY: the handles are valid, and `Headset` keeps `gpu` until the session and
        // everything made from it are gone. Locals declared below `gpu` are dropped before it.
        let (session, waiter, stream) =
            unsafe { instance.create_session::<xr::Vulkan>(system, &gpu.session_create_info()) }
                .call("xrCreateSession")?;

        let format = swapchain_format(&session)?;
        let mut usage = xr::SwapchainUsageFlags::COLOR_ATTACHMENT;
        if options.capture {
            usage |= xr::SwapchainUsageFlags::TRANSFER_SRC;
        }
        let swapchains = [
            create_swapchain(&gpu.device, &session, format, usage, swapchain_size)?,
            create_swapchain(&gpu.device, &session, format, usage, swapchain_size)?,
        ];
        let renderer = Renderer::new(&gpu, format)?;
        let refresh_rates_millihertz = refresh_rates_millihertz(&instance, &session)?;

        let space_type = reference_space_type(&session)?;
        let space = || {
            session
                .create_reference_space(space_type, xr::Posef::IDENTITY)
                .call("xrCreateReferenceSpace")
        };
        let poses = XrPoses::new(&instance, &session, space()?, eye_gaze)?;
        let eye_gaze = poses.has_eye_gaze();
        let sink_space = space()?;
        let ten_bit_memory = ten_bit_memory(&renderer);
        let sink = XrSink::new(SinkParts {
            instance: instance.clone(),
            session,
            waiter,
            stream,
            space: sink_space,
            blend_modes,
            swapchains,
            eye_swapchain_format: EyeSwapchainFormat {
                device: gpu.device.clone(),
                format,
                usage,
                max_size: views.max,
            },
            renderer,
            capture: options.capture,
        });
        Ok(Self {
            sink,
            poses,
            instance,
            runtime_name,
            system_name: properties.system_name,
            vendor_id: properties.vendor_id,
            eye_base,
            refresh_rates_millihertz,
            eye_gaze,
            ten_bit_memory,
            _gpu: gpu,
        })
    }

    /// Whether the renderer draws 10-bit pictures that a decoder leaves in
    /// `memory`.
    #[must_use]
    pub fn draws_ten_bit(&self, memory: PictureMemory) -> bool {
        self.ten_bit_memory.contains(&memory)
    }

    /// The runtime's `XrTime`, through `XR_KHR_convert_timespec_time`.
    #[must_use]
    pub fn clock(&self) -> XrClock {
        let instance = self.instance.clone();
        XrClock::new(move || super::now(&instance))
    }

    /// The OpenXR runtime's name.
    #[must_use]
    pub fn runtime_name(&self) -> &str {
        &self.runtime_name
    }

    /// The headset's name as the runtime reports it.
    #[must_use]
    pub fn system_name(&self) -> &str {
        &self.system_name
    }

    /// The headset's vendor id as the runtime reports it.
    #[must_use]
    pub fn vendor_id(&self) -> u32 {
        self.vendor_id
    }

    /// The eye size the stream is a share of: the panel's native size, or
    /// else the runtime's recommended size. The eye swapchains have this
    /// size, within the runtime's largest, until a stream gives its own.
    #[must_use]
    pub fn eye_base(&self) -> EyeBase {
        self.eye_base
    }

    /// The display refresh rates the runtime reports, in millihertz. Empty
    /// without `XR_FB_display_refresh_rate`.
    #[must_use]
    pub fn refresh_rates_millihertz(&self) -> &[u32] {
        &self.refresh_rates_millihertz
    }

    /// Whether [`XrPoses`] reads the gaze: the runtime has
    /// `XR_EXT_eye_gaze_interaction` and tracks the eyes of this headset.
    #[must_use]
    pub fn has_eye_tracking(&self) -> bool {
        self.eye_gaze
    }

    /// What [`XrPoses`] sends besides the head pose, and that it applies
    /// haptics.
    #[must_use]
    pub fn tracking(&self) -> TrackingSet {
        let tracking =
            TrackingSet::CONTROLLER_POSE | TrackingSet::CONTROLLER_INPUT | TrackingSet::HAPTICS;
        if self.eye_gaze {
            tracking | TrackingSet::EYE_GAZE
        } else {
            tracking
        }
    }
}

#[cfg(feature = "lobby")]
impl Headset {
    /// Creates the lobby's panel on the session's device and adds it to the
    /// sink, which shows it on top of every frame while it is shown.
    ///
    /// # Errors
    ///
    /// Fails if the swapchains or the painter cannot be created.
    #[expect(
        clippy::used_underscore_binding,
        reason = "`_gpu` is otherwise only kept alive"
    )]
    pub fn add_panel(&mut self, options: PanelOptions) -> Result<(), Error> {
        let session = self.sink.session();
        let format = swapchain_format(session)?;
        let mut usage = xr::SwapchainUsageFlags::COLOR_ATTACHMENT;
        if options.capture {
            usage |= xr::SwapchainUsageFlags::TRANSFER_SRC;
        }
        let [width, height] = options.size_px;
        let quad = create_swapchain(&self._gpu.device, session, format, usage, (width, height))?;
        let extent = super::panel::RAY_EXTENT;
        let ray = create_swapchain(
            &self._gpu.device,
            session,
            format,
            xr::SwapchainUsageFlags::COLOR_ATTACHMENT,
            (extent.width, extent.height),
        )?;
        tracing::info!("lobby panel {width}x{height} in {format:?}");
        let panel = Panel::new(&self._gpu, quad, ray, format, options)?;
        self.sink.add_panel(panel);
        Ok(())
    }
}

impl std::fmt::Debug for Headset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Headset")
            .field("sink", &self.sink)
            .field("eye_base", &self.eye_base)
            .finish_non_exhaustive()
    }
}

/// Loads the loader and creates an instance with the required extensions and
/// the optional ones the runtime has.
fn create_instance(platform: &impl xr::PlatformInfo) -> Result<xr::Instance, Error> {
    // SAFETY: the library the dynamic linker finds as libopenxr_loader.so.1 on Linux, or as
    // libopenxr_loader.so from the APK on Android, is the Khronos loader or a conformant
    // replacement for it.
    let entry =
        unsafe { xr::Entry::load(platform) }.map_err(|error| Error::Loader(error.to_string()))?;
    let available = entry.enumerate_extensions().map_err(|result| {
        if result == xr::sys::Result::ERROR_RUNTIME_UNAVAILABLE {
            Error::NoRuntime
        } else {
            Error::OpenXr {
                call: "xrEnumerateInstanceExtensionProperties",
                result,
            }
        }
    })?;
    let mut enabled = xr::ExtensionSet::default();
    for (supported, wanted, name) in [
        (
            available.khr_vulkan_enable2,
            &mut enabled.khr_vulkan_enable2,
            "XR_KHR_vulkan_enable2",
        ),
        (
            available.khr_convert_timespec_time,
            &mut enabled.khr_convert_timespec_time,
            "XR_KHR_convert_timespec_time",
        ),
    ] {
        if !supported {
            return Err(Error::MissingExtension(name));
        }
        *wanted = true;
    }
    #[cfg(target_os = "android")]
    {
        if !available.khr_android_create_instance {
            return Err(Error::MissingExtension("XR_KHR_android_create_instance"));
        }
        enabled.khr_android_create_instance = true;
    }
    enabled.fb_display_refresh_rate = available.fb_display_refresh_rate;
    enabled.ext_eye_gaze_interaction = available.ext_eye_gaze_interaction;
    let app_info = xr::ApplicationInfo {
        application_name: "KestrelVR",
        engine_name: "kestrel-client",
        api_version: xr::Version::new(1, 0, 0),
        ..Default::default()
    };
    let instance = entry
        .create_instance(&app_info, &enabled, &[], platform)
        .call("xrCreateInstance")?;
    let properties = instance.properties().call("xrGetInstanceProperties")?;
    tracing::info!(
        "OpenXR runtime {} {}",
        properties.runtime_name,
        properties.runtime_version
    );
    Ok(instance)
}

/// Whether the runtime has `XR_EXT_eye_gaze_interaction` and says `system`
/// supports it in `XrSystemEyeGazeInteractionPropertiesEXT`.
fn tracks_eye_gaze(instance: &xr::Instance, system: xr::SystemId) -> bool {
    if instance.exts().ext_eye_gaze_interaction.is_none() {
        return false;
    }
    let mut eye_gaze = xr::sys::SystemEyeGazeInteractionPropertiesEXT {
        ty: xr::sys::SystemEyeGazeInteractionPropertiesEXT::TYPE,
        next: ptr::null_mut(),
        supports_eye_gaze_interaction: false.into(),
    };
    let mut properties = xr::sys::SystemProperties::out(ptr::from_mut(&mut eye_gaze).cast());
    // SAFETY: the instance has the extension, `system` is its system, and `properties` is an
    // `XrSystemProperties` whose next chain holds `eye_gaze`, both alive for the call.
    let result = unsafe {
        (instance.fp().get_system_properties)(instance.as_raw(), system, properties.as_mut_ptr())
    };
    if result.into_raw() < 0 {
        tracing::warn!("xrGetSystemProperties for eye gaze failed: {result:?}");
        return false;
    }
    let supported = eye_gaze.supports_eye_gaze_interaction.into();
    tracing::info!("the OpenXR system tracks the eyes: {supported}");
    supported
}

/// The image sizes the runtime gives for the views.
struct ViewSizes {
    /// The left view's recommended size.
    recommended: ViewSize,
    /// The largest width and height both views allow.
    max: (u32, u32),
}

fn view_sizes(instance: &xr::Instance, system: xr::SystemId) -> Result<ViewSizes, Error> {
    let views = instance
        .enumerate_view_configuration_views(system, VIEW_CONFIGURATION)
        .call("xrEnumerateViewConfigurationViews")?;
    let [left, right] = views.as_slice() else {
        return Err(Error::Unsupported(format!(
            "the headset has {} views; the client needs two",
            views.len()
        )));
    };
    Ok(ViewSizes {
        recommended: ViewSize {
            width: u16::try_from(left.recommended_image_rect_width).unwrap_or(u16::MAX),
            height: u16::try_from(left.recommended_image_rect_height).unwrap_or(u16::MAX),
        },
        max: (
            left.max_image_rect_width.min(right.max_image_rect_width),
            left.max_image_rect_height.min(right.max_image_rect_height),
        ),
    })
}

/// The environment blend modes of the view configuration, at least one.
fn blend_modes(
    instance: &xr::Instance,
    system: xr::SystemId,
) -> Result<Vec<xr::EnvironmentBlendMode>, Error> {
    let modes = instance
        .enumerate_environment_blend_modes(system, VIEW_CONFIGURATION)
        .call("xrEnumerateEnvironmentBlendModes")?;
    if modes.is_empty() {
        return Err(Error::Unsupported(
            "the headset reports no blend modes".to_owned(),
        ));
    }
    tracing::info!("OpenXR environment blend modes {modes:?}");
    Ok(modes)
}

/// `STAGE` where the runtime has one, else `LOCAL`.
fn reference_space_type(
    session: &xr::Session<xr::Vulkan>,
) -> Result<xr::ReferenceSpaceType, Error> {
    let spaces = session
        .enumerate_reference_spaces()
        .call("xrEnumerateReferenceSpaces")?;
    if spaces.contains(&xr::ReferenceSpaceType::STAGE) {
        return Ok(xr::ReferenceSpaceType::STAGE);
    }
    tracing::warn!("the OpenXR runtime has no STAGE space; tracking uses LOCAL");
    Ok(xr::ReferenceSpaceType::LOCAL)
}

fn swapchain_format(session: &xr::Session<xr::Vulkan>) -> Result<vk::Format, Error> {
    let formats = session
        .enumerate_swapchain_formats()
        .call("xrEnumerateSwapchainFormats")?;
    TARGET_FORMATS
        .into_iter()
        .find(|format| u32::try_from(format.as_raw()).is_ok_and(|format| formats.contains(&format)))
        .ok_or_else(|| {
            Error::Unsupported(
                "the OpenXR runtime offers no 8-bit RGBA or BGRA swapchain format".to_owned(),
            )
        })
}

/// The size of an eye swapchain for eyes of `eye` size: that size, within
/// the runtime's largest image size `max`.
pub(crate) fn eye_swapchain_size(eye: ViewSize, max: (u32, u32)) -> (u32, u32) {
    (
        u32::from(eye.width).min(max.0),
        u32::from(eye.height).min(max.1),
    )
}

pub(crate) fn create_swapchain(
    device: &ash::Device,
    session: &xr::Session<xr::Vulkan>,
    format: vk::Format,
    usage: xr::SwapchainUsageFlags,
    (width, height): (u32, u32),
) -> Result<EyeSwapchain, Error> {
    let swapchain = session
        .create_swapchain(&xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: usage,
            format: u32::try_from(format.as_raw()).expect("swapchain formats are positive"),
            sample_count: 1,
            width,
            height,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        })
        .call("xrCreateSwapchain")?;
    let images = swapchain
        .enumerate_images()
        .call("xrEnumerateSwapchainImages")?;
    let mut eye = EyeSwapchain {
        swapchain,
        targets: Vec::with_capacity(images.len()),
        device: device.clone(),
        size: (width, height),
    };
    for image in images {
        let image = vk::Image::from_raw(image);
        let view_info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(color_range());
        // SAFETY: the runtime created the image on `device` with `format`. On failure,
        // dropping `eye` destroys the views made so far.
        let view =
            unsafe { device.create_image_view(&view_info, None) }.call("vkCreateImageView")?;
        eye.targets.push(Target {
            image,
            view,
            extent: vk::Extent2D { width, height },
        });
    }
    Ok(eye)
}

/// The rates the display can switch to, in millihertz, or none without
/// `XR_FB_display_refresh_rate`.
fn refresh_rates_millihertz(
    instance: &xr::Instance,
    session: &xr::Session<xr::Vulkan>,
) -> Result<Vec<u32>, Error> {
    let refresh_rates = if instance.exts().fb_display_refresh_rate.is_some() {
        session
            .enumerate_display_refresh_rates()
            .call("xrEnumerateDisplayRefreshRatesFB")?
    } else {
        Vec::new()
    };
    tracing::info!("OpenXR display refresh rates {refresh_rates:?} Hz");
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "display refresh rates are small positive numbers"
    )]
    Ok(refresh_rates
        .iter()
        .map(|hz| (hz * 1000.0).round() as u32)
        .collect())
}

/// Where `renderer` reads 10-bit pictures from.
fn ten_bit_memory(renderer: &Renderer) -> Vec<PictureMemory> {
    let memory: Vec<_> = [
        PictureMemory::System,
        PictureMemory::Dmabuf,
        PictureMemory::HardwareBuffer,
    ]
    .into_iter()
    .filter(|memory| renderer.samples(PictureFormat::P010, *memory))
    .collect();
    tracing::info!("the renderer draws 10-bit pictures from {memory:?}");
    memory
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eye_swapchains_take_the_eye_size_within_the_runtimes_largest() {
        let eye = ViewSize {
            width: 3328,
            height: 3520,
        };
        assert_eq!(eye_swapchain_size(eye, (8192, 8192)), (3328, 3520));
        assert_eq!(eye_swapchain_size(eye, (2048, 4096)), (2048, 3520));
    }
}
