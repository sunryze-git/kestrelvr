#pragma once

struct xrt_device;
struct xrt_tracking_origin;

namespace kestrel {

struct StreamConfig;

// Creates the head-mounted display that Monado exposes to apps, with the
// stream's eye size and refresh rate. Its head pose comes from the Rust core.
xrt_device *create_hmd(xrt_tracking_origin *origin, const StreamConfig &config);

} // namespace kestrel
