#pragma once

#include "kestrel-session-bridge/lib.h"

struct xrt_device;
struct xrt_tracking_origin;

namespace kestrel {

// Creates a generic tracker for one SlimeVR tracker role. Its pose comes from the Rust core's
// SlimeVR client.
xrt_device *create_tracker(xrt_tracking_origin *origin, TrackerRole role);

} // namespace kestrel
