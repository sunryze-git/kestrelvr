// Covers the viewport with one triangle and passes the picture coordinates on. Rebuild eye.vert.spv
// after editing; the command is in src/xr/renderer.rs.

#version 460

layout(location = 0) out vec2 uv;

void main() {
    uv = vec2((gl_VertexIndex << 1) & 2, gl_VertexIndex & 2);
    gl_Position = vec4(uv * 2.0 - 1.0, 0.0, 1.0);
}
