// GPU present shader: YUV420p/NV12 sampling, YUV -> RGB, HDR tone mapping.
//
// One graphics pipeline is used for both pixel formats; `params.flags.z`
// selects the chroma layout. The vertex stage emits a fullscreen triangle and
// a UV that maps (0,0) to the top-left of the source texture.

struct Params {
    // SDR fixed-point rows in 0..255 units: [y_scale, u_coeff, v_coeff, offset].
    row_r: vec4<f32>,
    row_g: vec4<f32>,
    row_b: vec4<f32>,
    // HDR normalization: y = y_sample * x + y, c = c_sample * z + w.
    hdr_norm: vec4<f32>,
    // HDR matrix coefficients: [kr, kg, kb, 0].
    hdr_coeffs: vec4<f32>,
    // [transfer (0=SDR,1=HDR10,2=HLG), tone_mode (0=Bt2390,1=Clip),
    //  format (0=YUV420p,1=NV12), gamut2020 (0/1)].
    flags: vec4<u32>,
    // [output_linear (0 = sRGB-encode for a UNORM target, 1 = leave linear for
    //  an *_SRGB target that encodes in hardware), 0, 0, 0].
    output: vec4<u32>,
    // HDR tone-mapping source peak in cd/m2 (MaxCLL or mastering display
    // peak from frame side data; 1000 fallback). Only x is used.
    hdr_peak: vec4<f32>,
};

@group(0) @binding(0) var tex_y: texture_2d<f32>;
@group(0) @binding(1) var tex_u: texture_2d<f32>;
@group(0) @binding(2) var tex_v: texture_2d<f32>;
@group(0) @binding(3) var samp: sampler;

var<push_constant> params: Params;

struct VSOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VSOut {
    // (0,0), (2,0), (0,2) -> fullscreen triangle; y is flipped so that the
    // first vertex lands at the top-left of the viewport after Vulkan's
    // coordinate adjustment.
    let x = f32((index << 1u) & 2u);
    let y = f32(index & 2u);

    var out: VSOut;
    out.position = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    out.uv = vec2<f32>(x, y);
    return out;
}

const TONE_MAP_TARGET_PEAK_NITS: f32 = 203.0;

fn srgb_encode(linear_in: f32) -> f32 {
    let linear = clamp(linear_in, 0.0, 1.0);
    if (linear <= 0.0031308) {
        return linear * 12.92;
    }
    return 1.055 * pow(linear, 1.0 / 2.4) - 0.055;
}

fn srgb_decode(encoded_in: f32) -> f32 {
    let encoded = clamp(encoded_in, 0.0, 1.0);
    if (encoded <= 0.04045) {
        return encoded / 12.92;
    }
    return pow((encoded + 0.055) / 1.055, 2.4);
}

fn pq_oetf(nits: f32) -> f32 {
    let m1 = 2610.0 / 16384.0;
    let m2 = 2523.0 / 4096.0 * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = 2413.0 / 4096.0 * 32.0;
    let c3 = 2392.0 / 4096.0 * 32.0;

    let y = clamp(nits / 10000.0, 0.0, 1.0);
    let yp = pow(y, m1);
    return pow((c1 + c2 * yp) / (1.0 + c3 * yp), m2);
}

fn pq_eotf(signal_in: f32) -> f32 {
    let m1_inv = 16384.0 / 2610.0;
    let m2_inv = 4096.0 / (2523.0 * 128.0);
    let c1 = 3424.0 / 4096.0;
    let c2 = 2413.0 / 4096.0 * 32.0;
    let c3 = 2392.0 / 4096.0 * 32.0;

    let signal = clamp(signal_in, 0.0, 1.0);
    let xp = pow(signal, m2_inv);
    let num = max(xp - c1, 0.0);
    let den = max(c2 - c3 * xp, 1e-9);
    return 10000.0 * pow(num / den, m1_inv);
}

fn hlg_inverse_oetf(signal_in: f32) -> f32 {
    let a = 0.17883277;
    let b = 0.28466892;
    let c = 0.55991073;

    let e = clamp(signal_in, 0.0, 1.0);
    if (e <= 0.5) {
        return (e * e) / 3.0;
    }
    return (exp((e - c) / a) + b) / 12.0;
}

fn bt2390_luma_scale(luma_nits: f32, source_peak: f32) -> f32 {
    let src_norm = pq_oetf(source_peak);
    let max_lum = pq_oetf(TONE_MAP_TARGET_PEAK_NITS) / src_norm;
    let knee = 1.5 * max_lum - 0.5;
    let yp = pq_oetf(luma_nits) / src_norm;
    if (yp <= 0.0 || yp <= knee || knee >= 1.0) {
        return 1.0;
    }

    let t = (yp - knee) / (1.0 - knee);
    let t2 = t * t;
    let t3 = t2 * t;
    let p = (2.0 * t3 - 3.0 * t2 + 1.0) * knee
        + (t3 - 2.0 * t2 + t) * (1.0 - knee)
        + (-2.0 * t3 + 3.0 * t2) * max_lum;
    return p / yp;
}

