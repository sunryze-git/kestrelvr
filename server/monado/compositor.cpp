#include "compositor.h"
#include "squasher.h"

#include "kestrel-session-bridge/lib.h"
#include "rust/cxx.h"

#include "math/m_api.h"
#include "multi/comp_multi_interface.h"
#include "multi/comp_multi_private.h"
#include "os/os_time.h"
#include "util/comp_base.h"
#include "util/comp_swapchain.h"
#include "util/comp_vulkan.h"
#include "util/u_debug.h"
#include "util/u_handles.h"
#include "util/u_logging.h"
#include "util/u_pacing.h"
#include "util/u_time.h"
#include "vk/vk_helpers.h"
#include "xrt/xrt_device.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <type_traits>
#include <vector>

namespace kestrel {
namespace {

DEBUG_GET_ONCE_LOG_OPTION(compositor_log, "XRT_COMPOSITOR_LOG", U_LOGGING_INFO)

// Time spent compositing, summarized every 5 s at debug level: on the CPU
// recording and submitting, and on the GPU.
struct SquashTimes {
    int64_t window_start_ns;
    uint32_t frames;
    int64_t cpu_total_ns;
    int64_t cpu_max_ns;
    uint64_t gpu_total_ns;
    uint64_t gpu_max_ns;
};

void record_squash_time(SquashTimes &times, int64_t cpu_ns, uint64_t gpu_ns) {
    const int64_t now_ns = os_monotonic_get_ns();
    if (times.frames == 0) {
        times.window_start_ns = now_ns;
    }
    ++times.frames;
    times.cpu_total_ns += cpu_ns;
    times.cpu_max_ns = std::max(times.cpu_max_ns, cpu_ns);
    times.gpu_total_ns += gpu_ns;
    times.gpu_max_ns = std::max(times.gpu_max_ns, gpu_ns);
    if (now_ns - times.window_start_ns < 5 * int64_t{U_TIME_1S_IN_NS}) {
        return;
    }
    U_LOG_IFL_D(debug_get_log_option_compositor_log(),
                "Composited %u frames in %.1f s: CPU time mean %.3f ms, max %.3f ms; GPU time "
                "mean %.3f ms, max %.3f ms",
                times.frames, time_ns_to_s(now_ns - times.window_start_ns),
                time_ns_to_ms_f(times.cpu_total_ns / times.frames),
                time_ns_to_ms_f(times.cpu_max_ns),
                time_ns_to_ms_f(static_cast<int64_t>(times.gpu_total_ns / times.frames)),
                time_ns_to_ms_f(static_cast<int64_t>(times.gpu_max_ns)));
    times = {};
}

struct Compositor {
    struct comp_base base;
    StreamConfig config;
    xrt_view_config view_config;
    xrt_system_compositor_info sys_info;
    xrt_device *head;
    // comp_multi's system compositor, which delivers events to apps. Its
    // thread calls predict_frame before this is set.
    std::atomic<xrt_system_compositor *> system;
    // The headset's display rate as the last prediction gave it. Apps read
    // it from their IPC threads.
    std::atomic<uint32_t> refresh_millihertz;
    // Owned. A std::unique_ptr would make the struct non-standard-layout,
    // which compositor() needs.
    LayerSquasher *squasher;
    SquashTimes squash_times;
    // Monado's queue mutexes and the swapchain command pool exist.
    bool vulkan_ready;
    bool warned_views;
    bool warned_squash;
    bool warned_submit;
};

static_assert(std::is_standard_layout_v<Compositor>);

Compositor &compositor(xrt_compositor *xc) { return *reinterpret_cast<Compositor *>(xc); }

void warn_once(bool &warned, const char *message) {
    if (!warned) {
        U_LOG_W("%s", message);
        warned = true;
    }
}

// Keeps apps from writing swapchain images while the GPU reads them for this
// frame: xrWaitSwapchainImage blocks until every use is released.
class ImageUses {
  public:
    explicit ImageUses(const comp_layer_accum &layers) {
        for (uint32_t i = 0; i < layers.layer_count; ++i) {
            add_layer(layers.layers[i]);
        }
    }
    explicit ImageUses(const comp_layer &layer) { add_layer(layer); }
    ~ImageUses() {
        for (size_t i = 0; i < inline_count_; ++i) {
            xrt_swapchain_dec_image_use(inline_uses_[i].swapchain, inline_uses_[i].index);
        }
        for (const ImageUse &use : overflow_) {
            xrt_swapchain_dec_image_use(use.swapchain, use.index);
        }
    }
    ImageUses(const ImageUses &) = delete;
    ImageUses &operator=(const ImageUses &) = delete;

  private:
    struct ImageUse {
        xrt_swapchain *swapchain;
        uint32_t index;
    };

