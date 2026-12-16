// The mixer stores nonlinear RGB in RGBA16F. egui's image material would
// apply a second transfer curve, so sample its registered texture directly.
struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var bilinear: sampler;

@vertex
fn quad(@builtin(vertex_index) n: u32) -> Vertex {
    let uv = vec2f(f32((n << 1u) & 2u), f32(n & 2u));
    return Vertex(vec4f(uv * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0), 0.0, 1.0), uv);
}

@fragment
fn encoded(v: Vertex) -> @location(0) vec4f {
    return vec4f(saturate(textureSample(source, bilinear, v.uv).rgb), 1.0);
}

@fragment
fn linear(v: Vertex) -> @location(0) vec4f {
    let code = saturate(textureSample(source, bilinear, v.uv).rgb);
    let hi = pow((code + 0.055) / 1.055, vec3f(2.4));
    return vec4f(select(hi, code / 12.92, code <= vec3f(0.04045)), 1.0);
}
