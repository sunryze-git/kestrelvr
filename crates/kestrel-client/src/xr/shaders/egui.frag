// Multiplies the vertex colour by the texture, as egui expects, in gamma-encoded values. Writes
// linear colour premultiplied by alpha, like eye.frag writes linear colour, so the panel blends with
// the room or the stream as its colours say. Rebuild egui.frag.spv after editing; the command is in
// src/xr/panel/painter.rs.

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
    vec3 straight = gamma.a > 0.0 ? gamma.rgb / gamma.a : vec3(0.0);
    color = vec4(srgb_to_linear(straight) * gamma.a, gamma.a);
}
