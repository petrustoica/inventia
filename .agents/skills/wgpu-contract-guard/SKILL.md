---
name: wgpu-contract-guard
description: Enforces WebGPU pipeline safety, 16-byte WGSL host-shareable alignment, reversed-Z dual-pass rendering, and visual overlays in inventia-render.
---

# wgpu Contract Guard

## Verified Invariants (`crates/render`, `crates/math`)

1. **Host-Device POD Struct 16-Byte Alignment**:
   - Every Rust struct shared with WGSL (`shaders.wgsl`, `instanced.wgsl`) derives `#[repr(C)]`, `bytemuck::Pod`, and `bytemuck::Zeroable`, avoids bare `[f32; 3]`/`Vec3` fields, and enforces compile-time size assertions:
     - `GpuMeshVertex`: `48 B` (`pos_field: [f32; 4]`, `normal_face: [f32; 4]`, `color: [f32; 4]`)
     - `GpuLineVertex`: `32 B` (`pos_id: [f32; 4]`, `color: [f32; 4]`)
     - `GpuPointSprite`: `48 B` (`pos_radius: [f32; 4]`, `fill: [f32; 4]`, `outline: [f32; 4]`)
     - `GpuCameraUniform`: `128 B` (`view_proj: [[f32; 4]; 4]`, `eye_hover: [f32; 4]`, `selection_params: [f32; 4]`, `section_plane: [f32; 4]`, `viewport: [f32; 4]`)
     - `GpuSceneVertex`: `32 B`, `GpuEdgeVertex`: `16 B`, `GpuInstanceRecord`: `96 B`, `GpuSelectionUniform`: `2064 B`, `GpuHighlightUniform`: `32 B`
2. **Reversed-Z Depth & Multi-Pass Draw Order (`pipeline.rs`, `lib.rs`)**:
   - Uses `TextureFormat::Depth32Float` cleared to `DEPTH_CLEAR = 0.0` with `CompareFunction::GreaterEqual` (near = `1.0`, far = `0.0`).
   - Opaque triangle pipelines (`inventia_opaque_mesh`, `inventia_instanced_opaque`) use negative `FACE_DEPTH_BIAS` (`constant: -2`, `slope_scale: -1.5`, `cull_mode: None`) to push faces away from near, while edge/line/point shaders pull clip Z toward near (`min(clip.z * (1.0 + bias), clip.w)`).
   - Pass order in `CadViewportRenderer::render_ex`: instanced opaque -> overlay opaque -> instanced edges -> overlay lines -> instanced alpha -> overlay alpha -> overlay point sprites (4x MSAA when supported by surface format).
3. **Shader Sentinels & Mirrored Instances**:
   - `face_id == 0` / `local_id == 0` disables selection/hover highlights and section-plane clipping (and `face_id == 0 && alpha < 0.999` in `shaders.wgsl` bypasses lighting for flat datum/sketch cards). Section caps use `face_id = 899_999`.
   - Mirrored instances (`det < 0`) set `ids.w = 1` in `GpuInstanceRecord` so `instanced.wgsl` flips `front_facing`.
4. **Active Sketch DOF Colors (`sketch_render.rs`)**:
   - `UnderConstrained`: curves `[0.18, 0.58, 0.98, 1.0]` (user points `[0.20, 0.65, 1.0, 1.0]`)
   - `FullyConstrained`: `[0.07, 0.09, 0.12, 1.0]`
   - `OverConstrained`: `[0.95, 0.22, 0.22, 1.0]`
