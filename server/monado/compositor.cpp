#include "compositor.h"

#include "kestrel-session-bridge/lib.h"
#include "rust/cxx.h"

#include "multi/comp_multi_interface.h"
#include "os/os_time.h"
#include "util/comp_base.h"
#include "util/comp_swapchain.h"
#include "util/comp_vulkan.h"
#include "util/u_handles.h"
#include "util/u_logging.h"
#include "util/u_pacing.h"
#include "util/u_time.h"
#include "vk/vk_helpers.h"
#include "xrt/xrt_device.h"

#include <algorithm>
#include <cstdint>

namespace kestrel {
namespace {

struct Compositor {
    struct comp_base base;
    StreamConfig config;
    u_pacing_compositor *upc;
    xrt_view_config view_config;
    xrt_system_compositor_info sys_info;
    // Monado's queue mutexes and the swapchain command pool exist.
    bool vulkan_ready;
    bool warned_layers;
    bool warned_image;
    bool warned_submit;
};

Compositor &compositor(xrt_compositor *xc) { return *reinterpret_cast<Compositor *>(xc); }

int64_t frame_interval_ns(const StreamConfig &config) {
    return U_TIME_1S_IN_NS * int64_t{1000} / config.refresh_millihertz;
}

void warn_once(bool &warned, const char *message) {
    if (!warned) {
        U_LOG_W("%s", message);
        warned = true;
    }
}

// Keeps an app from writing a swapchain image while the encoder reads it:
// xrWaitSwapchainImage blocks until every use is released.
class ImageUse {
  public:
    ImageUse(xrt_swapchain *xsc, uint32_t index) : xsc_(xsc), index_(index) {
        xrt_swapchain_inc_image_use(xsc_, index_);
    }
    ~ImageUse() { xrt_swapchain_dec_image_use(xsc_, index_); }
    ImageUse(const ImageUse &) = delete;
    ImageUse &operator=(const ImageUse &) = delete;