    // Covers the 2-eye projection fast path, depth projection, and typical
    // overlay stacks without heap allocation.
    static constexpr size_t inline_capacity = 16;

    void add(xrt_swapchain *xsc, uint32_t index) {
        xrt_swapchain_inc_image_use(xsc, index);
        if (inline_count_ < inline_capacity) {
            inline_uses_[inline_count_++] = {.swapchain = xsc, .index = index};
        } else {
            overflow_.push_back({.swapchain = xsc, .index = index});
        }
    }

    void add_layer(const comp_layer &layer) {
        const xrt_layer_data &data = layer.data;
        switch (data.type) {
        case XRT_LAYER_PROJECTION:
            for (uint32_t eye = 0; eye < 2; ++eye) {
                add(layer.sc_array[eye], data.proj.v[eye].sub.image_index);
            }
            break;
        case XRT_LAYER_PROJECTION_DEPTH:
            for (uint32_t eye = 0; eye < 2; ++eye) {
                add(layer.sc_array[eye], data.depth.v[eye].sub.image_index);
                add(layer.sc_array[XRT_MAX_VIEWS + eye], data.depth.d[eye].sub.image_index);
            }
            break;
        case XRT_LAYER_QUAD:
            add(layer.sc_array[0], data.quad.sub.image_index);
            break;
        case XRT_LAYER_CYLINDER:
            add(layer.sc_array[0], data.cylinder.sub.image_index);
            break;
        case XRT_LAYER_EQUIRECT2:
            add(layer.sc_array[0], data.equirect2.sub.image_index);
            break;
        // Monado's squasher does not draw the other types, and apps cannot
        // submit them: their OpenXR extensions are not built.
        default:
            break;
        }
    }

