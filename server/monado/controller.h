#pragma once

#include "kestrel-session-bridge/lib.h"

struct xrt_device;
struct xrt_tracking_origin;

namespace kestrel {

// Creates an Oculus Touch controller for one hand. Its poses and buttons come
// from the Rust core, and its haptics go to it.
xrt_device *create_controller(xrt_tracking_origin *origin, ControllerHand hand);

} // namespace kestrel
