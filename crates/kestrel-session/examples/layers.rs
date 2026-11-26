//! An OpenXR app that submits a projection layer and two quad layers, or with
//! `--overlay` the quads alone in an `XR_EXTX_overlay` session, to test the
//! session's layer compositing. The images are fixed patterns, so a snapshot
//! of the stream shows where each layer landed:
//!
//! - Projection: dark blue in the left eye and dark red in the right, with a
//!   white cross 8 pixels wide through the centre of the image.
//! - Quad A, in view space: white top half, red bottom left and green bottom
//!   right, opaque.
//! - Quad B, in local space: yellow at half alpha, unpremultiplied, blended
//!   with the texture's alpha.
//!
//! With `--alpha-blend` the app ends its frames with
//! `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND`, and the projection's background is
//! transparent, so only the cross and the quads cover the room.
//!
//! The app prints the views it located and the quads' poses, so their place
//! in each eye can be computed. Run it against the session with
//! `XR_RUNTIME_JSON` set to the session's runtime manifest.

use std::ffi::c_void;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ash::vk::{self, Handle as _};
use clap::Parser;
use openxr as xr;
use xr::sys::Handle as _;

#[derive(Debug, Parser)]
struct Args {
    /// Submit the quads alone, from an `XR_EXTX_overlay` session.
    #[arg(long)]
    overlay: bool,
    /// Create `R8G8B8A8_UNORM` swapchains instead of `R8G8B8A8_SRGB`.
    #[arg(long)]
    unorm: bool,
    /// Exit after this many frames. Without it the app runs until it is
    /// stopped.
    #[arg(long, value_name = "N")]
    frames: Option<u64>,
    /// End frames with `XR_ENVIRONMENT_BLEND_MODE_ALPHA_BLEND`, over a
    /// transparent projection background.
    #[arg(long)]
    alpha_blend: bool,
}

const QUAD_SIZE: u32 = 256;

const QUAD_A_POSE: xr::Posef = xr::Posef {
    orientation: xr::Quaternionf::IDENTITY,
    position: xr::Vector3f {
        x: -0.15,
        y: 0.1,
        z: -1.0,
    },
};
const QUAD_A_SIZE: xr::Extent2Df = xr::Extent2Df {
    width: 0.2,
    height: 0.2,
};
const QUAD_B_POSE: xr::Posef = xr::Posef {
    orientation: xr::Quaternionf::IDENTITY,
    position: xr::Vector3f {
        x: 0.2,
        y: -0.15,
        z: -1.5,
    },
};
const QUAD_B_SIZE: xr::Extent2Df = xr::Extent2Df {
    width: 0.3,
    height: 0.3,
};

fn main() -> Result<()> {
    let args = Args::parse();
    App::new(&args)?.run(&args)
}

/// Fields drop in order: the swapchains and spaces before the session, and
/// the session before the device it renders with.
struct App {
    /// One per eye, empty with `--overlay`.
    eyes: Vec<Layer>,
    quad_a: Layer,
    quad_b: Layer,
    view_space: xr::Space,
    local_space: xr::Space,
    stream: xr::FrameStream<xr::Vulkan>,
    waiter: xr::FrameWaiter,
    session: xr::Session<xr::Vulkan>,
    gpu: Gpu,
    instance: xr::Instance,
    view_size: vk::Extent2D,
    blend_mode: xr::EnvironmentBlendMode,
}

