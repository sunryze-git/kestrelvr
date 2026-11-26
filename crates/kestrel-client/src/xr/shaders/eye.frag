// Samples the decoded NV12 picture through its Y'CbCr conversion, undoing the foveation warp, and
// writes linear colour. While the lobby calibrates foveation, it also tints the warp's
// full-resolution band and marks its center with a dot. Rebuild eye.frag.spv after editing; the command is in src/xr/renderer.rs.

#version 460

// The immutable sampler converts BT.709 full range Y'CbCr to gamma-encoded R'G'B'.
layout(set = 0, binding = 0) uniform sampler2D picture;

layout(push_constant) uniform PushConstants {
    // kestrel-foveation's ShaderWarp: for x and y, the band and falloff before the center and
    // after it, then the centers and scales.
    vec4 sides[2];
    vec2 center;
    vec2 scale;
    // Bit 0: the picture is warped. Bit 1: show the band.
    uint flags;
} pc;

const uint WARPED = 1u;
const uint SHOW_BAND = 2u;

// The band's tint, linear, and how much of it covers the picture.
const vec3 TINT = vec3(0.0, 0.62, 0.36);
const float TINT_SHARE = 0.3;
// The dot's radius and its dark ring's outer radius, in swapchain pixels.
const float DOT_RADIUS = 7.0;
const float RING_RADIUS = 10.0;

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

// The picture's colour with the band tinted and a dot at its center.
vec3 show_band(vec3 shown) {
    vec2 low = pc.center - vec2(pc.sides[0].x, pc.sides[1].x);
    vec2 high = pc.center + vec2(pc.sides[0].z, pc.sides[1].z);
    if (all(greaterThanEqual(uv, low)) && all(lessThanEqual(uv, high))) {
        shown = mix(shown, TINT, TINT_SHARE);
    }
    float distance = length((uv - pc.center) / fwidth(uv));
    if (distance <= DOT_RADIUS) {
        return vec3(1.0);
    }
    if (distance <= RING_RADIUS) {
        return vec3(0.0);
    }
    return shown;
}

void main() {
    vec2 at = uv;
    if ((pc.flags & WARPED) != 0u) {
        at = vec2(
            warp(uv.x, pc.center.x, pc.scale.x, pc.sides[0]),
            warp(uv.y, pc.center.y, pc.scale.y, pc.sides[1]));
    }
    vec3 shown = srgb_to_linear(texture(picture, at).rgb);
    if ((pc.flags & SHOW_BAND) != 0u) {
        shown = show_band(shown);
    }
    color = vec4(shown, 1.0);
}
