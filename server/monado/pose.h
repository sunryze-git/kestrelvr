#pragma once

#include "kestrel-session-bridge/lib.h"

#include "xrt/xrt_defines.h"

namespace kestrel {

inline xrt_pose to_xrt_pose(const Pose &pose) {
    const auto &[qx, qy, qz, qw] = pose.orientation;
    const auto &[px, py, pz] = pose.position;
    return {.orientation = {qx, qy, qz, qw}, .position = {px, py, pz}};
}

// The relation for `motion`. `pose_flags` say which parts of the pose are known; the velocity
// bits follow what the headset reported.
inline xrt_space_relation to_xrt_relation(const Motion &motion, unsigned pose_flags) {
    const auto &[lx, ly, lz] = motion.linear_velocity;
    const auto &[ax, ay, az] = motion.angular_velocity;
    unsigned flags = pose_flags;
    if (motion.linear_velocity_valid) {
        flags |= XRT_SPACE_RELATION_LINEAR_VELOCITY_VALID_BIT;
    }
    if (motion.angular_velocity_valid) {
        flags |= XRT_SPACE_RELATION_ANGULAR_VELOCITY_VALID_BIT;
    }
    return {
        .relation_flags = static_cast<xrt_space_relation_flags>(flags),
        .pose = to_xrt_pose(motion.pose),
        .linear_velocity = {lx, ly, lz},
        .angular_velocity = {ax, ay, az},
    };
}

} // namespace kestrel
