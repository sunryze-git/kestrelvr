#include "hmd.h"
#include "pose.h"

#include "kestrel-session-bridge/lib.h"

#include "util/u_device.h"
#include "util/u_distortion_mesh.h"
#include "util/u_time.h"
#include "xrt/xrt_device.h"

#include <cstdio>
#include <numbers>

namespace kestrel {
namespace {

constexpr float display_width_m = 0.13F;
constexpr float display_height_m = 0.07F;
constexpr float fov_rad = 100.0F * std::numbers::pi_v<float> / 180.0F;

xrt_result_t get_tracked_pose(xrt_device * /*xdev*/, xrt_input_name name, int64_t at_timestamp_ns,
                              xrt_space_relation *out_relation) {
    if (name != XRT_INPUT_GENERIC_HEAD_POSE) {
        return XRT_ERROR_INPUT_UNSUPPORTED;
    }

    // Without a headset the head holds its last pose, valid but not tracked.
    unsigned flags =
        XRT_SPACE_RELATION_ORIENTATION_VALID_BIT | XRT_SPACE_RELATION_POSITION_VALID_BIT;
    if (is_head_tracked()) {
        flags |=
            XRT_SPACE_RELATION_ORIENTATION_TRACKED_BIT | XRT_SPACE_RELATION_POSITION_TRACKED_BIT;
    }
    *out_relation = to_xrt_relation(predicted_head_motion(at_timestamp_ns), flags);
    return XRT_SUCCESS;
}

void destroy(xrt_device *xdev) { u_device_free(xdev); }

} // namespace

xrt_device *create_hmd(xrt_tracking_origin *origin, const StreamConfig &config,
                       const HeadsetIdentity &headset) {
    xrt_device *hmd = U_DEVICE_ALLOCATE(xrt_device, U_DEVICE_ALLOC_HMD, 1, 0);
    u_device_populate_function_pointers(hmd, get_tracked_pose, destroy);
    hmd->get_view_poses = u_device_get_view_poses;
    hmd->get_visibility_mask = u_device_get_visibility_mask;

    hmd->name = XRT_DEVICE_GENERIC_HMD;
    hmd->device_type = XRT_DEVICE_TYPE_HMD;
    hmd->tracking_origin = origin;
    hmd->supported.orientation_tracking = true;
    hmd->supported.position_tracking = true;
    hmd->inputs[0].name = XRT_INPUT_GENERIC_HEAD_POSE;
    if (headset.name.empty()) {
        std::snprintf(hmd->str, XRT_DEVICE_NAME_LEN, "KestrelVR HMD");
    } else {
        std::snprintf(hmd->str, XRT_DEVICE_NAME_LEN, "%.*s", static_cast<int>(headset.name.size()),
                      headset.name.data());
    }
    std::snprintf(hmd->serial, XRT_DEVICE_NAME_LEN, "KestrelVR HMD");

    u_device_simple_info info{};
    info.display.w_pixels = 2 * config.eye_width;
    info.display.h_pixels = config.eye_height;
    info.display.w_meters = display_width_m;
    info.display.h_meters = display_height_m;
    info.lens_horizontal_separation_meters = display_width_m / 2;
    info.lens_vertical_position_meters = display_height_m / 2;
    info.fov[0] = fov_rad;
    info.fov[1] = fov_rad;
    if (!u_device_setup_split_side_by_side(hmd, &info)) {
        destroy(hmd);
        return nullptr;
    }
    u_distortion_mesh_set_none(hmd);
    if (config.alpha_blend) {
        hmd->hmd->blend_modes[0] = XRT_BLEND_MODE_OPAQUE;
        hmd->hmd->blend_modes[1] = XRT_BLEND_MODE_ALPHA_BLEND;
        hmd->hmd->blend_mode_count = 2;
    }
    hmd->hmd->screens[0].nominal_frame_interval_ns =
        U_TIME_1S_IN_NS * uint64_t{1000} / config.refresh_millihertz;

    return hmd;
}

} // namespace kestrel
