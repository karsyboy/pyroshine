// Display-referred BT.2020 in units of the 1,000 cd/m² reference peak.
// The encoder accepts HDR10/scRGB captures and SDR service surfaces.
bool output_hlg() {
    return color_mode() >= 8u;
}

vec3 srgb_to_hlg_display(vec3 rgb) {
    return bt709_to_bt2020(srgb_to_linear(rgb)) * (params.sdr_white_nits / 1000.0);
}

vec3 source_to_hlg_display(vec3 rgb) {
    if (params.color_space == 9u) {
        // ST 2084 EOTF. Its normalized output is relative to 10,000 nits.
        vec3 p = pow(clamp(rgb, 0.0, 1.0), vec3(1.0 / PQ_M2));
        return 10.0 * pow(max(p - PQ_C1, 0.0) / (PQ_C2 - PQ_C3 * p), vec3(1.0 / PQ_M1));
    }
    if (params.color_space == 10u)
        return bt709_to_bt2020(rgb) * (80.0 / 1000.0);
    uint mode = color_mode();
    vec3 linear;
    if (mode == 11u || mode == 12u || mode >= 14u) {
        float gamma = (mode == 11u || mode == 14u) ? 2.2 : 2.4;
        linear = pow(clamp(rgb, 0.0, 1.0), vec3(gamma));
    } else {
        linear = srgb_to_linear(rgb);
    }
    linear = bt709_to_bt2020(linear);
    if (mode >= 13u)
        return auto_hdr_display(linear) / 1000.0;
    return linear * (params.sdr_white_nits / 1000.0);
}

vec3 display_to_hlg(vec3 rgb, out vec3 scene) {
    // Invert the BT.2100 OOTF (system gamma 1.2, reference black zero),
    // then apply the HLG OETF. Clip out-of-gamut scene components at coding.
    rgb = max(rgb, 0.0);
    float y = dot(rgb, vec3(BT2020_KR, 1.0 - BT2020_KR - BT2020_KB, BT2020_KB));
    scene = y <= 0.0 ? vec3(0.0) : clamp(rgb * pow(y, 1.0 / 1.2 - 1.0), 0.0, 1.0);
    return mix(0.17883277 * log(max(12.0 * scene - 0.28466892, 1e-6)) + 0.55991073,
               sqrt(3.0 * scene), lessThanEqual(scene, vec3(1.0 / 12.0)));
}