impl App {
    fn new(args: &Args) -> Result<Self> {
        // SAFETY: loads the system OpenXR loader.
        let entry = unsafe { xr::Entry::load(&()) }.context("cannot load the OpenXR loader")?;
        let available = entry.enumerate_extensions()?;
        if !available.khr_vulkan_enable2 {
            bail!("the runtime lacks XR_KHR_vulkan_enable2");
        }
        if args.overlay && !available.extx_overlay {
            bail!("the runtime lacks XR_EXTX_overlay");
        }
        let mut extensions = xr::ExtensionSet::default();
        extensions.khr_vulkan_enable2 = true;
        extensions.extx_overlay = args.overlay;
        let instance = entry.create_instance(
            &xr::ApplicationInfo {
                application_name: "kestrel layers",
                application_version: 0,
                engine_name: "none",
                engine_version: 0,
                api_version: xr::Version::new(1, 0, 0),
            },
            &extensions,
            &[],
            &(),
        )?;
        let system = instance.system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)?;
        let views = instance.enumerate_view_configuration_views(
            system,
            xr::ViewConfigurationType::PRIMARY_STEREO,
        )?;
        let view_size = vk::Extent2D {
            width: views[0].recommended_image_rect_width,
            height: views[0].recommended_image_rect_height,
        };
        let blend_mode = blend_mode(&instance, system, args.alpha_blend)?;
        let gpu = Gpu::through_openxr(&instance, system)?;

