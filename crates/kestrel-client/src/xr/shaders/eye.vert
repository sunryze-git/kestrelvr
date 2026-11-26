// Covers the viewport with one triangle and passes the picture coordinates on. Rebuild eye.vert.spv
// after editing; the command is in src/xr/renderer.rs.

#version 460

// The share of the image the picture covers from its top left. A decoder's buffer can be larger
// than its picture.
layout(push_constant) uniform Crop {
    vec2 uv_scale;
};

layout(location = 0) out vec2 uv;

void main() {
    vec2 corner = vec2((gl_VertexIndex << 1) & 2, gl_VertexIndex & 2);
    uv = corner * uv_scale;
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}
