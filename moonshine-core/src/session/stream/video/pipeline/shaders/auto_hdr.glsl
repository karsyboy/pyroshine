// The inverse tone map returns display-referred BT.2020 in cd/m².
vec3 auto_hdr_display(vec3 linear) {
    linear = clamp(linear, 0.0, 1.0);
    float white = params.sdr_white_nits;
    // ITM inputs are already output-sized, so the viewport words carry the curve.
    vec4 curve = uintBitsToFloat(params.viewport);
    float intensity = curve.z;
    float y = dot(linear, vec3(0.2627, 0.6780, 0.0593));
    if (intensity == 0.0 || y <= 0.0)
        return linear * white;

    float expanded;
    if (y <= 0.18)
        expanded = curve.y * pow(y / 0.18, curve.w);
    else if (y <= 0.75)
        expanded = mix(curve.y, white, pow((y - 0.18) / 0.57, curve.w));
    else
        expanded = mix(white, curve.x, pow(clamp((y - 0.75) * 4.0, 0.0, 1.0), curve.w));

    float mapped = mix(y * white, expanded, intensity);
    float peak = mix(white, curve.x, intensity);
    float saturation = mix(1.0, params.itm_saturation, intensity);
    vec3 chroma = (linear / y - 1.0) * mapped;
    // Keep the mapped luminance and color direction when any channel would
    // leave the BT.2020 cube. A zero excursion puts no bound on saturation.
    vec3 lower = mapped / max(-chroma, vec3(1e-10));
    vec3 upper = max(peak - mapped, 0.0) / max(chroma, vec3(1e-10));
    bvec3 positive = greaterThan(chroma, vec3(0.0));
    vec3 limit = mix(lower, upper, positive);
    limit = mix(limit, vec3(1e20), equal(chroma, vec3(0.0)));
    saturation = min(saturation, min(limit.r, min(limit.g, limit.b)));
    vec3 nits = clamp(vec3(mapped) + chroma * saturation, 0.0, peak);
    // Set the limiting channel exactly to its boundary. Cancellation of two
    // large terms can leave a small positive black that PQ makes visible.
    nits = mix(nits, mix(vec3(0.0), vec3(peak), positive), equal(limit, vec3(saturation)));
    return nits;
}
