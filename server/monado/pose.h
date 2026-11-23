#pragma once

#include "kestrel-session-bridge/lib.h"

#include "xrt/xrt_defines.h"

namespace kestrel {

inline xrt_pose to_xrt_pose(const Pose &pose) {
    const auto &[qx, qy, qz, qw] = pose.orientation;
    const auto &[px, py, pz] = pose.position;
    return {.orientation = {qx, qy, qz, qw}, .position = {px, py, pz}};
}

} // namespace kestrel
