// Samples the decoded NV12 picture through its Y'CbCr conversion, undoing the foveation warp, and
// writes linear colour. Rebuild eye.frag.spv after editing; the command is in src/xr/renderer.rs.

#version 460

// The immutable sampler converts BT.709 full range Y'CbCr to gamma-encoded R'G'B'.
layout(set = 0, binding = 0) uniform sampler2D picture;

layout(push_constant) uniform PushConstants {
    // kestrel-foveation's ShaderWarp: for x and y, the band and falloff before the center and
    // after it, then the centers and scales.
    vec4 sides[2];
    vec2 center;
    vec2 scale;
    // Nonzero when the picture is warped.
    uint warp;
} pc;

layout(location = 0) in vec2 uv;
layout(location = 0) out vec4 color;

// The video carries gamma-encoded values (kestrel-encode's rgb_to_nv12.comp). The swapchain takes
// linear values, which an sRGB swapchain encodes again on write.
vec3 srgb_to_linear(vec3 srgb) {
    return mix(
        srgb / 12.92,
        pow((srgb + 0.055) / 1.055, vec3(2.4)),
        greaterThan(srgb, vec3(0.04045)));
}

// kestrel-foveation's Axis::encoded_of on one axis: where eye position `source` lies in the
// picture.
float warp(float source, float center, float scale, vec4 sides) {
    bool after = source >= center;
    vec2 side = after ? sides.zw : sides.xy;
    float distance = abs(source - center);
    float beyond = max(distance - side.x, 0.0);
    float encoded = distance <= side.x
        ? distance / scale
        : side.x / scale + beyond / (scale * (1.0 + side.y * beyond));
    return center + (after ? encoded : -encoded);
}

void main() {
    vec2 at = uv;
    if (pc.warp != 0) {
        at = vec2(
            warp(uv.x, pc.center.x, pc.scale.x, pc.sides[0]),
            warp(uv.y, pc.center.y, pc.scale.y, pc.sides[1]));
    }
    color = vec4(srgb_to_linear(texture(picture, at).rgb), 1.0);
}
