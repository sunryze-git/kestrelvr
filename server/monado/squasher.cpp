#include "squasher.h"

#include "util/comp_layer_accum.h"
#include "util/comp_render.h"
#include "util/u_logging.h"
#include "vk/vk_cmd.h"
#include "vk/vk_helpers.h"

#include <cstdint>

namespace kestrel {

std::unique_ptr<LayerSquasher> LayerSquasher::create(vk_bundle &vk, xrt_device &head,
                                                     VkExtent2D eye_extent) {
    std::unique_ptr<LayerSquasher> squasher(new LayerSquasher(vk));
    LayerSquasher &s = *squasher;
    if (!render_shaders_load(&s.shaders_, &vk)) {
        return nullptr;
    }
    s.resources_ready_ = render_resources_init(&s.resources_, &s.shaders_, &vk, &head);
    if (!s.resources_ready_) {
        return nullptr;
    }
    s.compute_ready_ = render_compute_init(&s.compute_, &s.resources_);
    if (!s.compute_ready_ || !render_scratch_images_ensure(&s.resources_, &s.images_, eye_extent)) {
        return nullptr;
    }
    VkFenceCreateInfo fence_info{};
    fence_info.sType = VK_STRUCTURE_TYPE_FENCE_CREATE_INFO;
    VkResult ret = vk.vkCreateFence(vk.device, &fence_info, nullptr, &s.fence_);
    if (ret != VK_SUCCESS) {
        U_LOG_E("vkCreateFence: %s", vk_result_string(ret));
        return nullptr;
    }
    return squasher;
}

LayerSquasher::~LayerSquasher() {
    wait();
    if (fence_ != VK_NULL_HANDLE) {
        vk_.vkDestroyFence(vk_.device, fence_, nullptr);
    }
    if (resources_ready_) {
        render_scratch_images_fini(&resources_, &images_);
    }
    if (compute_ready_) {
        render_compute_fini(&compute_);
    }
    render_resources_fini(&resources_);
    render_shaders_fini(&shaders_, &vk_);
}

bool LayerSquasher::squash(const comp_layer *layers, uint32_t layer_count,
                           const std::array<EyeView, 2> &views) {
    // The command buffer, descriptor sets and uniform buffers are reused.
    wait();

    comp_render_dispatch_data data;
    comp_render_initial_init(&data, false, true);
    for (uint32_t eye = 0; eye < views.size(); ++eye) {
        const EyeView &view = views[eye];
        const render_viewport_data viewport{
            .x = 0, .y = 0, .w = images_.extent.width, .h = images_.extent.height};
        comp_render_cs_add_squash_view(&data, &view.world_pose, &view.world_pose, &view.eye_pose,
                                       &view.fov, images_.color[eye].image,
                                       images_.color[eye].unorm_view, &viewport);
    }

    if (!render_compute_begin(&compute_)) {
        return false;
    }
    comp_render_cs_layers(&compute_, layers, layer_count, &data,
                          VK_IMAGE_LAYOUT_SHADER_READ_ONLY_OPTIMAL);
    if (!render_compute_end(&compute_)) {
        return false;
    }

    VkResult ret = vk_.vkResetFences(vk_.device, 1, &fence_);
    if (ret != VK_SUCCESS) {
        U_LOG_E("vkResetFences: %s", vk_result_string(ret));
        return false;
    }
    VkSubmitInfo submit{};
    submit.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO;
    submit.commandBufferCount = 1;
    submit.pCommandBuffers = &resources_.cmd;
    ret = vk_cmd_submit_locked(&vk_, vk_.main_queue, 1, &submit, fence_);
    if (ret != VK_SUCCESS) {
        U_LOG_E("vk_cmd_submit_locked: %s", vk_result_string(ret));
        return false;
    }
    pending_ = true;
    return true;
}

std::optional<uint64_t> LayerSquasher::wait(bool measure_gpu) {
    if (!pending_) {
        return std::nullopt;
    }
    pending_ = false;
    VkResult ret = vk_.vkWaitForFences(vk_.device, 1, &fence_, VK_TRUE, UINT64_MAX);
    if (ret != VK_SUCCESS) {
        U_LOG_E("vkWaitForFences: %s", vk_result_string(ret));
        return std::nullopt;
    }
    if (!measure_gpu) {
        return std::nullopt;
    }
    uint64_t duration_ns = 0;
    if (!render_resources_get_duration(&resources_, &duration_ns)) {
        return std::nullopt;
    }
    return duration_ns;
}

} // namespace kestrel
