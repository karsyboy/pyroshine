// Shared body for direct-to-image RGB -> 2-plane YCbCr conversion shaders.
// Included by `convert_image_8.comp` (`CONVERT_10BIT 0`) and
// `convert_image_10.comp` (`CONVERT_10BIT 1`).
//
// Each invocation owns a 2x2 pixel block and writes exact quantized integer
// code values directly into the encoder input image's `PLANE_0` (luma) and
// `PLANE_1` (interleaved CbCr) storage views, eliminating the intermediate
// staging buffer and buffer-to-image copy.
//
// Kept free of private arrays and data-dependent loops (see `convert.comp`).

layout(local_size_x = 8, local_size_y = 8, local_size_z = 1) in;

// 1 = 4:2:0 (NV12 / P010), 0 = 4:4:4 (YUV444 / YUV444P10).
layout(constant_id = 0) const uint SUBSAMPLED = 1u;

layout(push_constant) uniform PushConstants {
    // Logical frame extent; samples outside it replicate the edge.
    uint width;
    uint height;
    // Largest source texel coordinate that holds image content.
    uint source_max_x;
    uint source_max_y;
    // Conversion extent written into the target image (samples past this stay
    // untouched so coded-extent granularity padding keeps its initial values).
    uint extent_x;
    uint color_space;    // 0=BT.709, 1=BT.2020, 2=sRGB->BT.2020+PQ, 3=scRGB linear->BT.2020+PQ,
                         // 4=gamma 2.2->sRGB, 5=BT.1886 (gamma 2.4)->sRGB, 6=Auto HDR
                         // 8–12=HLG from sRGB, PQ, scRGB, gamma 2.2, BT.1886
                         // 13–15=HLG ITM from sRGB, gamma 2.2, BT.1886
                         // plus 16: the BT.601 matrix for modes 0, 4 and 5
    uint full_range;
    float sdr_white_nits;
    uint extent_y;
    uint _reserved0;
    uint _reserved1;
    // 2x2 block grid covering extent_x x extent_y.
    uint blocks_x;
    uint blocks_y;
    // Non-zero: the whole source is scaled onto the logical frame.
    uint scaled;
    // 4:2:0 chroma position: 0 centered in the 2x2 block, 1 left-sited.
    uint chroma_siting;
    float itm_saturation;
    // Layer rectangles in output pixels (x, y, width, height), bottom to top;
    // width 0 disables a layer.
    ivec4 layer_rect[2];
    // GLES element alpha per layer.
    vec2 layer_opacity;
    // Non-zero: ignore the texel alpha (X formats).
    uvec2 layer_opaque;
    // Scaled sources: where the source lands (x, y, width, height).
    uvec4 viewport;
} params;

layout(binding = 0) uniform sampler2D inputImage;

// Vulkan Video's planes are written through integer views. The planes of a
// VA-API surface are images of their own, which a driver may import only in
// their normalized format; a code value then is `code / max`.
#ifdef CONVERT_RGB
layout(binding = 1, rgba16f) uniform writeonly image2D outRgb;
#elif CONVERT_NORMALIZED
#if CONVERT_10BIT
layout(binding = 1, r16) uniform writeonly image2D outLuma;
layout(binding = 4, rg16) uniform writeonly image2D outChroma;
#define STORE(plane, at, codes) imageStore(plane, at, vec4(codes) / 65535.0)
#else
layout(binding = 1, r8) uniform writeonly image2D outLuma;
layout(binding = 4, rg8) uniform writeonly image2D outChroma;
#define STORE(plane, at, codes) imageStore(plane, at, vec4(codes) / 255.0)
#endif
#else
#if CONVERT_10BIT
layout(binding = 1, r16ui) uniform writeonly uimage2D outLuma;
layout(binding = 4, rg16ui) uniform writeonly uimage2D outChroma;
#else
layout(binding = 1, r8ui) uniform writeonly uimage2D outLuma;
layout(binding = 4, rg8ui) uniform writeonly uimage2D outChroma;
#endif
#define STORE(plane, at, codes) imageStore(plane, at, codes)
#endif

// Premultiplied layers sampled 1:1 with texelFetch.
layout(binding = 2) uniform sampler2D layerImage0;
layout(binding = 3) uniform sampler2D layerImage1;

const float BT709_KR = 0.2126;
const float BT709_KB = 0.0722;
const float BT601_KR = 0.299;
const float BT601_KB = 0.114;
const float BT2020_KR = 0.2627;
const float BT2020_KB = 0.0593;

