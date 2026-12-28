// Samples the decoded NV12 picture through its Y'CbCr conversion, undoing the foveation warp, with
// a Catmull-Rom filter where that enlarges the picture, and writes linear colour, premultiplied by
// the alpha of the picture's alpha band where the frame is alpha-blended (protocol.md section 5.3).
// While the lobby calibrates foveation, it also tints the warp's full-resolution band and marks its
// center with a dot. Rebuild eye.frag.spv after editing; the command is in src/renderer.rs.

#version 460

// The immutable sampler converts BT.709 full range Y'CbCr to gamma-encoded R'G'B'.
layout(set = 0, binding = 0) uniform sampler2D picture;

// Specialized per pipeline variant to eliminate dynamic branches and keep inactive paths out of
// the compiled shader.
layout(constant_id = 0) const bool USE_WARP = false;
layout(constant_id = 1) const bool USE_SHOW_BAND = false;
layout(constant_id = 2) const bool USE_ALPHA = false;
layout(constant_id = 3) const bool USE_CUBIC = false;

layout(push_constant) uniform PushConstants {
    // kestrel-foveation's ShaderWarp with 1.0 / scale in place of scale: for x and y, the band
    // and falloff before the center and after it, then the centers and inverse scales.
    vec4 sides[2];
    vec2 center;
    vec2 inv_scale;
    // The alpha band's top row, rows per strip, strip width and 1.0 / scale, in texels.
    vec4 alpha_band;
    // The picture's width, the colour's height, the decoded height and the alpha image's
    // height, in texels.
    vec4 sizes;
    // 1.0 / image_size: inverse size of the image the picture is sampled from, in texels. A
    // decoder's buffer can be larger than its picture.
    vec2 inv_image_size;
} pc;

// The picture is enlarged where a swapchain pixel covers less than this much of a texel.
const float ENLARGED = 0.999;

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
        srgb * (1.0 / 12.92),
        pow(srgb * (1.0 / 1.055) + (0.055 / 1.055), vec3(2.4)),
        greaterThan(srgb, vec3(0.04045)));
}

// kestrel-foveation's Axis::encoded_of on one axis: where eye position `source` lies in the
// picture.
float warp(float source, float center, float inv_scale, vec4 sides) {
    float delta = source - center;
    bool after = delta >= 0.0;
    vec2 side = after ? sides.zw : sides.xy;
    float distance = abs(delta);
    float beyond = max(distance - side.x, 0.0);
    float encoded = (min(distance, side.x) + beyond / (1.0 + side.y * beyond)) * inv_scale;
    return center + (after ? encoded : -encoded);
}

