#include "hmd.h"

#include "kestrel-session-bridge/lib.h"

#include "b_app_policy.h"
#include "b_system.h"
#include "b_system_devices.h"
#include "null/null_interfaces.h"
#include "os/os_time.h"
#include "target_builder_helpers.h"
#include "util/u_misc.h"
#include "xrt/xrt_instance.h"
#include "xrt/xrt_space.h"
#include "xrt/xrt_system.h"

#include <cstdio>
#include <cstdlib>

namespace {

xrt_result_t is_system_available(xrt_instance * /*xinst*/, bool *out_available) {
    *out_available = true;
    return XRT_SUCCESS;
}

xrt_result_t create_system(xrt_instance * /*xinst*/, xrt_system **out_xsys,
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
    xrt_device *head = kestrel::create_hmd(&origin);
    if (head == nullptr) {
        return fail(XRT_ERROR_DEVICE_CREATION_FAILED);
    }
    xsysd->static_xdevs[xsysd->static_xdev_count++] = head;
    xsysd->static_roles.head = head;
    xrt_result_t xret = b_system_devices_static_finalize(bsysds, nullptr, nullptr, nullptr);
    if (xret != XRT_SUCCESS) {
        return fail(xret);
    }

    // LOCAL is an offset from the stage-origin root, and the head pose is relative to the same
    // root. The offset must equal the Rust core's STANDING_EYE_HEIGHT_M so that LOCAL sits at
    // the head and the heights do not add up.
    const xrt_pose stage_to_local = {.orientation = XRT_QUAT_IDENTITY, .position = {0, 1.6F, 0}};
    t_builder_create_space_overseer_legacy(&bsys->broadcast, head, nullptr, nullptr, nullptr,
                                           nullptr, xsysd->static_xdevs, xsysd->static_xdev_count,
                                           false, &stage_to_local, true, &xso);

    // Callers that only want devices pass no compositor out-parameter.
    if (out_xsysc != nullptr) {
        b_system_fill_properties(bsys, head->str);
        xrt_system_compositor *xsysc = nullptr;
        xret = null_compositor_create_system(head, &xsysc);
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

void destroy(xrt_instance *xinst) { std::free(xinst); }

} // namespace

// Monado's IPC server calls this once at startup; it is the extension point
// for out-of-tree runtimes.
extern "C" xrt_result_t xrt_instance_create(xrt_instance_info * /*ii*/, xrt_instance **out_xinst) {
    kestrel::start_session();

    auto *xinst = U_TYPED_CALLOC(xrt_instance);
    if (xinst == nullptr) {
        return XRT_ERROR_ALLOCATION;
    }
    xinst->is_system_available = is_system_available;
    xinst->create_system = create_system;
    xinst->get_prober = get_prober;
    xinst->create_app_instance = create_app_instance;
    xinst->destroy = destroy;
    xinst->startup_timestamp = os_monotonic_get_ns();
    *out_xinst = xinst;
    return XRT_SUCCESS;
}