        let (session, waiter, stream) = if args.overlay {
            let overlay = xr::sys::SessionCreateInfoOverlayEXTX {
                ty: xr::sys::SessionCreateInfoOverlayEXTX::TYPE,
                next: std::ptr::null(),
                create_flags: xr::sys::OverlaySessionCreateFlagsEXTX::EMPTY,
                session_layers_placement: 1,
            };
            // SAFETY: the binding names the live instance, device and queue,
            // and the chain lives until the call returns.
            unsafe { create_session(&instance, system, &gpu, (&raw const overlay).cast()) }?
        } else {
            // SAFETY: as above, without a chained structure.
            unsafe { create_session(&instance, system, &gpu, std::ptr::null()) }?
        };
        let view_space =
            session.create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)?;
        let local_space =
            session.create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)?;

        let format = if args.unorm {
            vk::Format::R8G8B8A8_UNORM
        } else {
            vk::Format::R8G8B8A8_SRGB
        };
        let eyes = if args.overlay {
            Vec::new()
        } else {
            let backgrounds = if args.alpha_blend {
                [[0, 0, 0, 0]; 2]
            } else {
                [[30, 30, 90, 255], [90, 30, 30, 255]]
            };
            backgrounds
                .into_iter()
                .map(|background| {
                    Layer::new(&session, &gpu, format, view_size, |x, y| {
                        projection_texel(view_size, background, x, y)
                    })
                })
                .collect::<Result<_>>()?
        };
        let quad_extent = vk::Extent2D {
            width: QUAD_SIZE,
            height: QUAD_SIZE,
        };
        let quad_a = Layer::new(&session, &gpu, format, quad_extent, quad_a_texel)?;
        let quad_b = Layer::new(&session, &gpu, format, quad_extent, |_, _| {
            [255, 255, 0, 128]
        })?;
        Ok(Self {
            eyes,
            quad_a,
            quad_b,
            view_space,
            local_space,
            stream,
            waiter,
            session,
            gpu,
            instance,
            view_size,
            blend_mode,
        })
    }

    fn run(mut self, args: &Args) -> Result<()> {
        let mut running = false;
        let mut frames = 0;
        let mut printed = false;
        let mut exit_requested = false;
        let mut events = xr::EventDataBuffer::new();
        loop {
            if !exit_requested && args.frames.is_some_and(|n| frames >= n) {
                self.session.request_exit()?;
                exit_requested = true;
            }
            while let Some(event) = self.instance.poll_event(&mut events)? {
                match event {
                    xr::Event::SessionStateChanged(change) => {
                        println!("session state {:?}", change.state());
                        match change.state() {
                            xr::SessionState::READY => {
                                self.session
                                    .begin(xr::ViewConfigurationType::PRIMARY_STEREO)?;
                                running = true;
                            }
                            xr::SessionState::STOPPING => {
                                self.session.end()?;
                                running = false;
                            }
                            xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                                return Ok(());
                            }
                            _ => {}
                        }
                    }
                    xr::Event::InstanceLossPending(_) => return Ok(()),
                    _ => {}
                }
            }
            if !running {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let state = self.waiter.wait()?;
            self.stream.begin()?;
            if !state.should_render {
                self.stream
                    .end(state.predicted_display_time, self.blend_mode, &[])?;
                continue;
            }
            let (_, views) = self.session.locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                state.predicted_display_time,
                &self.local_space,
            )?;
            if !printed {
                self.print_scene(&views, state.predicted_display_time)?;
                printed = true;
            }
            self.submit(&views, state.predicted_display_time)?;
            frames += 1;
        }
    }

    fn submit(&mut self, views: &[xr::View], display_time: xr::Time) -> Result<()> {
        for layer in self
            .eyes
            .iter_mut()
            .chain([&mut self.quad_a, &mut self.quad_b])
        {
            layer.acquire(&self.gpu)?;
        }
        let rect = |extent: vk::Extent2D| xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: i32::try_from(extent.width).unwrap_or(i32::MAX),
                height: i32::try_from(extent.height).unwrap_or(i32::MAX),
            },
        };
        let quad_rect = rect(vk::Extent2D {
            width: QUAD_SIZE,
            height: QUAD_SIZE,
        });
        let projection_views: Vec<_> = self
            .eyes
            .iter()
            .zip(views)
            .map(|(eye, view)| {
                xr::CompositionLayerProjectionView::new()
                    .pose(view.pose)
                    .fov(view.fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&eye.swapchain)
                            .image_rect(rect(self.view_size)),
                    )
            })
            .collect();
        let projection_flags = if self.blend_mode == xr::EnvironmentBlendMode::ALPHA_BLEND {
            xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
        } else {
            xr::CompositionLayerFlags::EMPTY
        };
        let projection = xr::CompositionLayerProjection::new()
            .layer_flags(projection_flags)
            .space(&self.local_space)
            .views(&projection_views);
        let quad_a = xr::CompositionLayerQuad::new()
            .space(&self.view_space)
            .eye_visibility(xr::EyeVisibility::BOTH)
            .sub_image(
                xr::SwapchainSubImage::new()
                    .swapchain(&self.quad_a.swapchain)
                    .image_rect(quad_rect),
            )
            .pose(QUAD_A_POSE)
            .size(QUAD_A_SIZE);
        let quad_b = xr::CompositionLayerQuad::new()
            .space(&self.local_space)
            .layer_flags(
                xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
                    | xr::CompositionLayerFlags::UNPREMULTIPLIED_ALPHA,
            )
            .eye_visibility(xr::EyeVisibility::BOTH)
            .sub_image(
                xr::SwapchainSubImage::new()
                    .swapchain(&self.quad_b.swapchain)
                    .image_rect(quad_rect),
            )
            .pose(QUAD_B_POSE)
            .size(QUAD_B_SIZE);
        let mut layers: Vec<&xr::CompositionLayerBase<'_, xr::Vulkan>> = Vec::new();
        if !self.eyes.is_empty() {
            layers.push(&*projection);
        }
        layers.extend([&*quad_a, &*quad_b]);
        self.stream.end(display_time, self.blend_mode, &layers)?;
        Ok(())
    }

    fn print_scene(&self, views: &[xr::View], display_time: xr::Time) -> Result<()> {
        let head = self
            .view_space
            .locate(&self.local_space, display_time)?
            .pose;
        println!(
            "eye size {}x{}",
            self.view_size.width, self.view_size.height
        );
        println!("head in local {}", pose_text(head));
        for (eye, view) in ["left", "right"].iter().zip(views) {
            let fov = view.fov;
            println!(
                "{eye} view in local {} fov left {} right {} up {} down {}",
                pose_text(view.pose),
                fov.angle_left,
                fov.angle_right,
                fov.angle_up,
                fov.angle_down
            );
        }
        println!(
            "quad A in view {} size {}x{}",
            pose_text(QUAD_A_POSE),
            QUAD_A_SIZE.width,
            QUAD_A_SIZE.height
        );
        println!(
            "quad B in local {} size {}x{}",
            pose_text(QUAD_B_POSE),
            QUAD_B_SIZE.width,
            QUAD_B_SIZE.height
        );
        Ok(())
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // SAFETY: the device is live.
        if let Err(error) = unsafe { self.gpu.device.device_wait_idle() } {
            eprintln!("vkDeviceWaitIdle failed: {error}");
        }
    }
}

