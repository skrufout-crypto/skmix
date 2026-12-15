// Input offsets and row pitches are in bytes, independent of GPU texture pitch.
struct Input {
    format: u32,
    matrix601: u32,
    full: u32,
    stride: u32,
    offset: u32,
    uv_stride: u32,
    uv_offset: u32,
    reserved: u32,
}
@group(0) @binding(0) var<storage, read> raw: array<u32>;
@group(0) @binding(1) var<uniform> src: Input;
@group(0) @binding(2) var rgba: texture_storage_2d<rgba16float, write>;

fn byte_at(address: u32) -> u32 {
    return (raw[address >> 2u] >> ((address & 3u) * 8u)) & 255u;
}

fn word_at(address: u32) -> u32 {
    let i = address >> 2u;
    let low = raw[i];
    let shift = (address & 3u) * 8u;
    if shift == 0u { return low; }
    return (low >> shift) | (raw[i + 1u] << (32u - shift));
}

fn component(base: u32, n: u32) -> u32 {
    return (word_at(base + (n / 3u) * 4u) >> ((n % 3u) * 10u)) & 1023u;
}

// Each 16-byte group has 12 samples: Cb0 Y0 Cr0 | Y1 Cb2 Y2 |
// Cr2 Y3 Cb4 | Y4 Cr4 Y5. Top two bits of each word are ignored.
fn v210(row: u32, x: u32) -> vec3<u32> {
    let base = row + (x / 6u) * 16u;
    let k = x % 6u;
    let cb = (k / 2u) * 4u;
    return vec3<u32>(component(base, 2u * k + 1u),
                     component(base, cb), component(base, cb + 2u));
}

fn rgb(yuv: vec3<u32>, ten: bool) -> vec3<f32> {
    let unit = select(1.0, 4.0, ten);
    let max_code = select(255.0, 1023.0, ten);
    let full = src.full != 0u;
    let y = (f32(yuv.x) - select(16.0 * unit, 0.0, full)) /
            select(219.0 * unit, max_code, full);
    let c = (vec2<f32>(yuv.yz) - 128.0 * unit) / select(224.0 * unit, max_code, full);
    let kr = select(0.2126, 0.299, src.matrix601 != 0u);
    let kb = select(0.0722, 0.114, src.matrix601 != 0u);
    let r = y + (2.0 - 2.0 * kr) * c.y;
    let b = y + (2.0 - 2.0 * kb) * c.x;
    let g = (y - kr * r - kb * b) / (1.0 - kr - kb);
    // Keep headroom and footroom until final broadcast quantization.
    return vec3<f32>(r, g, b);
}

fn unpack(p: vec2<u32>) -> vec3<f32> {
    let row = src.offset + src.stride * p.y;
    if src.format == 0u {
        let uv = src.uv_offset + src.uv_stride * (p.y / 2u) + (p.x & ~1u);
        return rgb(vec3<u32>(byte_at(row + p.x), byte_at(uv), byte_at(uv + 1u)), false);
    }
    if src.format == 5u {
        return rgb(v210(row, p.x), true);
    }
    if src.format < 3u {
        let pair = word_at(row + (p.x / 2u) * 4u);
        let odd = (p.x & 1u) * 16u;
        if src.format == 1u {
            return rgb(vec3<u32>((pair >> (8u + odd)) & 255u, pair & 255u,
                                 (pair >> 16u) & 255u), false);
        }
        return rgb(vec3<u32>((pair >> odd) & 255u, (pair >> 8u) & 255u, pair >> 24u), false);
    }
    let word = word_at(row + p.x * 4u);
    let bytes = vec3<f32>(f32(word & 255u), f32((word >> 8u) & 255u), f32((word >> 16u) & 255u));
    let color = select(bytes, bytes.bgr, src.format == 3u);
    return select((color - 16.0) / 219.0, color / 255.0, src.full != 0u);
}

@compute @workgroup_size(8, 8)
fn decode(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(rgba)) { return; }
    textureStore(rgba, id.xy, vec4<f32>(unpack(id.xy), 1.0));
}
