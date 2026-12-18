// The selected Program view aliases an input. Preserve the first tick of
// each pair even when the next upload overwrites that same input in place.
@group(0) @binding(0) var current: texture_2d<f32>;
@group(0) @binding(1) var result: texture_storage_2d<rgba16float, write>;
@group(0) @binding(2) var previous: texture_2d<f32>;

@compute @workgroup_size(8, 8)
fn remember(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(current)) { return; }
    textureStore(result, id.xy, textureLoad(current, id.xy, 0));
}

// Average both RGBA16F samples before conversion to Y'CbCr, chroma
// subsampling, optional Bayer dithering and final NV12 quantization.
@compute @workgroup_size(8, 8)
fn average(@builtin(global_invocation_id) id: vec3<u32>) {
    if any(id.xy >= textureDimensions(current)) { return; }
    let a = textureLoad(previous, id.xy, 0);
    let b = textureLoad(current, id.xy, 0);
    textureStore(result, id.xy, (a + b) * 0.5);
}
