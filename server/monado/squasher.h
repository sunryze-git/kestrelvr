#pragma once

#include "render/render_interface.h"
#include "xrt/xrt_defines.h"
#include "xrt/xrt_vulkan_includes.h"

#include <array>
#include <cstdint>
#include <memory>
#include <optional>

struct comp_layer;
struct vk_bundle;
struct xrt_device;

namespace kestrel {

// The view one eye of a composited frame is rendered for.
struct EyeView {
    // In Monado's tracking space, where the layers' poses are.
    xrt_pose world_pose;
    // Relative to the head, for layers in view space.
    xrt_pose eye_pose;
    xrt_fov fov;
};

// Composites a frame's layers into one R8G8B8A8 image per eye with Monado's
// compute layer squasher (comp_render_cs_layers), the renderer of its own
// compositor. The images hold sRGB-encoded values.
class LayerSquasher {
  public:
    // Returns null if the Vulkan resources cannot be created.
    static std::unique_ptr<LayerSquasher> create(vk_bundle &vk, xrt_device &head,
                                                 VkExtent2D eye_extent);
    ~LayerSquasher();
    LayerSquasher(const LayerSquasher &) = delete;
    LayerSquasher &operator=(const LayerSquasher &) = delete;

    // Records the composition of `layers` and submits it to the main queue
    // without waiting for it. Work submitted to the main queue afterwards
    // finds the images in SHADER_READ_ONLY_OPTIMAL once it waits for earlier
    // writes. The layers' images must stay unmodified until `wait` returns.
    bool squash(const comp_layer *layers, uint32_t layer_count,
                const std::array<EyeView, 2> &views);

    // Waits until the GPU has finished the last squash. When `measure_gpu` is
    // true, reads back the GPU timestamp query and returns its duration.
    std::optional<uint64_t> wait(bool measure_gpu = false);

    VkImage image(uint32_t eye) const { return images_.color[eye].image; }

  private:
    explicit LayerSquasher(vk_bundle &vk) : vk_(vk) {}

    vk_bundle &vk_;
    render_shaders shaders_{};
    render_resources resources_{};
    render_compute compute_{};
    render_scratch_images images_{};
    VkFence fence_ = VK_NULL_HANDLE;
    bool resources_ready_ = false;
    bool compute_ready_ = false;
    bool pending_ = false;
};

} // namespace kestrel
