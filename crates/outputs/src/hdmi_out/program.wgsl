// Mixer RGBA16F contains full-range, *encoded* R'G'B' values. Preserve
// those code values even if a platform only offers an sRGB attachment.
struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn triangle(@builtin(vertex_index) n: u32) -> Vertex {
    let uv = vec2<f32>(f32((n << 1u) & 2u), f32(n & 2u));
    let xy = uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0);
    return Vertex(vec4<f32>(xy, 0.0, 1.0), uv);
}

@group(0) @binding(0) var program: texture_2d<f32>;
@group(0) @binding(1) var picture_sampler: sampler;

fn rgb(v: Vertex) -> vec3<f32> {
    return saturate(textureSample(program, picture_sampler, v.uv).rgb);
}

@fragment
fn encoded_out(v: Vertex) -> @location(0) vec4<f32> {
    return vec4<f32>(rgb(v), 1.0);
}

@fragment
fn linear_out(v: Vertex) -> @location(0) vec4<f32> {
    let c = rgb(v);
    let hi = pow((c + 0.055) / 1.055, vec3<f32>(2.4));
    let linear = select(hi, c / 12.92, c <= vec3<f32>(0.04045));
    return vec4<f32>(linear, 1.0);
}
