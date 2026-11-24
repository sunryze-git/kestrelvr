// Multiplies the vertex colour by the texture, as egui expects, in gamma-encoded values, then writes
// linear colour like eye.frag. Rebuild egui.frag.spv after editing; the command is in
// src/xr/lobby/painter.rs.

#version 460

layout(set = 0, binding = 0) uniform sampler2D image;

layout(location = 0) in vec2 uv;
layout(location = 1) in vec4 color_in;
layout(location = 0) out vec4 color;

vec3 srgb_to_linear(vec3 srgb) {
    return mix(
        srgb / 12.92,
        pow((srgb + 0.055) / 1.055, vec3(2.4)),
        greaterThan(srgb, vec3(0.04045)));
}

void main() {
    vec4 gamma = color_in * texture(image, uv);
    color = vec4(srgb_to_linear(gamma.rgb), gamma.a);
}