/// `ALPHA_BLEND` with `alpha_blend`, if the runtime offers it, or else `OPAQUE`.
fn blend_mode(
    instance: &xr::Instance,
    system: xr::SystemId,
    alpha_blend: bool,
) -> Result<xr::EnvironmentBlendMode> {
    if !alpha_blend {
        return Ok(xr::EnvironmentBlendMode::OPAQUE);
    }
    let modes = instance
        .enumerate_environment_blend_modes(system, xr::ViewConfigurationType::PRIMARY_STEREO)?;
    if !modes.contains(&xr::EnvironmentBlendMode::ALPHA_BLEND) {
        bail!(
            "the runtime offers the blend modes {modes:?}, without ALPHA_BLEND; connect a \
             headset that shows the room, such as the headless client with --passthrough"
        );
    }
    Ok(xr::EnvironmentBlendMode::ALPHA_BLEND)
}

fn pose_text(pose: xr::Posef) -> String {
    let (o, p) = (pose.orientation, pose.position);
    format!(
        "position {} {} {} orientation {} {} {} {}",
        p.x, p.y, p.z, o.x, o.y, o.z, o.w
    )
}

/// The projection pattern: `background` with a white cross through the
/// image centre.
fn projection_texel(extent: vk::Extent2D, background: [u8; 4], x: u32, y: u32) -> [u8; 4] {
    let on_line = |position: u32, length: u32| position.abs_diff(length / 2) < 4;
    if on_line(x, extent.width) || on_line(y, extent.height) {
        [255, 255, 255, 255]
    } else {
        background
    }
}

/// Quad A's pattern, which shows its orientation.
fn quad_a_texel(x: u32, y: u32) -> [u8; 4] {
    if y < QUAD_SIZE / 2 {
        [255, 255, 255, 255]
    } else if x < QUAD_SIZE / 2 {
        [255, 0, 0, 255]
    } else {
        [0, 255, 0, 255]
    }
}

/// Creates the session with `next` chained to the Vulkan binding.
///
/// # Safety
///
/// `next` must be null or a valid OpenXR structure chain that outlives the
/// call.
unsafe fn create_session(
    instance: &xr::Instance,
    system: xr::SystemId,
    gpu: &Gpu,
    next: *const c_void,
) -> Result<(
    xr::Session<xr::Vulkan>,
    xr::FrameWaiter,
    xr::FrameStream<xr::Vulkan>,
)> {
    let binding = xr::sys::GraphicsBindingVulkanKHR {
        ty: xr::sys::GraphicsBindingVulkanKHR::TYPE,
        next,
        instance: gpu.instance.handle().as_raw() as *const c_void,
        physical_device: gpu.physical_device.as_raw() as *const c_void,
        device: gpu.device.handle().as_raw() as *const c_void,
        queue_family_index: gpu.queue_family,
        queue_index: 0,
    };
    let info = xr::sys::SessionCreateInfo {
        ty: xr::sys::SessionCreateInfo::TYPE,
        next: (&raw const binding).cast(),
        create_flags: xr::sys::SessionCreateFlags::EMPTY,
        system_id: system,
    };
    let mut handle = xr::sys::Session::NULL;
    // SAFETY: the create info and its chain live until the call returns.
    let result = unsafe {
        (instance.fp().create_session)(instance.as_raw(), &raw const info, &raw mut handle)
    };
    if result.into_raw() < 0 {
        bail!("xrCreateSession failed: {result}");
    }
    // SAFETY: the session was just created on this instance with Vulkan.
    Ok(unsafe { xr::Session::from_raw(instance.clone(), handle, Box::new(())) })
}

/// A swapchain filled once with a fixed pattern.
struct Layer {
    swapchain: xr::Swapchain<xr::Vulkan>,
    images: Vec<vk::Image>,
    /// Whether each image has been filled.
    filled: Vec<bool>,
    extent: vk::Extent2D,
    staging: Staging,
}

