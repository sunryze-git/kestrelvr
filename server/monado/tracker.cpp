#include "tracker.h"
#include "pose.h"

#include "os/os_time.h"
#include "util/u_device.h"
#include "xrt/xrt_device.h"

#include <cstdio>

namespace kestrel {
namespace {

struct Tracker {
    xrt_device base;
    TrackerRole role;
};

Tracker &tracker(xrt_device *xdev) { return *reinterpret_cast<Tracker *>(xdev); }

// Monado's space overseer reads *out_relation whatever this returns, so every path writes it.
xrt_result_t get_tracked_pose(xrt_device *xdev, xrt_input_name name, int64_t /*at_timestamp_ns*/,
                              xrt_space_relation *out_relation) {
    if (name != XRT_INPUT_GENERIC_TRACKER_POSE) {
        *out_relation = XRT_SPACE_RELATION_ZERO;
        return XRT_ERROR_INPUT_UNSUPPORTED;
    }

    // SlimeVR sends only its latest pose, without velocities, so the pose is not predicted.
    const TrackerPose pose = tracker_pose(tracker(xdev).role);
    const unsigned flags = pose.valid ? XRT_SPACE_RELATION_ORIENTATION_VALID_BIT |
                                            XRT_SPACE_RELATION_POSITION_VALID_BIT |
                                            XRT_SPACE_RELATION_ORIENTATION_TRACKED_BIT |
                                            XRT_SPACE_RELATION_POSITION_TRACKED_BIT
                                      : 0U;
    *out_relation = {
        .relation_flags = static_cast<xrt_space_relation_flags>(flags),
        .pose = to_xrt_pose(pose.pose),
        .linear_velocity = XRT_VEC3_ZERO,
        .angular_velocity = XRT_VEC3_ZERO,
    };
    return XRT_SUCCESS;
}

xrt_result_t update_inputs(xrt_device *xdev) {
    xrt_input &input = xdev->inputs[0];
    input.timestamp = os_monotonic_get_ns();
    // The pose says through its relation flags whether it is known.
    input.active = true;
    return XRT_SUCCESS;
}

void destroy(xrt_device *xdev) { u_device_free(xdev); }

} // namespace

xrt_device *create_tracker(xrt_tracking_origin *origin, TrackerRole role) {
    auto *t = U_DEVICE_ALLOCATE(Tracker, U_DEVICE_ALLOC_NO_FLAGS, 1, 0);
    u_device_populate_function_pointers(&t->base, get_tracked_pose, destroy);
    t->role = role;
    xrt_device &xdev = t->base;
    xdev.update_inputs = update_inputs;

    xdev.name = XRT_DEVICE_VIVE_TRACKER;
    xdev.device_type = XRT_DEVICE_TYPE_GENERIC_TRACKER;
    xdev.tracking_origin = origin;
    xdev.supported.orientation_tracking = true;
    xdev.supported.position_tracking = true;
    xdev.inputs[0].name = XRT_INPUT_GENERIC_TRACKER_POSE;
    // xrizer makes an OpenVR tracker only of a device whose name contains "tracker", and OpenVR
    // apps tell trackers apart by serial.
    const rust::String name = tracker_name(role);
    std::snprintf(xdev.str, XRT_DEVICE_NAME_LEN, "%.*s", static_cast<int>(name.size()),
                  name.data());
    std::snprintf(xdev.serial, XRT_DEVICE_NAME_LEN, "%.*s", static_cast<int>(name.size()),
                  name.data());

    return &xdev;
}

} // namespace kestrel