  private:
    xrt_swapchain *xsc_;
    uint32_t index_;
};

const comp_layer *first_projection_layer(const comp_layer_accum &layers) {
    const auto *end = layers.layers + layers.layer_count;
    const auto *found = std::find_if(layers.layers, end, [](const comp_layer &layer) {
        return layer.data.type == XRT_LAYER_PROJECTION ||
               layer.data.type == XRT_LAYER_PROJECTION_DEPTH;
    });
    return found == end ? nullptr : found;
}

// The encoder reads whole images of the stream's eye size.
bool fits_stream(const Compositor &c, const struct comp_swapchain &sc, const xrt_sub_image &sub) {
    const xrt_swapchain_create_info &info = sc.vkic.info;
    const auto width = static_cast<int>(c.config.eye_width);
    const auto height = static_cast<int>(c.config.eye_height);
    return info.width == c.config.eye_width && info.height == c.config.eye_height &&
           sub.rect.offset.w == 0 && sub.rect.offset.h == 0 && sub.rect.extent.w == width &&
           sub.rect.extent.h == height;
}

EyeImage eye_image(const struct comp_swapchain &sc, const xrt_layer_projection_view_data &view) {
    const xrt_swapchain_create_info &info = sc.vkic.info;
    const xrt_pose &pose = view.pose;
    const xrt_fov &fov = view.fov;
    return EyeImage{
        .image = reinterpret_cast<uint64_t>(sc.vkic.images[view.sub.image_index].handle),
        .format = static_cast<int32_t>(info.format),
        .width = info.width,
        .height = info.height,
        .array_layer = view.sub.array_index,
        // Apps release swapchain images in this layout (comp_vk_client.c), and
        // Monado's own compositor samples them without a layout transition.
        .layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        .pose = {.orientation = {pose.orientation.x, pose.orientation.y, pose.orientation.z,
                                 pose.orientation.w},
                 .position = {pose.position.x, pose.position.y, pose.position.z}},
        .fov = {.angle_left = fov.angle_left,
                .angle_right = fov.angle_right,
                .angle_up = fov.angle_up,
                .angle_down = fov.angle_down},
    };
}

// Streams the first projection layer and drops every other layer.
void stream_frame(Compositor &c) {
    const comp_layer_accum &layers = c.base.layer_accum;
    if (layers.layer_count == 0) {
        return;
    }
    const comp_layer *layer = first_projection_layer(layers);
    if (layer == nullptr || layers.layer_count > 1) {
        warn_once(c.warned_layers, "Only a single projection layer is streamed; other layers in "
                                   "this frame are dropped.");
    }
    if (layer == nullptr) {
        return;
    }
    const xrt_layer_projection_view_data *views =
        layer->data.type == XRT_LAYER_PROJECTION ? layer->data.proj.v : layer->data.depth.v;
    Frame frame{.eyes = {}, .display_time_ns = layers.data.display_time_ns};
    for (uint32_t eye = 0; eye < 2; ++eye) {
        const struct comp_swapchain &sc = *comp_swapchain(layer->sc_array[eye]);
        if (!fits_stream(c, sc, views[eye].sub)) {
            warn_once(c.warned_image, "Projection views that do not fill a swapchain image of the "
                                      "stream's eye size are not streamed.");
            return;
        }
        frame.eyes[eye] = eye_image(sc, views[eye]);
    }
    const ImageUse left(layer->sc_array[0], views[0].sub.image_index);
    const ImageUse right(layer->sc_array[1], views[1].sub.image_index);
    try {
        // Returns once the GPU has read both images.
        submit_frame(frame);
    } catch (const rust::Error &error) {
        if (!c.warned_submit) {
            U_LOG_E("Cannot stream frames: %s", error.what());
            c.warned_submit = true;
        }
    }
}

xrt_result_t compositor_begin_session(xrt_compositor * /*xc*/,
                                      const xrt_begin_session_info * /*info*/) {
    return XRT_SUCCESS;
}

xrt_result_t compositor_end_session(xrt_compositor * /*xc*/) { return XRT_SUCCESS; }

xrt_result_t compositor_predict_frame(xrt_compositor *xc, int64_t *out_frame_id,
                                      int64_t *out_wake_time_ns, int64_t *out_predicted_gpu_time_ns,
                                      int64_t *out_predicted_display_time_ns,
                                      int64_t *out_predicted_display_period_ns) {
    Compositor &c = compositor(xc);
    int64_t desired_present_time_ns = 0;
    int64_t present_slop_ns = 0;
    int64_t min_display_period_ns = 0;
    u_pc_predict(c.upc, os_monotonic_get_ns(), out_frame_id, out_wake_time_ns,
                 &desired_present_time_ns, &present_slop_ns, out_predicted_display_time_ns,
                 out_predicted_display_period_ns, &min_display_period_ns);
    *out_predicted_gpu_time_ns = 0;
    return XRT_SUCCESS;
}

xrt_result_t compositor_mark_frame(xrt_compositor *xc, int64_t frame_id,
                                   xrt_compositor_frame_point point, int64_t when_ns) {
    if (point == XRT_COMPOSITOR_FRAME_POINT_WOKE) {
        u_pc_mark_point(compositor(xc).upc, U_TIMING_POINT_WAKE_UP, frame_id, when_ns);
    }
    return XRT_SUCCESS;
}

xrt_result_t compositor_begin_frame(xrt_compositor * /*xc*/, int64_t /*frame_id*/) {
    return XRT_SUCCESS;
}

xrt_result_t compositor_discard_frame(xrt_compositor * /*xc*/, int64_t /*frame_id*/) {
    return XRT_SUCCESS;
}

xrt_result_t compositor_layer_commit(xrt_compositor *xc, xrt_graphics_sync_handle_t sync_handle) {
    Compositor &c = compositor(xc);
    // comp_multi's waiter thread has already waited for the app's GPU work and
    // passes no sync handle.
    u_graphics_sync_unref(&sync_handle);

    const int64_t frame_id = c.base.layer_accum.data.frame_id;
    u_pc_mark_point(c.upc, U_TIMING_POINT_BEGIN, frame_id, os_monotonic_get_ns());
    u_pc_mark_point(c.upc, U_TIMING_POINT_SUBMIT_BEGIN, frame_id, os_monotonic_get_ns());
    stream_frame(c);
    u_pc_mark_point(c.upc, U_TIMING_POINT_SUBMIT_END, frame_id, os_monotonic_get_ns());

    comp_swapchain_shared_garbage_collect(&c.base.cscs);
    return XRT_SUCCESS;
}

void compositor_destroy(xrt_compositor *xc) {
    Compositor *c = &compositor(xc);
    vk_bundle *vk = &c->base.vk;
    if (c->vulkan_ready) {
        comp_swapchain_shared_garbage_collect(&c->base.cscs);
        comp_swapchain_shared_destroy(&c->base.cscs, vk);
    }
    // Stops the encoders, which take Monado's queue mutex, and destroys the
    // device.
    end_session();
    if (c->vulkan_ready) {
        vk_deinit_mutex(vk);
    }
    comp_base_fini(&c->base);
    u_pc_destroy(&c->upc);
    delete c;
}

xrt_result_t compositor_get_display_refresh_rate(xrt_compositor *xc,
                                                 float *out_display_refresh_rate_hz) {
    *out_display_refresh_rate_hz = compositor(xc).sys_info.refresh_rates_hz[0];
    return XRT_SUCCESS;
}

xrt_result_t compositor_request_display_refresh_rate(xrt_compositor * /*xc*/,
                                                     float /*display_refresh_rate_hz*/) {
    return XRT_SUCCESS;
}

xrt_result_t compositor_get_view_config(xrt_compositor_native *xcn, xrt_view_type view_type,
                                        xrt_view_config *out_view_config) {
    const Compositor &c = compositor(&xcn->base);
    if (view_type != c.view_config.view_type) {
        return XRT_ERROR_UNSUPPORTED_VIEW_TYPE;
    }
    *out_view_config = c.view_config;
    return XRT_SUCCESS;
}

bool init_vulkan(Compositor &c) {
    vk_bundle *vk = &c.base.vk;
    const VulkanDevice device = create_vulkan_device();
    VkResult ret = vk_init_from_given(
        vk, reinterpret_cast<PFN_vkGetInstanceProcAddr>(device.get_instance_proc_addr),
        reinterpret_cast<VkInstance>(device.instance),
        reinterpret_cast<VkPhysicalDevice>(device.physical_device),
        reinterpret_cast<VkDevice>(device.device), device.main_queue_family, 0,
        device.external_fence_fd, device.external_semaphore_fd, true, true, false,
        u_log_get_global_level());
    if (ret != VK_SUCCESS) {
        U_LOG_E("vk_init_from_given: %s", vk_result_string(ret));
        return false;
    }
    // vk_init_from_given leaves the version at zero, which makes Monado take
    // Vulkan 1.0 code paths.
    vk->version = device.api_version;
    if (vk_init_mutex(vk) != VK_SUCCESS) {
        return false;
    }
    if (comp_swapchain_shared_init(&c.base.cscs, vk) != XRT_SUCCESS) {
        vk_deinit_mutex(vk);
        return false;
    }
    c.vulkan_ready = true;
    start_encoders(&vk->main_queue->mutex.mutex);

    std::copy(device.device_uuid.begin(), device.device_uuid.end(),
              c.sys_info.client_vk_deviceUUID.data);
    std::copy(device.device_uuid.begin(), device.device_uuid.end(),
              c.sys_info.compositor_vk_deviceUUID.data);
    return true;
}

// Apps may only create swapchains in formats the encoder reads, and depth
// formats, which are not streamed.
void init_formats(Compositor &c) {
    comp_vulkan_formats formats{};
    comp_vulkan_formats_check(&c.base.vk, &formats);
    formats.has_R16G16B16A16_UNORM = false;
    formats.has_R16G16B16A16_SFLOAT = false;
    formats.has_R16G16B16_UNORM = false;
    formats.has_R16G16B16_SFLOAT = false;
    formats.has_R8G8B8_SRGB = false;
    formats.has_R8G8B8_UNORM = false;
    formats.has_B8G8R8_UNORM = false;
    formats.has_R5G6B5_UNORM_PACK16 = false;
    formats.has_R32_SFLOAT = false;
    comp_vulkan_formats_copy_to_info(&formats, &c.base.base.base.info);
}

void init_sys_info(Compositor &c, const xrt_device &head) {
    for (uint32_t i = 0; i < head.hmd->view_count; ++i) {
        xrt_view_config_properties &view = c.view_config.views[i];
        view.recommended.width_pixels = c.config.eye_width;
        view.recommended.height_pixels = c.config.eye_height;
        view.recommended.sample_count = 1;
        view.max.width_pixels = c.config.eye_width;
        view.max.height_pixels = c.config.eye_height;
        view.max.sample_count = 1;
    }
    c.view_config.view_type = XRT_VIEW_TYPE_STEREO;
    c.view_config.view_count = head.hmd->view_count;

    xrt_system_compositor_info &info = c.sys_info;
    info.max_layers = XRT_MAX_LAYERS;
    info.view_types[0] = XRT_VIEW_TYPE_STEREO;
    info.view_type_count = 1;
    std::copy_n(head.hmd->blend_modes, head.hmd->blend_mode_count, info.supported_blend_modes);
    info.supported_blend_mode_count = static_cast<uint8_t>(head.hmd->blend_mode_count);
    info.refresh_rates_hz[0] = static_cast<float>(c.config.refresh_millihertz) / 1000.0F;
    info.refresh_rate_count = 1;
}

} // namespace

xrt_result_t create_system_compositor(xrt_device *head, const StreamConfig &config,
                                      xrt_system_compositor **out_xsysc) {
    auto *c = new Compositor{};
    xrt_compositor &iface = c->base.base.base;
    iface.begin_session = compositor_begin_session;
    iface.end_session = compositor_end_session;
    iface.predict_frame = compositor_predict_frame;
    iface.mark_frame = compositor_mark_frame;
    iface.begin_frame = compositor_begin_frame;
    iface.discard_frame = compositor_discard_frame;
    iface.layer_commit = compositor_layer_commit;
    iface.destroy = compositor_destroy;
    iface.get_display_refresh_rate = compositor_get_display_refresh_rate;
    iface.request_display_refresh_rate = compositor_request_display_refresh_rate;
    c->config = config;
    comp_base_init(&c->base);

    bool ready = false;
    try {
        ready = u_pc_fake_create(frame_interval_ns(config), os_monotonic_get_ns(), &c->upc) ==
                    XRT_SUCCESS &&
                init_vulkan(*c);
    } catch (const rust::Error &error) {
        U_LOG_E("Cannot set up Vulkan for streaming: %s", error.what());
    }
    if (!ready) {
        compositor_destroy(&iface);
        return XRT_ERROR_VULKAN;
    }
    init_formats(*c);
    init_sys_info(*c, *head);

    u_pacing_app_factory *upaf = nullptr;
    xrt_result_t xret = u_pa_factory_create(&upaf);
    if (xret != XRT_SUCCESS) {
        compositor_destroy(&iface);
        return xret;
    }
    return comp_multi_create_system_compositor(&c->base.base, upaf, compositor_get_view_config,
                                               &c->sys_info, false, out_xsysc);
}

} // namespace kestrel