// The conversion mode without the BT.601 flag in bit 4.
uint color_mode() {
    return params.color_space & 15u;
}

const float PQ_M1 = 0.1593017578125;
const float PQ_M2 = 78.84375;
const float PQ_C1 = 0.8359375;
const float PQ_C2 = 18.8515625;
const float PQ_C3 = 18.6875;

vec3 linear_to_pq(vec3 L) {
    L = max(L, vec3(0.0));
    vec3 Lm1 = pow(L, vec3(PQ_M1));
    return pow((PQ_C1 + PQ_C2 * Lm1) / (1.0 + PQ_C3 * Lm1), vec3(PQ_M2));
}

vec3 linear_to_srgb(vec3 linear) {
    linear = clamp(linear, 0.0, 1.0);
    return mix(
        1.055 * pow(linear, vec3(1.0 / 2.4)) - 0.055,
        linear * 12.92,
        lessThanEqual(linear, vec3(0.0031308))
    );
}

vec3 srgb_to_linear(vec3 srgb) {
    srgb = clamp(srgb, 0.0, 1.0);
    return mix(
        pow((srgb + 0.055) / 1.055, vec3(2.4)),
        srgb / 12.92,
        lessThanEqual(srgb, vec3(0.04045))
    );
}

vec3 bt709_to_bt2020(vec3 rgb709) {
    return vec3(
        0.6274 * rgb709.r + 0.3293 * rgb709.g + 0.0433 * rgb709.b,
        0.0691 * rgb709.r + 0.9195 * rgb709.g + 0.0114 * rgb709.b,
        0.0164 * rgb709.r + 0.0880 * rgb709.g + 0.8956 * rgb709.b
    );
}

// Late layers are premultiplied sRGB. Over a BT.2020/PQ source they are
// blended in PQ, as GLES composition does (`compositor/color.frag`): the
// layer is unpremultiplied, converted to PQ at the SDR reference white, and
// premultiplied again before the blend.
#include "auto_hdr.glsl"
#include "hlg.glsl"

vec4 layer_signal(vec4 o) {
    if (output_hlg() && o.a > 0.0)
        return vec4(srgb_to_hlg_display(o.rgb / o.a) * o.a, o.a);
    if ((color_mode() != 1u && color_mode() != 6u) || o.a <= 0.0)
        return o;
    vec3 nits = bt709_to_bt2020(srgb_to_linear(o.rgb / o.a)) * (params.sdr_white_nits / 10000.0);
    return vec4(linear_to_pq(nits) * o.a, o.a);
}

vec3 blend_layer0(vec3 dst, ivec2 coord) {
    ivec4 rect = params.layer_rect[0];
    ivec2 rel = coord - rect.xy;
    if (any(lessThan(rel, ivec2(0))) || any(greaterThanEqual(rel, rect.zw)))
        return dst;
    vec4 o = texelFetch(layerImage0, rel, 0);
    if (params.layer_opaque.x != 0u)
        o.a = 1.0;
    o = layer_signal(o) * params.layer_opacity.x;
    return o.rgb + dst * (1.0 - o.a);
}

vec3 blend_layer1(vec3 dst, ivec2 coord) {
    ivec4 rect = params.layer_rect[1];
    ivec2 rel = coord - rect.xy;
    if (any(lessThan(rel, ivec2(0))) || any(greaterThanEqual(rel, rect.zw)))
        return dst;
    vec4 o = texelFetch(layerImage1, rel, 0);
    if (params.layer_opaque.y != 0u)
        o.a = 1.0;
    o = layer_signal(o) * params.layer_opacity.y;
    return o.rgb + dst * (1.0 - o.a);
}

