// The colors of the converter shaders: what a frame pixel is after late
// composition and color conversion. `convert.comp` and `convert_image.glsl`
// include it after they declare `params` and `inputImage`, and write the result
// in their own layouts.

// `params.color_space`: what the source holds, and what the stream gets.
const uint COLOR_BT709 = 0u;             // unchanged, BT.709 matrix
const uint COLOR_BT2020_PQ = 1u;         // unchanged, BT.2020 matrix (as every later HDR one)
const uint COLOR_SRGB_TO_PQ = 2u;
const uint COLOR_SCRGB_TO_PQ = 3u;       // linear BT.709 to BT.2020+PQ
const uint COLOR_GAMMA22_TO_SRGB = 4u;
const uint COLOR_BT1886_TO_SRGB = 5u;    // gamma 2.4
// The following only with OTHER_COLORS.
const uint COLOR_PQ_TO_HLG = 6u;
const uint COLOR_SCRGB_TO_HLG = 7u;
const uint COLOR_SRGB_TO_HLG = 8u;
const uint COLOR_GAMMA22_TO_PQ = 9u;
const uint COLOR_BT1886_TO_PQ = 10u;

// Whether the stream needs a conversion that few do. False leaves them out of the
// pipeline, so other streams have neither their cost nor their size.
layout(constant_id = 1) const bool OTHER_COLORS = false;

// Premultiplied layers sampled 1:1 with texelFetch.
layout(binding = 2) uniform sampler2D layerImage0;
layout(binding = 3) uniform sampler2D layerImage1;

// Luma weights (Rec. ITU-R BT.709 and BT.2020 non-constant luminance).
const float BT709_KR = 0.2126;
const float BT709_KB = 0.0722;
const float BT2020_KR = 0.2627;
const float BT2020_KB = 0.0593;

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

// A float source can hold values above 1, which PQ has not: the formula has a pole
// just above it.
vec3 pq_to_linear(vec3 N) {
    vec3 Nm2 = pow(clamp(N, 0.0, 1.0), vec3(1.0 / PQ_M2));
    return pow(max(Nm2 - PQ_C1, vec3(0.0)) / (PQ_C2 - PQ_C3 * Nm2), vec3(1.0 / PQ_M1));
}

// HLG (Rec. ITU-R BT.2100) for a display with a nominal peak of 1000 nits,
// where the system gamma is 1.2: Rec. ITU-R BT.2408 puts the SDR reference
// white (203 nits) at 75% of the signal there.
const float HLG_PEAK_NITS = 1000.0;
const float HLG_GAMMA = 1.2;
const float HLG_A = 0.17883277;
const float HLG_B = 0.28466892;
const float HLG_C = 0.55991073;

