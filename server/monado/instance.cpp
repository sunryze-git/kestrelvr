#include "compositor.h"
#include "controller.h"
#include "hmd.h"
#include "tracker.h"

#include "kestrel-session-bridge/lib.h"
#include "rust/cxx.h"

#include "b_app_policy.h"
#include "b_system.h"
#include "b_system_devices.h"
#include "os/os_time.h"
#include "target_builder_helpers.h"
#include "util/u_logging.h"
#include "xrt/xrt_instance.h"
#include "xrt/xrt_space.h"
#include "xrt/xrt_system.h"

#include <cstdio>

namespace {

struct Instance {
    xrt_instance base;
    kestrel::StreamConfig config;
    kestrel::HeadsetIdentity headset;
    kestrel::HeadsetViews views;
};

// Apps see the headset's own name and vendor id through xrGetSystemProperties, without the
// "Monado: " prefix b_system_fill_properties adds.
void fill_system_properties(b_system &bsys, const xrt_device &head,
                            const kestrel::HeadsetIdentity &headset) {
    b_system_fill_properties(&bsys, head.str);
    xrt_system_properties &properties = bsys.base.properties;
    if (!headset.name.empty()) {
        std::snprintf(properties.name, XRT_MAX_SYSTEM_NAME_SIZE, "%.*s",
                      static_cast<int>(headset.name.size()), headset.name.data());
    }
    if (headset.has_vendor_id) {
        properties.vendor_id = headset.vendor_id;
    }
}

Instance &instance(xrt_instance *xinst) { return *reinterpret_cast<Instance *>(xinst); }

xrt_result_t is_system_available(xrt_instance * /*xinst*/, bool *out_available) {
    *out_available = true;
    return XRT_SUCCESS;
}

xrt_result_t create_system(xrt_instance *xinst, xrt_system **out_xsys,
                           xrt_system_devices **out_xsysd, xrt_space_overseer **out_xso,
                           xrt_system_compositor **out_xsysc) {
    struct b_system *bsys = b_system_create();
    struct b_system_devices_static *bsysds = b_system_devices_static_allocate();
    xrt_system_devices *xsysd = &bsysds->base.base;
    xrt_space_overseer *xso = nullptr;
    auto fail = [&](xrt_result_t xret) {
        xrt_space_overseer_destroy(&xso);
        xrt_system_devices_destroy(&xsysd);
        b_system_destroy(&bsys);
        return xret;
    };

    // The origin is zero-allocated, which is not a valid pose.
    xrt_tracking_origin &origin = bsysds->base.origin;
    origin.type = XRT_TRACKING_TYPE_OTHER;
    origin.initial_offset = XRT_POSE_IDENTITY;
    std::snprintf(origin.name, XRT_TRACKING_NAME_LEN, "KestrelVR");
    const Instance &inst = instance(xinst);
    const kestrel::StreamConfig &config = inst.config;
    xrt_device *head = kestrel::create_hmd(&origin, config, inst.headset, inst.views);
    if (head == nullptr) {
        return fail(XRT_ERROR_DEVICE_CREATION_FAILED);
    }
    xsysd->static_xdevs[xsysd->static_xdev_count++] = head;
    xsysd->static_roles.head = head;
    xrt_device *left = kestrel::create_controller(&origin, kestrel::ControllerHand::Left);
    xrt_device *right = kestrel::create_controller(&origin, kestrel::ControllerHand::Right);
    xsysd->static_xdevs[xsysd->static_xdev_count++] = left;
    xsysd->static_xdevs[xsysd->static_xdev_count++] = right;
    // Whether the headset sends finger curls is known only once it connects, so the controllers
    // always offer hand tracking and report a hand inactive while its curls are not current.
    xsysd->static_roles.hand_tracking.conforming.left = left;
    xsysd->static_roles.hand_tracking.conforming.right = right;
    // Monado lists its devices to apps once, so every tracker SlimeVR may give a pose for has a
    // device from the start. The space overseer attaches the devices in static_xdevs.
    for (const kestrel::TrackerRole role : kestrel::tracker_roles()) {
        if (xsysd->static_xdev_count == XRT_SYSTEM_MAX_DEVICES) {
            U_LOG_E("Monado takes at most %d devices; leaving out the remaining SlimeVR trackers",
                    XRT_SYSTEM_MAX_DEVICES);
            break;
        }
        xsysd->static_xdevs[xsysd->static_xdev_count++] = kestrel::create_tracker(&origin, role);
    }
    xrt_result_t xret = b_system_devices_static_finalize(bsysds, left, right, nullptr);
    if (xret != XRT_SUCCESS) {
        return fail(xret);
    }

    // LOCAL is an offset from the stage-origin root, and the head pose is relative to the same
    // root. The offset must equal the Rust core's STANDING_EYE_HEIGHT_M so that LOCAL sits at
    // the head and the heights do not add up.
    const xrt_pose stage_to_local = {.orientation = XRT_QUAT_IDENTITY, .position = {0, 1.6F, 0}};
    t_builder_create_space_overseer_legacy(&bsys->broadcast, head, nullptr, left, right, nullptr,
                                           xsysd->static_xdevs, xsysd->static_xdev_count, false,
                                           &stage_to_local, true, &xso);

    // Callers that only want devices pass no compositor out-parameter.
    if (out_xsysc != nullptr) {
        fill_system_properties(*bsys, *head, inst.headset);
        xrt_system_compositor *xsysc = nullptr;
        xret = kestrel::create_system_compositor(head, config, &xsysc);
        if (xret != XRT_SUCCESS) {
            return fail(xret);
        }
        b_system_set_system_compositor(bsys, xsysc);
        *out_xsysc = xsysc;
    }

    *out_xsys = &bsys->base;
    *out_xsysd = xsysd;
    *out_xso = xso;
    return XRT_SUCCESS;
}

xrt_result_t get_prober(xrt_instance * /*xinst*/, xrt_prober **out_xp) {
    *out_xp = nullptr;
    return XRT_ERROR_PROBER_NOT_SUPPORTED;
}

xrt_result_t create_app_instance(xrt_instance * /*xinst*/, xrt_app_instance **out_xainst) {
    struct b_app_instance *bainst = b_app_instance_create();
    if (bainst == nullptr) {
        return XRT_ERROR_ALLOCATION;
    }
    *out_xainst = &bainst->base;
    return XRT_SUCCESS;
}

void destroy(xrt_instance *xinst) {
    // The system compositor ends the session when it is destroyed; this
    // covers a session without one.
    kestrel::end_session();
    delete &instance(xinst);
}

} // namespace

// Monado's IPC server calls this once at startup; it is the extension point
// for out-of-tree runtimes.
extern "C" xrt_result_t xrt_instance_create(xrt_instance_info * /*ii*/, xrt_instance **out_xinst) {
    auto *inst = new Instance{};
    try {
        inst->config = kestrel::start_session();
        inst->headset = kestrel::headset_identity();
        inst->views = kestrel::headset_views();
    } catch (const rust::Error &error) {
        U_LOG_E("Cannot start the session: %s", error.what());
        delete inst;
        return XRT_ERROR_STREAMING_START_FAILED;
    }

    xrt_instance *xinst = &inst->base;
    xinst->is_system_available = is_system_available;
    xinst->create_system = create_system;
    xinst->get_prober = get_prober;
    xinst->create_app_instance = create_app_instance;
    xinst->destroy = destroy;
    xinst->startup_timestamp = os_monotonic_get_ns();
    *out_xinst = xinst;
    return XRT_SUCCESS;
}
