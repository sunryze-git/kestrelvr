#pragma once

#include "xrt/xrt_results.h"

struct xrt_device;
struct xrt_system_compositor;

namespace kestrel {

struct StreamConfig;

// Creates the system compositor: Monado's multi-client compositor on top of a
// native compositor that paces frames to the headset's display as the Rust
// core predicts and hands each committed frame to it for encoding.
xrt_result_t create_system_compositor(xrt_device *head, const StreamConfig &config,
                                      xrt_system_compositor **out_xsysc);

} // namespace kestrel