impl Layer {
    fn new(
        session: &xr::Session<xr::Vulkan>,
        gpu: &Gpu,
        format: vk::Format,
        extent: vk::Extent2D,
        texel: impl Fn(u32, u32) -> [u8; 4],
    ) -> Result<Self> {
        let swapchain = session.create_swapchain(&xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT
                | xr::SwapchainUsageFlags::TRANSFER_DST,
            format: u32::try_from(format.as_raw()).context("format")?,
            sample_count: 1,
            width: extent.width,
            height: extent.height,
            face_count: 1,
            array_size: 1,
            mip_count: 1,
        })?;
        let images: Vec<_> = swapchain
            .enumerate_images()?
            .into_iter()
            .map(vk::Image::from_raw)
            .collect();
        let pixels: Vec<u8> = (0..extent.height)
            .flat_map(|y| (0..extent.width).map(move |x| (x, y)))
            .flat_map(|(x, y)| texel(x, y))
            .collect();
        let staging = Staging::new(gpu, &pixels)?;
        Ok(Self {
            swapchain,
            filled: vec![false; images.len()],
            images,
            extent,
            staging,
        })
    }

    fn acquire(&mut self, gpu: &Gpu) -> Result<()> {
        let index = self.swapchain.acquire_image()? as usize;
        self.swapchain.wait_image(xr::Duration::INFINITE)?;
        if !self.filled[index] {
            gpu.upload(&self.staging, self.images[index], self.extent)?;
            self.filled[index] = true;
        }
        self.swapchain.release_image()?;
        Ok(())
    }
}

/// A host-visible buffer holding a layer's pixels.
struct Staging {
    device: ash::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
}

