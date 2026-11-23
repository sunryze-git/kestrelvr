// Samples the decoded NV12 picture through its Y'CbCr conversion and writes linear colour. Rebuild
// eye.frag.spv after editing; the command is in src/xr/renderer.rs.

#version 460

// The immutable sampler converts BT.709 full range Y'CbCr to gamma-encoded R'G'B'.
layout(set = 0, binding = 0) uniform sampler2D picture;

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

void main() {
    color = vec4(srgb_to_linear(texture(picture, uv).rgb), 1.0);
}