// Display light (BT.2020) to the HLG signal: the inverse OOTF gives the scene
// light, which the OETF encodes. Light above the peak clips.
vec3 nits_to_hlg(vec3 nits) {
    vec3 display = clamp(nits / HLG_PEAK_NITS, 0.0, 1.0);
    float luminance = dot(display, vec3(BT2020_KR, 1.0 - BT2020_KR - BT2020_KB, BT2020_KB));
    vec3 scene = luminance > 0.0
        ? min(display * pow(luminance, (1.0 - HLG_GAMMA) / HLG_GAMMA), vec3(1.0))
        : vec3(0.0);
    return mix(
        HLG_A * log(max(12.0 * scene - HLG_B, vec3(1e-6))) + HLG_C,
        sqrt(3.0 * scene),
        lessThanEqual(scene, vec3(1.0 / 12.0))
    );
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

// Rec. ITU-R BT.2087 linear BT.709 -> BT.2020 primaries.
vec3 bt709_to_bt2020(vec3 rgb709) {
    return vec3(
        0.6274 * rgb709.r + 0.3293 * rgb709.g + 0.0433 * rgb709.b,
        0.0691 * rgb709.r + 0.9195 * rgb709.g + 0.0114 * rgb709.b,
        0.0164 * rgb709.r + 0.0880 * rgb709.g + 0.8956 * rgb709.b
    );
}

// GLES draws a texture element as texel * alpha (premultiplied) with
// ONE, ONE_MINUS_SRC_ALPHA blending; X formats sample alpha as one.
// Late layers are premultiplied sRGB. Over a BT.2020/PQ source they are
// blended in PQ, as GLES composition does (`compositor/color.frag`): the
// layer is unpremultiplied, converted to PQ at the SDR reference white, and
// premultiplied again before the blend.
vec4 layer_signal(vec4 o) {
    if ((params.color_space != COLOR_BT2020_PQ && params.color_space != COLOR_PQ_TO_HLG) || o.a <= 0.0)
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

bool layer_hits_block(ivec4 rect, int min_x, int max_x, int min_y, int max_y) {
    return rect.z > 0
        && max_x >= rect.x
        && min_x < rect.x + rect.z
        && max_y >= rect.y
        && min_y < rect.y + rect.w;
}

// Composited RGB of frame pixel `coord` (inside the logical frame), in the
// encoder's signal encoding.
vec3 read_rgb(ivec2 coord, bool hit0, bool hit1) {
    vec3 rgb = vec3(0.0);
    if (params.scaled != 0u) {
        ivec2 rel = coord - ivec2(params.viewport.xy);
        if (all(greaterThanEqual(rel, ivec2(0))) && all(lessThan(rel, ivec2(params.viewport.zw)))) {
            // Four bilinear taps a quarter output pixel around the center: a
            // 2x2-supersampled bilinear filter, which also averages a 2:1 (or
            // smaller) downscale without skipping source texels.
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
    // Late composition happens in the source's encoding, exactly where the
    // GLES compositor blends these elements into its output buffer.
    if (hit0) rgb = blend_layer0(rgb, coord);
    if (hit1) rgb = blend_layer1(rgb, coord);
    if (OTHER_COLORS && params.color_space >= COLOR_GAMMA22_TO_PQ) {
        float gamma = params.color_space == COLOR_GAMMA22_TO_PQ ? 2.2 : 2.4;
        vec3 linear_2020 = bt709_to_bt2020(pow(clamp(rgb, 0.0, 1.0), vec3(gamma)));
        return linear_to_pq(linear_2020 * (params.sdr_white_nits / 10000.0));
    }
    if (OTHER_COLORS && params.color_space >= COLOR_PQ_TO_HLG) {
        if (params.color_space == COLOR_PQ_TO_HLG)
            return nits_to_hlg(pq_to_linear(rgb) * 10000.0);
        vec3 linear = params.color_space == COLOR_SRGB_TO_HLG ? srgb_to_linear(rgb) : rgb;
        return nits_to_hlg(bt709_to_bt2020(linear) * params.sdr_white_nits);
    }
    if (params.color_space == COLOR_SRGB_TO_PQ) {
        vec3 linear_2020 = bt709_to_bt2020(srgb_to_linear(rgb));
        return linear_to_pq(linear_2020 * (params.sdr_white_nits / 10000.0));
    }
    if (params.color_space == COLOR_SCRGB_TO_PQ) {
        vec3 linear_2020 = bt709_to_bt2020(rgb);
        return linear_to_pq(linear_2020 * (params.sdr_white_nits / 10000.0));
    }
    if (params.color_space >= COLOR_GAMMA22_TO_SRGB) {
        float gamma = params.color_space == COLOR_GAMMA22_TO_SRGB ? 2.2 : 2.4;
        return linear_to_srgb(pow(clamp(rgb, 0.0, 1.0), vec3(gamma)));
    }
    return rgb;
}

// Normalized (Y, Cb + 0.5, Cr + 0.5), each clamped to [0, 1].
vec3 rgb_to_yuv(vec3 rgb) {
    bool bt2020 = params.color_space != COLOR_BT709
        && params.color_space != COLOR_GAMMA22_TO_SRGB
        && params.color_space != COLOR_BT1886_TO_SRGB;
    float kr = bt2020 ? BT2020_KR : BT709_KR;
    float kb = bt2020 ? BT2020_KB : BT709_KB;
    float y = kr * rgb.r + (1.0 - kr - kb) * rgb.g + kb * rgb.b;
    float u = (rgb.b - y) * (0.5 / (1.0 - kb)) + 0.5;
    float v = (rgb.r - y) * (0.5 / (1.0 - kr)) + 0.5;
    return clamp(vec3(y, u, v), 0.0, 1.0);
}

// YCbCr of output pixel (x, y); coordinates past the frame edge replicate it.
vec3 pixel(uint x, uint y, bool hit0, bool hit1) {
    ivec2 coord = ivec2(min(x, params.width - 1u), min(y, params.height - 1u));
    return rgb_to_yuv(read_rgb(coord, hit0, hit1));
}

// Rec. ITU-R BT.709 / BT.2100 quantization (round to nearest), clamped to
// the code range: limited range scales luma to 219 and chroma to 224 times
// 2^(bits - 8) around offsets 16 and 128; full range uses 2^bits - 1.
uint quantize(float value, float max_code) {
    return uint(clamp(value + 0.5, 0.0, max_code));
}

// 2x2 box filter for 4:2:0 chroma, summed in the order (00, 10, 01, 11).
vec2 chroma_420(vec3 p00, vec3 p10, vec3 p01, vec3 p11) {
    return (p00.yz + p10.yz + p01.yz + p11.yz) / 4.0;
}

// Left-sited 4:2:0 chroma: [1 2 1]/4 across the even column (c) and its
// neighbors (l, r), averaged over both rows.
vec2 chroma_420_left(vec3 l0, vec3 c0, vec3 r0, vec3 l1, vec3 c1, vec3 r1) {
    return (l0.yz + 2.0 * c0.yz + r0.yz + l1.yz + 2.0 * c1.yz + r1.yz) / 8.0;
}
