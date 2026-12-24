// Frame cache composite: copies the cached, resolved 3D frame onto the target with a
// fullscreen triangle. No sampler: texel-exact `textureLoad`, so the composite equals the
// frame it reuses.

@group(0) @binding(0)
var frame_tex: texture_2d<f32>;

@vertex
fn vs_composite(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4<f32> {
    // (-1, -1), (3, -1), (-1, 3): covers the viewport.
    let x = f32((vi << 1u) & 2u) * 2.0 - 1.0;
    let y = f32(vi & 2u) * 2.0 - 1.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

@fragment
fn fs_composite(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(frame_tex, vec2<i32>(floor(pos.xy)), 0);
}
