// What the shaders that write the output buffer share: `convert.comp` (planes as an
// encoder takes them) and `convert_packed.comp` (packed 4:4:4).

layout(push_constant) uniform PushConstants {
    // Logical frame extent; samples outside it replicate the edge.
    uint width;
    uint height;
    // Largest source texel coordinate that holds image content.
    uint source_max_x;
    uint source_max_y;
    uint output_format;  // `ConvertFormat` code; unused for packed 4:4:4
    uint color_space;    // COLOR_* in convert_color.glsl
    uint full_range;
    float sdr_white_nits;
    // Plane layout in 32-bit words.
    uint luma_pitch;
    uint chroma_offset;
    uint chroma_pitch;
    // Invocation grid.
    uint blocks_x;
    uint blocks_y;
    // Non-zero: the whole source is scaled onto the logical frame (Desktop
    // Mode, whose output size is not the stream's); zero samples 1:1.
    uint scaled;
    // 4:2:0 chroma position: 0 centered in the 2x2 block (H.264/HEVC
    // chroma_sample_loc_type 1), 1 horizontally co-sited with the even
    // column (type 0, AV1 CSP_VERTICAL).
    uint chroma_siting;
    // Layer rectangles in output pixels (x, y, width, height), bottom to top;
    // width 0 disables a layer.
    ivec4 layer_rect[2];
    // GLES element alpha per layer.
    vec2 layer_opacity;
    // Non-zero: ignore the texel alpha (X formats).
    uvec2 layer_opaque;
    // Scaled sources: where the source lands (x, y, width, height); black
    // outside it, so a source of another aspect ratio is not distorted.
    uvec4 viewport;
} params;

layout(binding = 0) uniform sampler2D inputImage;

layout(std430, binding = 1) writeonly buffer OutputBuffer {
    uint output_data[];
};

#include "convert_color.glsl"

uint q8_y(float y) {
    return quantize(params.full_range == 0u ? y * 219.0 + 16.0 : y * 255.0, 255.0);
}

uint q8_c(float c) {
    return quantize(params.full_range == 0u ? (c - 0.5) * 224.0 + 128.0 : (c - 0.5) * 255.0 + 128.0, 255.0);
}

// 10-bit samples sit in the high bits of 16-bit words (P010 layout).
uint q10_y(float y) {
    return quantize(params.full_range == 0u ? y * 876.0 + 64.0 : y * 1023.0, 1023.0) << 6u;
}

uint q10_c(float c) {
    return quantize(params.full_range == 0u ? (c - 0.5) * 896.0 + 512.0 : (c - 0.5) * 1023.0 + 512.0, 1023.0) << 6u;
}

uint pack_y8(vec3 p0, vec3 p1, vec3 p2, vec3 p3) {
    return q8_y(p0.x) | (q8_y(p1.x) << 8u) | (q8_y(p2.x) << 16u) | (q8_y(p3.x) << 24u);
}

uint pack_y10(vec3 p0, vec3 p1) {
    return q10_y(p0.x) | (q10_y(p1.x) << 16u);
}

uint pack_c8(vec2 c0, vec2 c1) {
    return q8_c(c0.x) | (q8_c(c0.y) << 8u) | (q8_c(c1.x) << 16u) | (q8_c(c1.y) << 24u);
}

uint pack_c10(vec2 c) {
    return q10_c(c.x) | (q10_c(c.y) << 16u);
}
