#pragma once

struct xrt_device;
struct xrt_tracking_origin;

namespace kestrel {

// Creates the head-mounted display that Monado exposes to apps. Its head pose
// comes from the Rust core.
xrt_device *create_hmd(xrt_tracking_origin *origin);

} // namespace kestrel
