#include "controller.h"
#include "pose.h"

#include "os/os_time.h"
#include "util/u_device.h"
#include "xrt/xrt_device.h"

#include <array>
#include <cstdio>
#include <span>
#include <tuple>

namespace kestrel {
namespace {

struct Controller {
    xrt_device base;
    ControllerHand hand;
};

Controller &controller(xrt_device *xdev) { return *reinterpret_cast<Controller *>(xdev); }

// The Oculus Touch profile puts X, Y and the menu button on the left
// controller and A and B on the right one. Its right system button may be
// reserved for the runtime, so the right controller has no menu button.
constexpr std::array left_inputs = {
    XRT_INPUT_TOUCH_X_CLICK,          XRT_INPUT_TOUCH_X_TOUCH,
    XRT_INPUT_TOUCH_Y_CLICK,          XRT_INPUT_TOUCH_Y_TOUCH,
    XRT_INPUT_TOUCH_MENU_CLICK,       XRT_INPUT_TOUCH_SQUEEZE_VALUE,
    XRT_INPUT_TOUCH_TRIGGER_TOUCH,    XRT_INPUT_TOUCH_TRIGGER_VALUE,
    XRT_INPUT_TOUCH_THUMBSTICK_CLICK, XRT_INPUT_TOUCH_THUMBSTICK_TOUCH,
    XRT_INPUT_TOUCH_THUMBSTICK,       XRT_INPUT_TOUCH_THUMBREST_TOUCH,
    XRT_INPUT_TOUCH_GRIP_POSE,        XRT_INPUT_TOUCH_AIM_POSE,
    XRT_INPUT_HT_CONFORMING_LEFT,
};
constexpr std::array right_inputs = {
    XRT_INPUT_TOUCH_A_CLICK,          XRT_INPUT_TOUCH_A_TOUCH,
    XRT_INPUT_TOUCH_B_CLICK,          XRT_INPUT_TOUCH_B_TOUCH,
    XRT_INPUT_TOUCH_SQUEEZE_VALUE,    XRT_INPUT_TOUCH_TRIGGER_TOUCH,
    XRT_INPUT_TOUCH_TRIGGER_VALUE,    XRT_INPUT_TOUCH_THUMBSTICK_CLICK,
    XRT_INPUT_TOUCH_THUMBSTICK_TOUCH, XRT_INPUT_TOUCH_THUMBSTICK,
    XRT_INPUT_TOUCH_THUMBREST_TOUCH,  XRT_INPUT_TOUCH_GRIP_POSE,
    XRT_INPUT_TOUCH_AIM_POSE,         XRT_INPUT_HT_CONFORMING_RIGHT,
};

// Apps that suggest bindings only for the simple controller profile get the
// trigger as select. Monado takes the first pair whose input the device has.
std::array simple_inputs = std::to_array<xrt_binding_input_pair>({
    {XRT_INPUT_SIMPLE_SELECT_CLICK, XRT_INPUT_TOUCH_TRIGGER_VALUE},
    {XRT_INPUT_SIMPLE_MENU_CLICK, XRT_INPUT_TOUCH_MENU_CLICK},
    {XRT_INPUT_SIMPLE_GRIP_POSE, XRT_INPUT_TOUCH_GRIP_POSE},
    {XRT_INPUT_SIMPLE_AIM_POSE, XRT_INPUT_TOUCH_AIM_POSE},
});
std::array simple_outputs = std::to_array<xrt_binding_output_pair>({
    {XRT_OUTPUT_NAME_SIMPLE_VIBRATION, XRT_OUTPUT_NAME_TOUCH_HAPTIC},
});
std::array binding_profiles = std::to_array<xrt_binding_profile>({
    {
        .name = XRT_DEVICE_SIMPLE_CONTROLLER,
        .inputs = simple_inputs.data(),
        .input_count = simple_inputs.size(),
        .outputs = simple_outputs.data(),
        .output_count = simple_outputs.size(),
    },
});

xrt_result_t get_tracked_pose(xrt_device *xdev, xrt_input_name name, int64_t at_timestamp_ns,
                              xrt_space_relation *out_relation) {
    if (name != XRT_INPUT_TOUCH_GRIP_POSE && name != XRT_INPUT_TOUCH_AIM_POSE) {
        return XRT_ERROR_INPUT_UNSUPPORTED;
    }

    const ControllerPoses poses =
        predicted_controller_poses(controller(xdev).hand, at_timestamp_ns);
    unsigned flags = 0;
    auto set = [&flags](bool known, xrt_space_relation_flags bit) {
        if (known) {
            flags |= bit;
        }
    };
    set(poses.orientation_valid, XRT_SPACE_RELATION_ORIENTATION_VALID_BIT);
    set(poses.position_valid, XRT_SPACE_RELATION_POSITION_VALID_BIT);
    set(poses.orientation_tracked, XRT_SPACE_RELATION_ORIENTATION_TRACKED_BIT);
    set(poses.position_tracked, XRT_SPACE_RELATION_POSITION_TRACKED_BIT);
    *out_relation =
        to_xrt_relation(name == XRT_INPUT_TOUCH_GRIP_POSE ? poses.grip : poses.aim, flags);
    return XRT_SUCCESS;
}

// Monado's hand tracker places each joint relative to hand_pose, and hand_pose in the device's
// tracking space. The joints arrive in the grip's space, so hand_pose is the grip predicted for
// the requested time.
xrt_result_t get_hand_tracking(xrt_device *xdev, xrt_input_name name,
                               int64_t requested_timestamp_ns, xrt_hand_joint_set *out_value,
                               int64_t *out_timestamp_ns) {
    const ControllerHand hand = controller(xdev).hand;
    if (name != (hand == ControllerHand::Left ? XRT_INPUT_HT_CONFORMING_LEFT
                                              : XRT_INPUT_HT_CONFORMING_RIGHT)) {
        return XRT_ERROR_INPUT_UNSUPPORTED;
    }

    xrt_space_relation grip{};
    get_tracked_pose(xdev, XRT_INPUT_TOUCH_GRIP_POSE, requested_timestamp_ns, &grip);
    const HandJoints joints = hand_joints(hand);
    static_assert(std::tuple_size_v<decltype(joints.joints)> == XRT_HAND_JOINT_COUNT);
    constexpr unsigned placed =
        XRT_SPACE_RELATION_ORIENTATION_VALID_BIT | XRT_SPACE_RELATION_POSITION_VALID_BIT;
    constexpr unsigned known = placed | XRT_SPACE_RELATION_ORIENTATION_TRACKED_BIT |
                               XRT_SPACE_RELATION_POSITION_TRACKED_BIT;
    *out_value = {};
    for (size_t i = 0; i < joints.joints.size(); ++i) {
        xrt_hand_joint_value &value = out_value->values.hand_joint_set_default[i];
        value.relation.relation_flags =
            static_cast<xrt_space_relation_flags>(joints.active ? known : 0);
        value.relation.pose = to_xrt_pose(joints.joints[i].pose);
        value.radius = joints.joints[i].radius_m;
    }
    out_value->hand_pose = grip;
    out_value->is_active = joints.active && (grip.relation_flags & placed) == placed;
    *out_timestamp_ns = requested_timestamp_ns;
    return XRT_SUCCESS;
}

// Monado begins and ends hand tracking on the device in each hand's role as apps start and
// stop using it. The joints arrive either way, so there is nothing to start.
xrt_result_t begin_feature(xrt_device * /*xdev*/, xrt_device_feature_type /*type*/) {
    return XRT_SUCCESS;
}

xrt_result_t end_feature(xrt_device * /*xdev*/, xrt_device_feature_type /*type*/) {
    return XRT_SUCCESS;
}

xrt_result_t update_inputs(xrt_device *xdev) {
    const ControllerInput state = controller_input(controller(xdev).hand);
    const ControllerButtons &buttons = state.buttons;
    const int64_t timestamp = state.active ? state.timestamp_ns : os_monotonic_get_ns();
    for (xrt_input &input : std::span(xdev->inputs, xdev->input_count)) {
        input.timestamp = timestamp;
        // Poses say through their relation flags whether they are known, and
        // hands through their joint sets.
        input.active = state.active || input.name == XRT_INPUT_TOUCH_GRIP_POSE ||
                       input.name == XRT_INPUT_TOUCH_AIM_POSE ||
                       input.name == XRT_INPUT_HT_CONFORMING_LEFT ||
                       input.name == XRT_INPUT_HT_CONFORMING_RIGHT;
        switch (input.name) {
        case XRT_INPUT_TOUCH_X_CLICK:
        case XRT_INPUT_TOUCH_A_CLICK:
            input.value.boolean = buttons.primary_click;
            break;
        case XRT_INPUT_TOUCH_X_TOUCH:
        case XRT_INPUT_TOUCH_A_TOUCH:
            input.value.boolean = buttons.primary_touch;
            break;
        case XRT_INPUT_TOUCH_Y_CLICK:
        case XRT_INPUT_TOUCH_B_CLICK:
            input.value.boolean = buttons.secondary_click;
            break;
        case XRT_INPUT_TOUCH_Y_TOUCH:
        case XRT_INPUT_TOUCH_B_TOUCH:
            input.value.boolean = buttons.secondary_touch;
            break;
        case XRT_INPUT_TOUCH_MENU_CLICK:
            input.value.boolean = buttons.menu_click;
            break;
        case XRT_INPUT_TOUCH_SQUEEZE_VALUE:
            input.value.vec1.x = state.squeeze;
            break;
        case XRT_INPUT_TOUCH_TRIGGER_TOUCH:
            input.value.boolean = buttons.trigger_touch;
            break;
        case XRT_INPUT_TOUCH_TRIGGER_VALUE:
            input.value.vec1.x = state.trigger;
            break;
        case XRT_INPUT_TOUCH_THUMBSTICK_CLICK:
            input.value.boolean = buttons.thumbstick_click;
            break;
        case XRT_INPUT_TOUCH_THUMBSTICK_TOUCH:
            input.value.boolean = buttons.thumbstick_touch;
            break;
        case XRT_INPUT_TOUCH_THUMBSTICK:
            input.value.vec2 = {state.thumbstick[0], state.thumbstick[1]};
            break;
        case XRT_INPUT_TOUCH_THUMBREST_TOUCH:
            input.value.boolean = buttons.thumbrest_touch;
            break;
        default:
            break;
        }
    }
    return XRT_SUCCESS;
}

xrt_result_t set_output(xrt_device *xdev, xrt_output_name name, const xrt_output_value *value) {
    if (name != XRT_OUTPUT_NAME_TOUCH_HAPTIC || value->type != XRT_OUTPUT_VALUE_TYPE_VIBRATION) {
        return XRT_ERROR_OUTPUT_UNSUPPORTED;
    }
    const xrt_output_value_vibration &vibration = value->vibration;
    send_haptics(controller(xdev).hand, vibration.duration_ns, vibration.frequency,
                 vibration.amplitude);
    return XRT_SUCCESS;
}

void destroy(xrt_device *xdev) { u_device_free(xdev); }

} // namespace

xrt_device *create_controller(xrt_tracking_origin *origin, ControllerHand hand) {
    const bool left = hand == ControllerHand::Left;
    const std::span<const xrt_input_name> inputs =
        left ? std::span<const xrt_input_name>(left_inputs) : right_inputs;
    auto *c = U_DEVICE_ALLOCATE(Controller, U_DEVICE_ALLOC_NO_FLAGS, inputs.size(), 1);
    u_device_populate_function_pointers(&c->base, get_tracked_pose, destroy);
    c->hand = hand;
    xrt_device &xdev = c->base;
    xdev.update_inputs = update_inputs;
    xdev.set_output = set_output;
    xdev.get_hand_tracking = get_hand_tracking;
    xdev.begin_feature = begin_feature;
    xdev.end_feature = end_feature;

    xdev.name = XRT_DEVICE_TOUCH_CONTROLLER;
    xdev.device_type =
        left ? XRT_DEVICE_TYPE_LEFT_HAND_CONTROLLER : XRT_DEVICE_TYPE_RIGHT_HAND_CONTROLLER;
    xdev.tracking_origin = origin;
    xdev.supported.orientation_tracking = true;
    xdev.supported.position_tracking = true;
    xdev.supported.hand_tracking = true;
    xdev.binding_profiles = binding_profiles.data();
    xdev.binding_profile_count = binding_profiles.size();
    for (size_t i = 0; i < inputs.size(); ++i) {
        xdev.inputs[i].name = inputs[i];
    }
    xdev.outputs[0].name = XRT_OUTPUT_NAME_TOUCH_HAPTIC;
    const char *side = left ? "Left" : "Right";
    std::snprintf(xdev.str, XRT_DEVICE_NAME_LEN, "KestrelVR %s Controller", side);
    std::snprintf(xdev.serial, XRT_DEVICE_NAME_LEN, "KestrelVR %s Controller", side);

    return &xdev;
}

} // namespace kestrel
