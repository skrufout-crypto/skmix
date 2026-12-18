// A work item owns a 4x2 luma tile and its complete output words, including
// two UV pairs. No atomics or overlapping writes between tiles.
@group(0) @binding(0) var program: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;

const Y_PITCH = 512u; // 2048 bytes, 256-byte alignment
const UV_BASE = Y_PITCH * 1080u;
const PACKED_BASE = UV_BASE + Y_PITCH * 540u;
const PACKED_PITCH = 960u; // 3840 bytes

fn yuv(x: u32, y: u32) -> vec3<f32> {
    let c = textureLoad(program, vec2<u32>(x, y), 0).rgb;
    let luma = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    return vec3<f32>(16.0 + luma * 219.0,
                     128.0 + (c.b - luma) * (112.0 / 0.9278),
                     128.0 + (c.r - luma) * (112.0 / 0.7874));
}

// Centered Bayer 4x4. Applied on each plane's own sampling lattice.
fn threshold(x: u32, y: u32, ordered: bool) -> f32 {
    if !ordered { return 0.5; }
    let t = x ^ y;
    let rank = ((t & 1u) << 3u) | ((y & 1u) << 2u) | (t & 2u) | ((y & 2u) >> 1u);
    return (f32(rank) + 0.5) / 16.0;
}

fn y_pair(a: f32, b: f32, x: u32, y: u32, ordered: bool) -> u32 {
    let first = u32(clamp(a + threshold(x, y, ordered), 16.0, 235.0));
    let second = u32(clamp(b + threshold(x + 1u, y, ordered), 16.0, 235.0));
    return first | (second << 8u);
}

fn uv(c: vec2<f32>, x: u32, y: u32, ordered: bool) -> u32 {
    let result = vec2<u32>(clamp(c + threshold(x, y, ordered), vec2<f32>(16.0), vec2<f32>(240.0)));
    return result.x | (result.y << 8u);
}

fn interleave(chroma: u32, luma: u32) -> u32 {
    return (chroma & 255u) | ((luma & 255u) << 8u) |
           ((chroma & 65280u) << 8u) | ((luma & 65280u) << 16u);
}

fn tile(x: u32, y: u32, pair_output: bool, ordered: bool) -> vec3<u32> {
    let a = yuv(x, y);
    let b = yuv(x + 1u, y);
    let c = yuv(x, y + 1u);
    let d = yuv(x + 1u, y + 1u);
    let upper = y_pair(a.x, b.x, x, y, ordered);
    let lower = y_pair(c.x, d.x, x, y + 1u, ordered);
    let top = (a.yz + b.yz) * 0.5;
    let bottom = (c.yz + d.yz) * 0.5;
    if pair_output {
        let index = PACKED_BASE + PACKED_PITCH * y + x / 2u;
        // Raw UYVY feeds always retain the original ordered conversion.
        dst[index] = interleave(uv(top, x / 2u, y, true), y_pair(a.x, b.x, x, y, true));
        dst[index + PACKED_PITCH] = interleave(uv(bottom, x / 2u, y + 1u, true), y_pair(c.x, d.x, x, y + 1u, true));
    }
    let chroma = uv((top + bottom) * 0.5, x / 2u, y / 2u, ordered);
    return vec3<u32>(upper, lower, chroma);
}

fn encode(id: vec2<u32>, pair_output: bool, ordered: bool) {
    let x = id.x * 4u;
    let y = id.y * 2u;
    if x >= 1920u || y >= 1080u { return; }
    let left = tile(x, y, pair_output, ordered);
    let right = tile(x + 2u, y, pair_output, ordered);
    let word = left | (right << vec3<u32>(16u));
    dst[y * Y_PITCH + id.x] = word.x;
    dst[(y + 1u) * Y_PITCH + id.x] = word.y;
    dst[UV_BASE + id.y * Y_PITCH + id.x] = word.z;
}

@compute @workgroup_size(8, 8)
fn nv12(@builtin(global_invocation_id) id: vec3<u32>) {
    encode(id.xy, false, true);
}

@compute @workgroup_size(8, 8)
fn nv12_uyvy(@builtin(global_invocation_id) id: vec3<u32>) {
    encode(id.xy, true, true);
}

@compute @workgroup_size(8, 8)
fn nv12_off(@builtin(global_invocation_id) id: vec3<u32>) {
    encode(id.xy, false, false);
}

@compute @workgroup_size(8, 8)
fn nv12_uyvy_off(@builtin(global_invocation_id) id: vec3<u32>) {
    encode(id.xy, true, false);
}