    std::array<ImageUse, inline_capacity> inline_uses_;
    size_t inline_count_ = 0;
    std::vector<ImageUse> overflow_;
};

const comp_layer *first_projection_layer(const comp_layer_accum &layers) {
    const auto *end = layers.layers + layers.layer_count;
    const auto *found = std::find_if(layers.layers, end, [](const comp_layer &layer) {
        return layer.data.type == XRT_LAYER_PROJECTION ||
               layer.data.type == XRT_LAYER_PROJECTION_DEPTH;
    });
    return found == end ? nullptr : found;
}

const xrt_layer_projection_view_data *projection_views(const comp_layer &layer) {
    return layer.data.type == XRT_LAYER_PROJECTION ? layer.data.proj.v : layer.data.depth.v;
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

// The frame's projection layer if the encoder can read it in place: it is the
// only layer of an opaque frame, needs none of the squasher's colour or flip
// handling, and each view fills a swapchain image of the stream's eye size.
// Monado's compositor takes the same shortcut and also ignores the layer's
// alpha. An alpha-blended frame goes through the squasher, which writes the
// alpha of layers with BLEND_TEXTURE_SOURCE_ALPHA and 1 for others.
const comp_layer *in_place_layer(const Compositor &c, const comp_layer_accum &layers) {
    if (layers.layer_count != 1 || layers.data.env_blend_mode != XRT_BLEND_MODE_OPAQUE) {
        return nullptr;
    }
    const comp_layer &layer = layers.layers[0];
    const xrt_layer_data &data = layer.data;
    const xrt_layer_chroma_key_data *chroma_key = nullptr;
    if (data.type == XRT_LAYER_PROJECTION) {
        chroma_key = &data.proj.chroma_key;
    } else if (data.type == XRT_LAYER_PROJECTION_DEPTH) {
        chroma_key = &data.depth.chroma_key;
    } else {
        return nullptr;
    }
    if (data.flip_y || (data.flags & XRT_LAYER_COMPOSITION_COLOR_BIAS_SCALE) != 0 ||
        chroma_key->curve > 0.0F) {
        return nullptr;
    }
    const xrt_layer_projection_view_data *views = projection_views(layer);
    for (uint32_t eye = 0; eye < 2; ++eye) {
        if (!fits_stream(c, *comp_swapchain(layer.sc_array[eye]), views[eye].sub)) {
            return nullptr;
        }
    }
    return &layer;
}

Pose bridge_pose(const xrt_pose &pose) {
    return {.orientation = {pose.orientation.x, pose.orientation.y, pose.orientation.z,
                            pose.orientation.w},
            .position = {pose.position.x, pose.position.y, pose.position.z}};
}

Fov bridge_fov(const xrt_fov &fov) {
    return {.angle_left = fov.angle_left,
            .angle_right = fov.angle_right,
            .angle_up = fov.angle_up,
            .angle_down = fov.angle_down};
}

EyeImage swapchain_eye_image(const struct comp_swapchain &sc,
                             const xrt_layer_projection_view_data &view) {
    const xrt_swapchain_create_info &info = sc.vkic.info;
    return EyeImage{
        .image = reinterpret_cast<uint64_t>(sc.vkic.images[view.sub.image_index].handle),
        .format = static_cast<int32_t>(info.format),
        .width = info.width,
        .height = info.height,
        .array_layer = view.sub.array_index,
        // Apps release swapchain images in this layout (comp_vk_client.c), and
        // Monado's own compositor samples them without a layout transition.
        .layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
        .pose = bridge_pose(view.pose),
        .fov = bridge_fov(view.fov),
    };
}

void submit(Compositor &c, const Frame &frame) {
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

void stream_in_place(Compositor &c, const comp_layer &layer, int64_t display_time_ns) {
    const xrt_layer_projection_view_data *views = projection_views(layer);
    Frame frame{.eyes = {}, .display_time_ns = display_time_ns, .alpha_blend = false};
    for (uint32_t eye = 0; eye < 2; ++eye) {
        frame.eyes[eye] = swapchain_eye_image(*comp_swapchain(layer.sc_array[eye]), views[eye]);
    }
    const ImageUses uses(layer);
    submit(c, frame);
}

// The views the head device predicts for the display time, as Monado's
// compositor renders them.
std::optional<std::array<EyeView, 2>> predicted_views(xrt_device &head, int64_t display_time_ns) {
    // The HMD places the eyes at the headset's IPD and ignores this relation.
    const xrt_vec3 eye_relation{};
    xrt_space_relation head_relation{};
    std::array<xrt_fov, XRT_MAX_VIEWS> fovs{};
    std::array<xrt_pose, XRT_MAX_VIEWS> eye_poses{};
    if (xrt_device_get_view_poses(&head, &eye_relation, display_time_ns, XRT_VIEW_TYPE_STEREO, 2,
                                  &head_relation, fovs.data(), eye_poses.data()) != XRT_SUCCESS) {
        return std::nullopt;
    }
    std::array<EyeView, 2> views{};
    for (uint32_t eye = 0; eye < 2; ++eye) {
        math_pose_transform(&head_relation.pose, &eye_poses[eye], &views[eye].world_pose);
        views[eye].eye_pose = eye_poses[eye];
        views[eye].fov = fovs[eye];
    }
    return views;
}

// With a projection layer the frame is rendered for the app's views, so that
// the squasher samples it without reprojecting it. Without one, for the
// predicted views.
std::optional<std::array<EyeView, 2>> eye_views(const Compositor &c,
                                                const comp_layer_accum &layers) {
    std::optional<std::array<EyeView, 2>> views =
        predicted_views(*c.head, layers.data.display_time_ns);
    const comp_layer *projection = first_projection_layer(layers);
    if (views && projection != nullptr) {
        const xrt_layer_projection_view_data *app_views = projection_views(*projection);
        for (uint32_t eye = 0; eye < 2; ++eye) {
            (*views)[eye].world_pose = app_views[eye].pose;
            (*views)[eye].fov = app_views[eye].fov;
        }
    }
    return views;
}

void stream_composited(Compositor &c, const comp_layer_accum &layers) {
    const std::optional<std::array<EyeView, 2>> views = eye_views(c, layers);
    if (!views) {
        warn_once(c.warned_views, "The head device has no view poses; frames are not streamed.");
        return;
    }
    const ImageUses uses(layers);
    const bool log_times = debug_get_log_option_compositor_log() <= U_LOGGING_DEBUG;
    const int64_t squash_start_ns = log_times ? os_monotonic_get_ns() : 0;
    if (!c.squasher->squash(layers.layers, layers.layer_count, *views)) {
        warn_once(c.warned_squash, "Cannot composite the frame's layers; frames that need "
                                   "compositing are not streamed.");
        return;
    }
    const int64_t squash_cpu_ns = log_times ? os_monotonic_get_ns() - squash_start_ns : 0;
    Frame frame{.eyes = {},
                .display_time_ns = layers.data.display_time_ns,
                .alpha_blend = layers.data.env_blend_mode == XRT_BLEND_MODE_ALPHA_BLEND};
    for (uint32_t eye = 0; eye < 2; ++eye) {
        frame.eyes[eye] = EyeImage{
            .image = reinterpret_cast<uint64_t>(c.squasher->image(eye)),
            // The squasher writes sRGB-encoded values through a UNORM view,
            // which the encoder passes through unchanged.
            .format = VK_FORMAT_R8G8B8A8_UNORM,
            .width = c.config.eye_width,
            .height = c.config.eye_height,
            .array_layer = 0,
            .layout = VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL,
            .pose = bridge_pose((*views)[eye].world_pose),
            .fov = bridge_fov((*views)[eye].fov),
        };
    }
    submit(c, frame);
    // Returns at once when the encoders have read the images: their reads
    // wait for all earlier work on the queue.
    const std::optional<uint64_t> gpu_ns = c.squasher->wait(log_times);
    if (log_times && gpu_ns) {
        record_squash_time(c.squash_times, squash_cpu_ns, *gpu_ns);
    }
}

void stream_frame(Compositor &c) {
    const comp_layer_accum &layers = c.base.layer_accum;
    if (const comp_layer *layer = in_place_layer(c, layers)) {
        stream_in_place(c, *layer, layers.data.display_time_ns);
    } else {
        stream_composited(c, layers);
    }
}

xrt_result_t compositor_begin_session(xrt_compositor * /*xc*/,
                                      const xrt_begin_session_info * /*info*/) {
    return XRT_SUCCESS;
}

xrt_result_t compositor_end_session(xrt_compositor * /*xc*/) { return XRT_SUCCESS; }

float to_hz(uint32_t millihertz) { return static_cast<float>(millihertz) / 1000.0F; }

// Sends every app XrEventDataDisplayRefreshRateChangedFB.
void notify_refresh_rate_change(Compositor &c, uint32_t from_millihertz, uint32_t to_millihertz) {
    xrt_system_compositor *system = c.system.load();
    if (system == nullptr) {
        return;
    }
    struct multi_system_compositor *msc = multi_system_compositor(system);
    os_mutex_lock(&msc->list_and_timing_lock);
    for (struct multi_compositor *client : msc->clients) {
        if (client != nullptr) {
            xrt_syscomp_notify_display_refresh_changed(
                system, &client->base.base, to_hz(from_millihertz), to_hz(to_millihertz));
        }
    }
    os_mutex_unlock(&msc->list_and_timing_lock);
}

xrt_result_t compositor_predict_frame(xrt_compositor *xc, int64_t *out_frame_id,
                                      int64_t *out_wake_time_ns, int64_t *out_predicted_gpu_time_ns,
                                      int64_t *out_predicted_display_time_ns,
                                      int64_t *out_predicted_display_period_ns) {
    Compositor &c = compositor(xc);
    const FramePrediction prediction = predict_frame(os_monotonic_get_ns());
    const uint32_t previous = c.refresh_millihertz.load(std::memory_order_relaxed);
    if (previous != prediction.refresh_millihertz) {
        c.refresh_millihertz.store(prediction.refresh_millihertz, std::memory_order_relaxed);
        notify_refresh_rate_change(c, previous, prediction.refresh_millihertz);
    }
    *out_frame_id = prediction.frame_id;
    *out_wake_time_ns = prediction.wake_up_time_ns;
    *out_predicted_gpu_time_ns = 0;
    *out_predicted_display_time_ns = prediction.display_time_ns;
    *out_predicted_display_period_ns = prediction.display_period_ns;
    return XRT_SUCCESS;
}

xrt_result_t compositor_mark_frame(xrt_compositor * /*xc*/, int64_t /*frame_id*/,
                                   xrt_compositor_frame_point /*point*/, int64_t /*when_ns*/) {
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

    stream_frame(c);

    comp_swapchain_shared_garbage_collect(&c.base.cscs);
    return XRT_SUCCESS;
}

void compositor_destroy(xrt_compositor *xc) {
    Compositor *c = &compositor(xc);
    vk_bundle *vk = &c->base.vk;
    delete c->squasher;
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
    delete c;
}

xrt_result_t compositor_get_display_refresh_rate(xrt_compositor *xc,
                                                 float *out_display_refresh_rate_hz) {
    *out_display_refresh_rate_hz =
        to_hz(compositor(xc).refresh_millihertz.load(std::memory_order_relaxed));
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
    const VulkanDevice device = vulkan_device();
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
    c->head = head;
    c->refresh_millihertz = config.refresh_millihertz;
    comp_base_init(&c->base);

    bool ready = false;
    try {
        ready = init_vulkan(*c);
    } catch (const rust::Error &error) {
        U_LOG_E("Cannot set up Vulkan for streaming: %s", error.what());
    }
    if (ready) {
        c->squasher = LayerSquasher::create(c->base.vk, *head,
                                            VkExtent2D{config.eye_width, config.eye_height})
                          .release();
        if (c->squasher == nullptr) {
            U_LOG_E("Cannot set up Monado's layer squasher for compositing frames.");
        }
    }
    if (c->squasher == nullptr) {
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
    xret = comp_multi_create_system_compositor(&c->base.base, upaf, compositor_get_view_config,
                                               &c->sys_info, false, out_xsysc);
    if (xret == XRT_SUCCESS) {
        c->system = *out_xsysc;
    }
    return xret;
}

} // namespace kestrel
