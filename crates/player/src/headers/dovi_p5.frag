// One Dolby Vision Profile 5 pixel: the decoder's own codes to non-linear BT.2020 PQ.
// The same steps as P5Params::to_bt2020_pq; P5Params::uniforms fills the arrays.
// The caller puts the version, extensions, precision and `vec3 codes()` (full range, 0..1) before this text.
uniform vec4 u_inner[6];   // inner pivots, 8 floats a component; unused ones are huge
uniform vec4 u_piece[24];  // 8 a component: c0, c1, c2, MMR order (0: polynomial)
uniform vec4 u_mmr[144];   // 6 a piece: 2 an order
uniform vec4 u_range[3];   // first and last pivot
uniform float u_scale;     // largest code / code range
uniform vec3 u_offset;
uniform mat3 u_ipt_to_lms;
uniform mat3 u_lms_to_rgb;
out vec4 o_color;

float reshape(int c, vec3 sig) {
    float s = sig[c];
    int piece = c * 8;
    // Pivots are whole codes: a code on one must not round into the piece below. A code step is 1e-3.
    for (int k = 0; k < 7; k++) {
        if (s >= u_inner[c * 2 + k / 4][k % 4] - 1e-5) piece++;
    }
    vec4 p = u_piece[piece];
    int orders = int(p.w);
    float v;
    if (orders == 0) {
        v = (p.z * s + p.y) * s + p.x;
    } else {
        v = p.x;
        vec3 pairs = vec3(sig.x * sig.y, sig.x * sig.z, sig.y * sig.z);
        float triple = pairs.x * sig.z;
        vec3 a = vec3(1.0);
        vec3 b = vec3(1.0);
        float t = 1.0;
        for (int o = 0; o < orders; o++) {
            a *= sig;
            b *= pairs;
            t *= triple;
            vec4 m0 = u_mmr[piece * 6 + o * 2];
            vec4 m1 = u_mmr[piece * 6 + o * 2 + 1];
            v += dot(m0.xyz, a) + dot(vec3(m0.w, m1.xy), b) + m1.z * t;
        }
    }
    return clamp(v, u_range[c].x, u_range[c].y);
}

const float M1 = 2610.0 / 16384.0;
const float M2 = 2523.0 / 32.0;
const float C1 = 3424.0 / 4096.0;
const float C2 = 2413.0 / 128.0;
const float C3 = 2392.0 / 128.0;

vec3 pq_to_linear(vec3 x) {
    vec3 p = pow(max(x, 0.0), vec3(1.0 / M2));
    return pow(max(p - C1, 0.0) / (C2 - C3 * p), vec3(1.0 / M1));
}

vec3 linear_to_pq(vec3 y) {
    vec3 p = pow(y, vec3(M1));
    return pow((C1 + C2 * p) / (1.0 + C3 * p), vec3(M2));
}

void main() {
    vec3 sig = codes() * u_scale;
    vec3 ipt = vec3(reshape(0, sig), reshape(1, sig), reshape(2, sig)) - u_offset;
    vec3 rgb = u_lms_to_rgb * pq_to_linear(u_ipt_to_lms * ipt);
    o_color = vec4(linear_to_pq(clamp(rgb, 0.0, 1.0)), 1.0);
}
