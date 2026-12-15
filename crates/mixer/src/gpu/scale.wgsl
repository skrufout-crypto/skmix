// Fixed pitch polyphase kernels shared with the CPU backend. Every coefficient
// record contains the first source index, live tap count and padded f32 weights.
@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var<storage, read> table: array<u32>;
@group(0) @binding(2) var dest: texture_storage_2d<rgba16float, write>;

fn filter_pixel(p: vec2<u32>, y_axis: bool) -> vec4<f32> {
    let index = 5u + select(p.x, p.y, y_axis) * table[4];
    let first = table[index];
    let count = table[index + 1u];
    // Interpolate differences relative to one tap so a constant input is
    // reproduced exactly, even after f32 table rounding and half-float stores.
    let ref_pos = select(vec2<u32>(first, p.y), vec2<u32>(p.x, first), y_axis);
    let anchor = textureLoad(source, ref_pos, 0).rgb;
    var accum = vec3<f32>(0.0);
    for (var k = 1u; k < count; k++) {
        let pos = select(vec2<u32>(first + k, p.y), vec2<u32>(p.x, first + k), y_axis);
        let w = bitcast<f32>(table[index + 2u + k]);
        accum += (textureLoad(source, pos, 0).rgb - anchor) * w;
    }
    return vec4<f32>(anchor + accum, 1.0);
}

@compute @workgroup_size(8, 8)
fn horizontal(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(dest)) { return; }
    textureStore(dest, id.xy, filter_pixel(id.xy, false));
}

@compute @workgroup_size(8, 8)
fn vertical(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(dest)) { return; }
    let p = id.xy - vec2<u32>(table[0], table[1]);
    var color = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    if all(p < vec2<u32>(table[2], table[3])) {
        color = filter_pixel(p, true);
    }
    textureStore(dest, id.xy, color);
}
