// Samples the decoded NV12 picture through its Y'CbCr conversion, undoing the foveation warp, and
// writes linear colour, premultiplied by the alpha of the picture's alpha band where the frame is
// alpha-blended (protocol.md section 5.3). While the lobby calibrates foveation, it also tints the warp's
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
    // Bit 0: the picture is warped. Bit 1: show the band. Bit 2: the frame is alpha-blended.
    uint flags;
    // The alpha band's top row, rows per strip, strip width and scale, in texels.
    vec4 alpha_band;
    // The picture's width, the colour's height, the decoded height and the alpha image's
    // height, in texels.
    vec4 sizes;
    // The size of the image the picture is sampled from, in texels. A decoder's buffer can be
    // larger than its picture.
    vec2 image_size;
} pc;

const uint WARPED = 1u;
const uint SHOW_BAND = 2u;
const uint ALPHA = 4u;

// BT.709 luma, which recovers the band's luma from the conversion's R'G'B' whatever its chroma.
const vec3 BT709_LUMA = vec3(0.2126, 0.7152, 0.0722);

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

// The alpha band's luma at alpha texel `texel`, clamped to the alpha image.
float alpha_texel(ivec2 texel) {
    int rows = int(pc.alpha_band.y);
    int strip_width = int(pc.alpha_band.z);
    texel = clamp(texel, ivec2(0), ivec2(strip_width - 1, int(pc.sizes.w) - 1));
    int strip = texel.y / rows;
    vec2 at = vec2(strip * strip_width + texel.x, pc.alpha_band.x + float(texel.y - strip * rows));
    return dot(texture(picture, (at + 0.5) / pc.image_size).rgb, BT709_LUMA);
}

// The alpha at picture position `at`, a fraction of the colour's width and height, filtered
// bilinearly between alpha texels. The strips are not adjacent in the band, so the filter is
// done here.
float alpha_at(vec2 at) {
    vec2 texel = at * pc.sizes.xy / pc.alpha_band.w - 0.5;
    ivec2 low = ivec2(floor(texel));
    vec2 weight = texel - vec2(low);
    float top = mix(alpha_texel(low), alpha_texel(low + ivec2(1, 0)), weight.x);
    float bottom = mix(alpha_texel(low + ivec2(0, 1)), alpha_texel(low + ivec2(1, 1)), weight.x);
    return clamp(mix(top, bottom, weight.y), 0.0, 1.0);
}

void main() {
    vec2 at = uv;
    if ((pc.flags & WARPED) != 0u) {
        at = vec2(
            warp(uv.x, pc.center.x, pc.scale.x, pc.sides[0]),
            warp(uv.y, pc.center.y, pc.scale.y, pc.sides[1]));
    }
    vec3 shown = srgb_to_linear(texture(picture, at * pc.sizes.xy / pc.image_size).rgb);
    if ((pc.flags & SHOW_BAND) != 0u) {
        shown = show_band(shown);
    }
    color = vec4(shown, (pc.flags & ALPHA) != 0u ? alpha_at(at) : 1.0);
}