fn bt2390_tone_map(rgb_nits: vec3<f32>, source_peak: f32) -> vec3<f32> {
    let luma = 0.2627 * rgb_nits.r + 0.6780 * rgb_nits.g + 0.0593 * rgb_nits.b;
    let scale = bt2390_luma_scale(luma, source_peak);
    return vec3<f32>(
        pq_eotf(pq_oetf(rgb_nits.r) * scale),
        pq_eotf(pq_oetf(rgb_nits.g) * scale),
        pq_eotf(pq_oetf(rgb_nits.b) * scale),
    );
}

fn sdr_color(y8: f32, u8: f32, v8: f32) -> vec3<f32> {
    let input = vec3<f32>(y8, u8 - 128.0, v8 - 128.0);
    let r = dot(params.row_r.xyz, input) + params.row_r.w;
    let g = dot(params.row_g.xyz, input) + params.row_g.w;
    let b = dot(params.row_b.xyz, input) + params.row_b.w;
    return clamp(vec3<f32>(r, g, b) / 255.0, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn hdr_color(y_sample: f32, u_sample: f32, v_sample: f32) -> vec3<f32> {
    let yf = y_sample * params.hdr_norm.x + params.hdr_norm.y;
    let cb = u_sample * params.hdr_norm.z + params.hdr_norm.w;
    let cr = v_sample * params.hdr_norm.z + params.hdr_norm.w;

    let kr = params.hdr_coeffs.x;
    let kg = params.hdr_coeffs.y;
    let kb = params.hdr_coeffs.z;

    let red_signal = yf + 2.0 * (1.0 - kr) * cr;
    let green_signal = yf - (2.0 * kr * (1.0 - kr) / kg) * cr
        - (2.0 * kb * (1.0 - kb) / kg) * cb;
    let blue_signal = yf + 2.0 * (1.0 - kb) * cb;

    var rgb_nits: vec3<f32>;
    let source_peak = max(params.hdr_peak.x, 1.0);
    if (params.flags.x == 1u) {
        // pq_eotf already returns cd/m2 (it includes the 10_000-nit scale).
        rgb_nits = vec3<f32>(
            pq_eotf(red_signal),
            pq_eotf(green_signal),
            pq_eotf(blue_signal),
        );
    } else {
        let rs = hlg_inverse_oetf(red_signal);
        let gs = hlg_inverse_oetf(green_signal);
        let bs = hlg_inverse_oetf(blue_signal);
        let scene_luma = 0.2627 * rs + 0.6780 * gs + 0.0593 * bs;
        let ootf_scale = pow(scene_luma, 0.2) * source_peak;
        rgb_nits = vec3<f32>(rs, gs, bs) * ootf_scale;
    }

    let toned = bt2390_tone_map(rgb_nits, source_peak);
    var linear_rgb = max(toned / TONE_MAP_TARGET_PEAK_NITS, vec3<f32>(0.0));

    if (params.flags.w == 1u) {
        let r = 1.6605 * linear_rgb.r - 0.5876 * linear_rgb.g - 0.0728 * linear_rgb.b;
        let g = -0.1246 * linear_rgb.r + 1.1329 * linear_rgb.g - 0.0083 * linear_rgb.b;
        let b = -0.0181 * linear_rgb.r - 0.1006 * linear_rgb.g + 1.1187 * linear_rgb.b;
        linear_rgb = max(vec3<f32>(r, g, b), vec3<f32>(0.0));
    }

    return linear_rgb;
}

@fragment
fn fs_main(in: VSOut) -> @location(0) vec4<f32> {
    let y = textureSample(tex_y, samp, in.uv).r;
    let uc = textureSample(tex_u, samp, in.uv);
    let planar_v = textureSample(tex_v, samp, in.uv).r;

    let is_nv12 = params.flags.z == 1u;
    let u = uc.r;
    let v = select(planar_v, uc.g, is_nv12);
    let linear_output = params.output.x == 1u;

    var rgb: vec3<f32>;
    if (params.flags.x == 0u || params.flags.y == 1u) {
        // SDR samples are already display-encoded; for an sRGB target we must
        // return linear so the hardware encoder reproduces the same values.
        let display = sdr_color(y * 255.0, u * 255.0, v * 255.0);
        if (linear_output) {
            rgb = vec3<f32>(
                srgb_decode(display.r),
                srgb_decode(display.g),
                srgb_decode(display.b),
            );
        } else {
            rgb = display;
        }
    } else {
        let linear = hdr_color(y, u, v);
        if (linear_output) {
            rgb = linear;
        } else {
            rgb = vec3<f32>(
                srgb_encode(linear.r),
                srgb_encode(linear.g),
                srgb_encode(linear.b),
            );
        }
    }

    return vec4<f32>(rgb, 1.0);
}
