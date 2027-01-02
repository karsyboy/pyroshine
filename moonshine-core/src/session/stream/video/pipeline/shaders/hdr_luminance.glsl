// Statistics in linear BT.2020 light from the visible RGB entering the
// encoder conversion. Chroma-filter taps and replicated padding never count.
#ifdef HDR_LUMINANCE
const uint LUMINANCE_BINS = 128u;
layout(set = 0, binding = 5, std430) buffer LuminanceOutput {
    uint histogram[LUMINANCE_BINS];
    uint maxrgb_histogram[LUMINANCE_BINS];
    uint luminance_peak;
    uint red_peak;
    uint green_peak;
    uint blue_peak;
    uint maxrgb_sum_low;
    uint maxrgb_sum_high;
} luminance_output;

shared uint luminance_histogram[LUMINANCE_BINS];
shared uint luminance_peak;
shared uint maxrgb_histogram[LUMINANCE_BINS];
shared uint red_peak;
shared uint green_peak;
shared uint blue_peak;
shared uint maxrgb_sum;
uint invocation_luminance_peak = 0u;
uvec3 invocation_rgb_peak = uvec3(0u);
uint invocation_maxrgb_sum = 0u;

// One uniform decision per workgroup, including partially covered groups.
bool measure_luminance() {
    return output_hlg() || (params.color_space >= 1u && params.color_space <= 3u) || params.color_space == 6u;
}

void begin_luminance() {
    if (!measure_luminance()) return;
    uint lane = gl_LocalInvocationIndex;
    luminance_histogram[lane] = 0u;
    luminance_histogram[lane + 64u] = 0u;
    maxrgb_histogram[lane] = 0u;
    maxrgb_histogram[lane + 64u] = 0u;
    if (lane == 0u) {
        luminance_peak = 0u;
        red_peak = 0u;
        green_peak = 0u;
        blue_peak = 0u;
        maxrgb_sum = 0u;
    }
    barrier();
}

uint luminance_bin(float nits) {
    return nits < 0.25 ? 0u : 1u + uint(log2(nits * 4.0) * 8.0);
}

vec3 frame_pixel(uint x, uint y, bool hit0, bool hit1) {
    ivec2 coord = ivec2(min(x, params.width - 1u), min(y, params.height - 1u));
    vec3 hlg_scene;
    vec3 signal = read_rgb(coord, hit0, hit1, hlg_scene);
    if (measure_luminance() && x < params.width && y < params.height &&
        !any(isnan(signal)) && !any(isinf(signal))) {
        vec3 nits;
        if (output_hlg()) {
            // BT.2100 OOTF on the clipped scene components that enter the
            // HLG OETF. This measures the representable base-layer light.
            float y = dot(hlg_scene, vec3(BT2020_KR, 1.0 - BT2020_KR - BT2020_KB, BT2020_KB));
            nits = 1000.0 * hlg_scene * pow(y, 0.2);
        } else {
            // SMPTE ST 2084 EOTF. Positive float bits are ordered as uints.
            vec3 p = pow(clamp(signal, 0.0, 1.0), vec3(32.0 / 2523.0));
            nits = 10000.0 * pow(max(p - 3424.0 / 4096.0, 0.0) /
                (2413.0 / 128.0 - 2392.0 / 128.0 * p), vec3(16384.0 / 2610.0));
        }
        float y_nits = dot(nits, vec3(BT2020_KR, 1.0 - BT2020_KR - BT2020_KB, BT2020_KB));
        float maxrgb = max(nits.r, max(nits.g, nits.b));
        atomicAdd(luminance_histogram[luminance_bin(y_nits)], 1u);
        atomicAdd(maxrgb_histogram[luminance_bin(maxrgb)], 1u);
        invocation_luminance_peak = max(invocation_luminance_peak, floatBitsToUint(y_nits));
        invocation_rgb_peak = max(invocation_rgb_peak, floatBitsToUint(nits));
        invocation_maxrgb_sum += uint(round(clamp(maxrgb, 0.0, 10000.0) * 10.0));
    }
    return rgb_to_yuv(signal);
}

void merge_luminance_bin(uint bin) {
    uint count = luminance_histogram[bin];
    if (count != 0u) atomicAdd(luminance_output.histogram[bin], count);
    uint maxrgb_count = maxrgb_histogram[bin];
    if (maxrgb_count != 0u) atomicAdd(luminance_output.maxrgb_histogram[bin], maxrgb_count);
}

void end_luminance() {
    if (!measure_luminance()) return;
    if (any(notEqual(invocation_rgb_peak, uvec3(0u)))) {
        atomicMax(luminance_peak, invocation_luminance_peak);
        atomicMax(red_peak, invocation_rgb_peak.r);
        atomicMax(green_peak, invocation_rgb_peak.g);
        atomicMax(blue_peak, invocation_rgb_peak.b);
        atomicAdd(maxrgb_sum, invocation_maxrgb_sum);
    }
    barrier();
    uint lane = gl_LocalInvocationIndex;
    merge_luminance_bin(lane);
    merge_luminance_bin(lane + 64u);
    if (lane == 0u) {
        atomicMax(luminance_output.luminance_peak, luminance_peak);
        atomicMax(luminance_output.red_peak, red_peak);
        atomicMax(luminance_output.green_peak, green_peak);
        atomicMax(luminance_output.blue_peak, blue_peak);
        // Each workgroup adds at most 512 * 100000. Count 32-bit wraps
        // separately so this path needs no shaderInt64 or 64-bit atomics.
        if (maxrgb_sum != 0u) {
            uint previous = atomicAdd(luminance_output.maxrgb_sum_low, maxrgb_sum);
            if (previous > 0xffffffffu - maxrgb_sum) {
                atomicAdd(luminance_output.maxrgb_sum_high, 1u);
            }
        }
    }
}
#else
#define frame_pixel pixel
#define convert_block main
#endif