// The picture's gamma-encoded colour at `at`, a fraction of the colour's width and height. Where
// the picture is shown larger than it is, a Catmull-Rom filter over the 4 by 4 texels around
// `at` keeps edges sharper than the sampler's bilinear filter. Each of its 9 samples is a bilinear
// one placed between two texels, which weighs them as the filter does.
vec3 colour_at(vec2 at) {
    vec2 inv_size = pc.inv_image_size;
    vec2 position = at * pc.sizes.xy;
    // The colour can end before decoder padding or an alpha band.
    vec2 last = pc.sizes.xy - 0.5;
    if (!USE_CUBIC) {
        return textureLod(picture, min(position, last) * inv_size, 0.0).rgb;
    }
    vec2 covered = max(abs(dFdx(position)), abs(dFdy(position)));
    if (all(greaterThanEqual(covered, vec2(ENLARGED)))) {
        return textureLod(picture, min(position, last) * inv_size, 0.0).rgb;
    }
    vec2 first = floor(position - 0.5) + 0.5;
    vec2 t = position - first;
    vec2 t2 = t * t;
    vec2 w2 = t * (0.5 + t * (2.0 - 1.5 * t));
    vec2 middle = 1.0 + 0.5 * t * (1.0 - t);
    vec2 after = 0.5 * t2 * (t - 1.0);
    vec2 before = (1.0 - middle) - after;
    vec2 middle_at = first + w2 / middle;
    vec2 uv0 = clamp(first - 1.0, vec2(0.5), last) * inv_size;
    vec2 uv1 = clamp(middle_at, vec2(0.5), last) * inv_size;
    vec2 uv2 = clamp(first + 2.0, vec2(0.5), last) * inv_size;
    // In a full-resolution row or column the two outer weights vanish.
    // Allow for warp rounding when their combined weight is at most 1/4096.
    if (USE_WARP && min(middle.x, middle.y) <= 1.0 + 1.0 / 4096.0) {
        bool row = middle.y <= middle.x;
        vec2 lo = row ? vec2(uv0.x, uv1.y) : vec2(uv1.x, uv0.y);
        vec2 hi = row ? vec2(uv2.x, uv1.y) : vec2(uv1.x, uv2.y);
        vec3 weights = row ? vec3(before.x, middle.x, after.x) : vec3(before.y, middle.y, after.y);
        vec3 line = weights.x * textureLod(picture, lo, 0.0).rgb
                  + weights.y * textureLod(picture, uv1, 0.0).rgb
                  + weights.z * textureLod(picture, hi, 0.0).rgb;
        return clamp(line, 0.0, 1.0);
    }
    vec3 sum = before.y * (
        before.x * textureLod(picture, vec2(uv0.x, uv0.y), 0.0).rgb
        + middle.x * textureLod(picture, vec2(uv1.x, uv0.y), 0.0).rgb
        + after.x * textureLod(picture, vec2(uv2.x, uv0.y), 0.0).rgb);
    sum += middle.y * (
        before.x * textureLod(picture, vec2(uv0.x, uv1.y), 0.0).rgb
        + middle.x * textureLod(picture, vec2(uv1.x, uv1.y), 0.0).rgb
        + after.x * textureLod(picture, vec2(uv2.x, uv1.y), 0.0).rgb);
    sum += after.y * (
        before.x * textureLod(picture, vec2(uv0.x, uv2.y), 0.0).rgb
        + middle.x * textureLod(picture, vec2(uv1.x, uv2.y), 0.0).rgb
        + after.x * textureLod(picture, vec2(uv2.x, uv2.y), 0.0).rgb);
    return clamp(sum, 0.0, 1.0);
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

// The alpha at picture position `at`, a fraction of the colour's width and height, filtered
// bilinearly between alpha texels. Consecutive rows can lie in separate strips.
float alpha_at(vec2 at) {
    vec2 inv_size = pc.inv_image_size;
    vec2 texel = at * pc.sizes.xy * pc.alpha_band.w - 0.5;
    ivec2 low = ivec2(floor(texel));
    vec2 weight = texel - vec2(low);
    int rows = int(pc.alpha_band.y);
    int strip_width = int(pc.alpha_band.z);
    int max_x = strip_width - 1;
    int max_y = int(pc.sizes.w) - 1;
    int x0 = clamp(low.x, 0, max_x);
    int x1 = clamp(low.x + 1, 0, max_x);
    int y0 = clamp(low.y, 0, max_y);
    int y1 = clamp(low.y + 1, 0, max_y);
    int strip0 = y0 / rows;
    int strip1 = y1 / rows;
    // The cubic pipeline always has a linear sampler. Within one strip it
    // can filter the four neighbours in one fetch.
    if (USE_CUBIC && strip0 == strip1) {
        vec2 origin = vec2(float(strip0 * strip_width), pc.alpha_band.x - float(strip0 * rows));
        vec2 sample_at = origin + clamp(texel, vec2(0.0), vec2(max_x, max_y)) + 0.5;
        return clamp(dot(textureLod(picture, sample_at * inv_size, 0.0).rgb, BT709_LUMA), 0.0, 1.0);
    }
    float base_x0 = float(strip0 * strip_width) + 0.5;
    float base_x1 = float(strip1 * strip_width) + 0.5;
    float band_y0 = (pc.alpha_band.x + float(y0 - strip0 * rows) + 0.5) * inv_size.y;
    float band_y1 = (pc.alpha_band.x + float(y1 - strip1 * rows) + 0.5) * inv_size.y;
    float fx0 = float(x0);
    float fx1 = float(x1);
    float tl = dot(textureLod(picture, vec2((base_x0 + fx0) * inv_size.x, band_y0), 0.0).rgb, BT709_LUMA);
    float tr = dot(textureLod(picture, vec2((base_x0 + fx1) * inv_size.x, band_y0), 0.0).rgb, BT709_LUMA);
    float bl = dot(textureLod(picture, vec2((base_x1 + fx0) * inv_size.x, band_y1), 0.0).rgb, BT709_LUMA);
    float br = dot(textureLod(picture, vec2((base_x1 + fx1) * inv_size.x, band_y1), 0.0).rgb, BT709_LUMA);
    float top = mix(tl, tr, weight.x);
    float bottom = mix(bl, br, weight.x);
    return clamp(mix(top, bottom, weight.y), 0.0, 1.0);
}

void main() {
    vec2 at = USE_WARP
        ? vec2(
            warp(uv.x, pc.center.x, pc.inv_scale.x, pc.sides[0]),
            warp(uv.y, pc.center.y, pc.inv_scale.y, pc.sides[1]))
        : uv;
    vec3 shown = srgb_to_linear(colour_at(at));
    if (USE_SHOW_BAND) {
        shown = show_band(shown);
    }
    color = vec4(shown, USE_ALPHA ? alpha_at(at) : 1.0);
}