vec3 read_rgb(ivec2 coord, bool hit0, bool hit1, out vec3 hlg_scene) {
    hlg_scene = vec3(0.0);
    vec3 rgb = vec3(0.0);
    if (params.scaled != 0u) {
        ivec2 rel = coord - ivec2(params.viewport.xy);
        if (all(greaterThanEqual(rel, ivec2(0))) && all(lessThan(rel, ivec2(params.viewport.zw)))) {
            vec2 size = vec2(params.viewport.zw);
            vec2 center = (vec2(rel) + 0.5) / size;
            vec2 quarter = 0.25 / size;
            rgb = 0.25 * (textureLod(inputImage, center + vec2(-quarter.x, -quarter.y), 0.0).rgb
                        + textureLod(inputImage, center + vec2( quarter.x, -quarter.y), 0.0).rgb
                        + textureLod(inputImage, center + vec2(-quarter.x,  quarter.y), 0.0).rgb
                        + textureLod(inputImage, center + vec2( quarter.x,  quarter.y), 0.0).rgb);
        }
    } else {
        ivec2 texel = min(coord, ivec2(params.source_max_x, params.source_max_y));
        rgb = texelFetch(inputImage, texel, 0).rgb;
    }
    if (output_hlg())
        rgb = source_to_hlg_display(rgb);
    else if (params.color_space == 6u)
        rgb = linear_to_pq(auto_hdr_display(bt709_to_bt2020(srgb_to_linear(rgb))) / 10000.0);
    if (hit0) rgb = blend_layer0(rgb, coord);
    if (hit1) rgb = blend_layer1(rgb, coord);
    if (output_hlg()) {
#ifdef CONVERT_RGB
        // HLG effects and layers are in display light. Hand that same light
        // to PyroWave in PQ, before HLG OOTF inversion and quantization.
        return linear_to_pq(rgb / 10.0);
#else
        return display_to_hlg(rgb, hlg_scene);
#endif
    }
    uint mode = color_mode();
    if (mode == 2u) {
        vec3 linear_2020 = bt709_to_bt2020(srgb_to_linear(rgb));
        return linear_to_pq(linear_2020 * (params.sdr_white_nits / 10000.0));
    }
    if (mode == 3u) {
        vec3 linear_2020 = bt709_to_bt2020(rgb);
        return linear_to_pq(linear_2020 * (params.sdr_white_nits / 10000.0));
    }
    if (mode == 4u || mode == 5u) {
        float gamma = mode == 4u ? 2.2 : 2.4;
        return linear_to_srgb(pow(clamp(rgb, 0.0, 1.0), vec3(gamma)));
    }
    return rgb;
}

#ifdef CONVERT_RGB
void main() {
    ivec2 coord = ivec2(gl_GlobalInvocationID.xy);
    if (any(greaterThanEqual(coord, ivec2(params.width, params.height)))) return;
    vec3 unused;
    imageStore(outRgb, coord, vec4(read_rgb(coord, true, true, unused), 1.0));
}
#else
vec3 rgb_to_yuv(vec3 rgb) {
    uint mode = color_mode();
    bool bt2020 = (mode >= 1u && mode <= 3u) || mode == 6u || output_hlg();
    // BT.601 is an SDR matrix: the BT.2020 modes never take it.
    bool bt601 = (params.color_space & 16u) != 0u;
    float kr = bt2020 ? BT2020_KR : (bt601 ? BT601_KR : BT709_KR);
    float kb = bt2020 ? BT2020_KB : (bt601 ? BT601_KB : BT709_KB);
    float y = kr * rgb.r + (1.0 - kr - kb) * rgb.g + kb * rgb.b;
    float u = (rgb.b - y) * (0.5 / (1.0 - kb)) + 0.5;
    float v = (rgb.r - y) * (0.5 / (1.0 - kr)) + 0.5;
    return clamp(vec3(y, u, v), 0.0, 1.0);
}

vec3 pixel(uint x, uint y, bool hit0, bool hit1) {
    ivec2 coord = ivec2(min(x, params.width - 1u), min(y, params.height - 1u));
    vec3 hlg_scene;
    return rgb_to_yuv(read_rgb(coord, hit0, hit1, hlg_scene));
}

uint quantize(float value, float max_code) {
    return uint(clamp(value + 0.5, 0.0, max_code));
}

#if CONVERT_10BIT
uint q_y(float y) {
    return quantize(params.full_range == 0u ? y * 876.0 + 64.0 : y * 1023.0, 1023.0) << 6u;
}
uint q_c(float c) {
    return quantize(params.full_range == 0u ? (c - 0.5) * 896.0 + 512.0 : (c - 0.5) * 1023.0 + 512.0, 1023.0) << 6u;
}
#else
uint q_y(float y) {
    return quantize(params.full_range == 0u ? y * 219.0 + 16.0 : y * 255.0, 255.0);
}
uint q_c(float c) {
    return quantize(params.full_range == 0u ? (c - 0.5) * 224.0 + 128.0 : (c - 0.5) * 255.0 + 128.0, 255.0);
}
#endif

vec2 chroma_420(vec3 p00, vec3 p10, vec3 p01, vec3 p11) {
    return (p00.yz + p10.yz + p01.yz + p11.yz) / 4.0;
}

