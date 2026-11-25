// Places egui's vertices, given in points with the origin at the top left, on the target. Rebuild
// egui.vert.spv after editing; the command is in src/xr/panel/painter.rs.

#version 460

layout(push_constant) uniform Screen {
    vec2 size_in_points;
} screen;

layout(location = 0) in vec2 position;
layout(location = 1) in vec2 uv_in;
// Gamma-encoded and premultiplied, read from R8G8B8A8_UNORM.
layout(location = 2) in vec4 color_in;

layout(location = 0) out vec2 uv;
layout(location = 1) out vec4 color;

void main() {
    uv = uv_in;
    color = color_in;
    gl_Position = vec4(2.0 * position / screen.size_in_points - 1.0, 0.0, 1.0);
}
