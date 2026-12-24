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
    uint color_space;    // COLOR_* in convert_color.glsl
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
    uint _padding;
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

#if CONVERT_10BIT
layout(binding = 1, r16ui) uniform writeonly uimage2D outLuma;
layout(binding = 4, rg16ui) uniform writeonly uimage2D outChroma;
#else
layout(binding = 1, r8ui) uniform writeonly uimage2D outLuma;
layout(binding = 4, rg8ui) uniform writeonly uimage2D outChroma;
#endif

#include "convert_color.glsl"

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

void main() {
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

    vec3 a0 = pixel(x0, y0, hit0, hit1);
    vec3 a1 = pixel(x0 + 1u, y0, hit0, hit1);
    vec3 b0 = pixel(x0, y0 + 1u, hit0, hit1);
    vec3 b1 = pixel(x0 + 1u, y0 + 1u, hit0, hit1);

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
        imageStore(outLuma, ivec2(ix, iy), uvec4(q_y(a0.x), 0u, 0u, 0u));
        imageStore(outLuma, ivec2(ix + 1, iy), uvec4(q_y(a1.x), 0u, 0u, 0u));
        imageStore(outLuma, ivec2(ix, iy + 1), uvec4(q_y(b0.x), 0u, 0u, 0u));
        imageStore(outLuma, ivec2(ix + 1, iy + 1), uvec4(q_y(b1.x), 0u, 0u, 0u));
        imageStore(outChroma, ivec2(int(bx), int(by)), uvec4(q_c(c0.x), q_c(c0.y), 0u, 0u));
    } else {
        bool has_x1 = (x0 + 1u) < params.extent_x;
        bool has_y1 = (y0 + 1u) < params.extent_y;
        imageStore(outLuma, ivec2(ix, iy), uvec4(q_y(a0.x), 0u, 0u, 0u));
        imageStore(outChroma, ivec2(ix, iy), uvec4(q_c(a0.y), q_c(a0.z), 0u, 0u));
        if (has_x1) {
            imageStore(outLuma, ivec2(ix + 1, iy), uvec4(q_y(a1.x), 0u, 0u, 0u));
            imageStore(outChroma, ivec2(ix + 1, iy), uvec4(q_c(a1.y), q_c(a1.z), 0u, 0u));
        }
        if (has_y1) {
            imageStore(outLuma, ivec2(ix, iy + 1), uvec4(q_y(b0.x), 0u, 0u, 0u));
            imageStore(outChroma, ivec2(ix, iy + 1), uvec4(q_c(b0.y), q_c(b0.z), 0u, 0u));
        }
        if (has_x1 && has_y1) {
            imageStore(outLuma, ivec2(ix + 1, iy + 1), uvec4(q_y(b1.x), 0u, 0u, 0u));
            imageStore(outChroma, ivec2(ix + 1, iy + 1), uvec4(q_c(b1.y), q_c(b1.z), 0u, 0u));
        }
    }
}