vec2 chroma_420_left(vec3 l0, vec3 c0, vec3 r0, vec3 l1, vec3 c1, vec3 r1) {
    return (l0.yz + 2.0 * c0.yz + r0.yz + l1.yz + 2.0 * c1.yz + r1.yz) / 8.0;
}

bool layer_hits_block(ivec4 rect, int min_x, int max_x, int min_y, int max_y) {
    return rect.z > 0
        && max_x >= rect.x
        && min_x < rect.x + rect.z
        && max_y >= rect.y
        && min_y < rect.y + rect.w;
}

#include "hdr_luminance.glsl"

void convert_block() {
    uint bx = gl_GlobalInvocationID.x;
    uint by = gl_GlobalInvocationID.y;
    if (bx >= params.blocks_x || by >= params.blocks_y) return;

    uint x0 = bx * 2u;
    uint y0 = by * 2u;
    uint xl = (SUBSAMPLED != 0u && params.chroma_siting != 0u && x0 > 0u) ? (x0 - 1u) : x0;
    int min_x = int(min(xl, params.width - 1u));
    int max_x = int(min(x0 + 1u, params.width - 1u));
    int min_y = int(min(y0, params.height - 1u));
    int max_y = int(min(y0 + 1u, params.height - 1u));
    bool hit0 = layer_hits_block(params.layer_rect[0], min_x, max_x, min_y, max_y);
    bool hit1 = layer_hits_block(params.layer_rect[1], min_x, max_x, min_y, max_y);

    vec3 a0 = frame_pixel(x0, y0, hit0, hit1);
    vec3 a1 = frame_pixel(x0 + 1u, y0, hit0, hit1);
    vec3 b0 = frame_pixel(x0, y0 + 1u, hit0, hit1);
    vec3 b1 = frame_pixel(x0 + 1u, y0 + 1u, hit0, hit1);

    int ix = int(x0);
    int iy = int(y0);

    if (SUBSAMPLED != 0u) {
        vec2 c0;
        if (params.chroma_siting == 0u) {
            c0 = chroma_420(a0, a1, b0, b1);
        } else {
            vec3 al = pixel(xl, y0, hit0, hit1);
            vec3 bl = pixel(xl, y0 + 1u, hit0, hit1);
            c0 = chroma_420_left(al, a0, a1, bl, b0, b1);
        }
        STORE(outLuma, ivec2(ix, iy), uvec4(q_y(a0.x), 0u, 0u, 0u));
        STORE(outLuma, ivec2(ix + 1, iy), uvec4(q_y(a1.x), 0u, 0u, 0u));
        STORE(outLuma, ivec2(ix, iy + 1), uvec4(q_y(b0.x), 0u, 0u, 0u));
        STORE(outLuma, ivec2(ix + 1, iy + 1), uvec4(q_y(b1.x), 0u, 0u, 0u));
        STORE(outChroma, ivec2(int(bx), int(by)), uvec4(q_c(c0.x), q_c(c0.y), 0u, 0u));
    } else {
        bool has_x1 = (x0 + 1u) < params.extent_x;
        bool has_y1 = (y0 + 1u) < params.extent_y;
        STORE(outLuma, ivec2(ix, iy), uvec4(q_y(a0.x), 0u, 0u, 0u));
        STORE(outChroma, ivec2(ix, iy), uvec4(q_c(a0.y), q_c(a0.z), 0u, 0u));
        if (has_x1) {
            STORE(outLuma, ivec2(ix + 1, iy), uvec4(q_y(a1.x), 0u, 0u, 0u));
            STORE(outChroma, ivec2(ix + 1, iy), uvec4(q_c(a1.y), q_c(a1.z), 0u, 0u));
        }
        if (has_y1) {
            STORE(outLuma, ivec2(ix, iy + 1), uvec4(q_y(b0.x), 0u, 0u, 0u));
            STORE(outChroma, ivec2(ix, iy + 1), uvec4(q_c(b0.y), q_c(b0.z), 0u, 0u));
        }
        if (has_x1 && has_y1) {
            STORE(outLuma, ivec2(ix + 1, iy + 1), uvec4(q_y(b1.x), 0u, 0u, 0u));
            STORE(outChroma, ivec2(ix + 1, iy + 1), uvec4(q_c(b1.y), q_c(b1.z), 0u, 0u));
        }
    }
}

#ifdef HDR_LUMINANCE
void main() {
    begin_luminance();
    convert_block();
    end_luminance();
}
#endif

#endif // CONVERT_RGB