impl Staging {
    fn new(gpu: &Gpu, pixels: &[u8]) -> Result<Self> {
        let size = pixels.len() as vk::DeviceSize;
        let device = gpu.device.clone();
        // SAFETY: the create info is valid for the call.
        let buffer = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )
        }?;
        // SAFETY: the buffer belongs to the device.
        let requirements = unsafe { device.get_buffer_memory_requirements(buffer) };
        // SAFETY: the physical device belongs to the instance.
        let memory_properties = unsafe {
            gpu.instance
                .get_physical_device_memory_properties(gpu.physical_device)
        };
        let wanted = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let type_index = (0..memory_properties.memory_type_count)
            .find(|&index| {
                requirements.memory_type_bits & (1 << index) != 0
                    && memory_properties.memory_types[index as usize]
                        .property_flags
                        .contains(wanted)
            })
            .context("no host-visible memory type")?;
        // SAFETY: the allocate info is valid, and the memory is bound and
        // mapped once, within its size.
        let memory = unsafe {
            let memory = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(type_index),
                None,
            )?;
            device.bind_buffer_memory(buffer, memory, 0)?;
            let mapped = device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty())?;
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), mapped.cast(), pixels.len());
            device.unmap_memory(memory);
            memory
        };
        Ok(Self {
            device,
            buffer,
            memory,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // SAFETY: the app waits for the device before it drops the layers.
        unsafe {
            self.device.destroy_buffer(self.buffer, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

/// The Vulkan instance and device the runtime asks for.
struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    device: ash::Device,
    queue_family: u32,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
}

impl Gpu {
    fn through_openxr(instance: &xr::Instance, system: xr::SystemId) -> Result<Self> {
        instance.graphics_requirements::<xr::Vulkan>(system)?;
        // SAFETY: loads the system Vulkan loader.
        let entry = unsafe { ash::Entry::load() }?;
        // SAFETY: both are `vkGetInstanceProcAddr` pointers with the same ABI.
        let get_instance_proc_addr = unsafe {
            std::mem::transmute::<
                vk::PFN_vkGetInstanceProcAddr,
                xr::sys::platform::VkGetInstanceProcAddr,
            >(entry.static_fn().get_instance_proc_addr)
        };
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_1);
        let instance_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        // SAFETY: the create info lives until the call returns.
        let raw_instance = unsafe {
            instance.create_vulkan_instance(
                system,
                get_instance_proc_addr,
                (&raw const instance_info).cast(),
            )
        }?
        .map_err(vk::Result::from_raw)?;
        // SAFETY: the runtime created the instance with this loader.
        let vk_instance = unsafe {
            ash::Instance::load(
                entry.static_fn(),
                vk::Instance::from_raw(raw_instance as u64),
            )
        };
        // SAFETY: the instance was created through this runtime.
        let raw_physical_device = unsafe { instance.vulkan_graphics_device(system, raw_instance) }?;
        let physical_device = vk::PhysicalDevice::from_raw(raw_physical_device as u64);
        // SAFETY: the physical device belongs to the instance.
        let families =
            unsafe { vk_instance.get_physical_device_queue_family_properties(physical_device) };
        let queue_family = families
            .iter()
            .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .context("no graphics queue")?;
        let queue_family = u32::try_from(queue_family)?;
        let priorities = [1.0];
        let queue_info = vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&priorities);
        let device_info =
            vk::DeviceCreateInfo::default().queue_create_infos(std::slice::from_ref(&queue_info));
        // SAFETY: the create info lives until the call returns.
        let raw_device = unsafe {
            instance.create_vulkan_device(
                system,
                get_instance_proc_addr,
                raw_physical_device,
                (&raw const device_info).cast(),
            )
        }?
        .map_err(vk::Result::from_raw)?;
        // SAFETY: the runtime created the device on this instance.
        let device = unsafe {
            ash::Device::load(
                vk_instance.fp_v1_0(),
                vk::Device::from_raw(raw_device as u64),
            )
        };
        // SAFETY: the device has one queue in this family, and the create
        // info is valid for the call.
        let (queue, command_pool) = unsafe {
            (
                device.get_device_queue(queue_family, 0),
                device.create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(queue_family),
                    None,
                )?,
            )
        };
        Ok(Self {
            _entry: entry,
            instance: vk_instance,
            physical_device,
            device,
            queue_family,
            queue,
            command_pool,
        })
    }

    /// Copies `staging` into `image` and leaves it in the layout OpenXR
    /// expects for a released colour image, waiting for the GPU.
    fn upload(&self, staging: &Staging, image: vk::Image, extent: vk::Extent2D) -> Result<()> {
        let range = vk::ImageSubresourceRange::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .level_count(1)
            .layer_count(1);
        let barrier = |from, to, src_access, dst_access| {
            vk::ImageMemoryBarrier::default()
                .src_access_mask(src_access)
                .dst_access_mask(dst_access)
                .old_layout(from)
                .new_layout(to)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(image)
                .subresource_range(range)
        };
        let device = &self.device;
        // SAFETY: every handle belongs to this device, the command buffer is
        // freed after the queue is idle, and the image is acquired.
        unsafe {
            let command_buffer = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.command_pool)
                    .command_buffer_count(1),
            )?[0];
            device.begin_command_buffer(command_buffer, &vk::CommandBufferBeginInfo::default())?;
            device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier(
                    vk::ImageLayout::UNDEFINED,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::AccessFlags::empty(),
                    vk::AccessFlags::TRANSFER_WRITE,
                )],
            );
            device.cmd_copy_buffer_to_image(
                command_buffer,
                staging.buffer,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::BufferImageCopy::default()
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_extent(vk::Extent3D {
                        width: extent.width,
                        height: extent.height,
                        depth: 1,
                    })],
            );
            device.cmd_pipeline_barrier(
                command_buffer,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier(
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::empty(),
                )],
            );
            device.end_command_buffer(command_buffer)?;
            device.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[command_buffer])],
                vk::Fence::null(),
            )?;
            device.queue_wait_idle(self.queue)?;
            device.free_command_buffers(self.command_pool, &[command_buffer]);
        }
        Ok(())
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: the session and every object made on the device are gone.
        unsafe {
            self.device.destroy_command_pool(self.command_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}
