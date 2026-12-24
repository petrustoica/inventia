# `inventia-render`

`wgpu` CAD viewport renderer (`#![forbid(unsafe_code)]`): reversed-Z 4x MSAA `CadViewportRenderer`, `+Z`-up `OrbitCamera`, retained instanced part scene (`RetainedScene` on the CPU, `GpuScene` arenas on the GPU), dynamic overlays (sketches, datums, gizmos, previews, section caps, simulation results), BVH acceleration and CPU `f64` picking. It draws and picks only; it never talks to the server.

## Parts
- **[Part 1: Pipeline, Camera & Retained GPU Scene](./docs/pipeline-and-scene/README.md)**: `lib.rs`, `pipeline.rs`, `camera.rs`, `bvh.rs`, `scene_cache.rs`, `scene_gpu.rs`, `shaders.wgsl`, `instanced.wgsl`, `composite.wgsl` (frame cache blit).
- **[Part 2: Overlays, Sketch & Simulation Rendering, Picking](./docs/overlays-and-picking/README.md)**: `scene_builder.rs`, `sketch_render.rs`, `sim_render.rs`, `picking.rs`, `scene_pick.rs`.

## Module map (`src/`)
| File | Role |
| :--- | :--- |
| `lib.rs` | `CadViewportRenderer`, `SectionViewConfig`, `FramePath`, frame cache, draw order; crate re-exports |
| `pipeline.rs` (`pub(crate)`) | depth constants, overlay mesh / line / point pipelines, MSAA attachments, composite pipeline |
| `camera.rs` | `OrbitCamera` projection, navigation, `screen_ray`, fit-to-bounds |
| `scene_cache.rs` | `RetainedScene` (worker ingestion, slots, selection keys), `CpuMesh`, host-shared scene structs |
| `scene_gpu.rs` | `GpuScene` arenas (`RangeAllocator`), instance buffer, frustum culling, edge LOD, draw runs |
| `bvh.rs` | generic `f64`-exact `Bvh` (ray, any-hit, cone) used by meshes and the pick TLAS |
| `scene_builder.rs` | `BuiltGpuGeometry` and `build_dynamic_overlay` |
| `sketch_render.rs` | sketch curves / points / regions / dimensions / constraint badges |
| `sim_render.rs` | simulation result meshes, legend, mesh preview, fixture / load glyphs |
| `scene_pick.rs` | `PickScene` two-level BVH picking and box selection |
| `picking.rs` | brute-force / analytic pickers (B-rep, datums, sketches, gizmo, mate references) |

## How the parts connect
- `CadViewportRenderer` (`lib.rs`) owns a `GpuScene` fed by `sync_retained_scene` from a client-owned `RetainedScene`, plus one dynamic overlay (`BuiltGpuGeometry`) replaced by `upload_dynamic_overlay`.
- `RetainedScene::sync` turns `DrawableDesc`s into instance slots, builds per-mesh `CpuMesh` (triangle / segment / vertex `Bvh`s) on worker threads, and lazily caches a `PickScene` per scene revision (`pick_scene`).
- `PickScene::build_section_caps` uses the same `CpuMesh` geometry to emit section cap triangles; the caller passes them into `build_dynamic_overlay`.
- `sim_render.rs` emits `BuiltGpuGeometry` too: the client merges it into the overlay with `BuiltGpuGeometry::append`; no extra pipeline or GPU struct exists for simulation.
- `OrbitCamera` supplies `view_proj` for drawing and `screen_ray` (`f64`) for every picker; `draw_camera` fills `OrbitCamera::scene_bounds` so the ortho depth slab fits what is drawn.

## Crate-wide rules
- Reversed-Z: `Depth32Float`, clear `0.0`, `GreaterEqual`; opaque faces use `FACE_DEPTH_BIAS` (`-2`, `-1.5`). MSAA is 4x when the colour format supports it, else 1x. Details: Part 1.
- Host-shared WGSL structs are `#[repr(C)]` + `Pod` + `Zeroable`, built from `[f32; 4]` / `[u32; 4]` lanes (never a bare `[f32; 3]` in a uniform / storage / vertex struct), with `const _: () = assert!(...)` size checks (multiple of 16). Exact sizes are listed in Part 1.
- Overlay `face_id` / instanced `local_id` sentinels (`0`, `899_998`, `899_999`, `>= 900_000`) decide lighting and section clipping; see Part 1 (shaders) and Part 2 (emitters).
- `+Z` up, millimetres; picking runs in `f64`.

## Dependencies and dependents
- Depends on: `inventia-math` (GPU POD types `GpuCameraUniform` / `GpuMeshVertex` / `GpuLineVertex` / `GpuPointSprite`, `Aabb3`, `PlaneFrame3`, `MateFrame`), `inventia-protocol` without its `net` feature (`BRepSceneMesh`, `PartBody`, `SketchData`, `SimBodyResult`, `SimulationDef`, `SimMeshPreview`), `glam`, `wgpu`, `bytemuck`, `log`, `web-time` (`Instant` for the timing stats: `std::time::Instant` panics in browsers; on native it is the same type); dev: `pollster`.
- Builds for `wasm32-unknown-unknown` (`cargo check --target wasm32-unknown-unknown -p inventia-render`) and is used by `apps/web` on WebGPU and on the WebGL2 fallback: shaders use uniforms and vertex buffers only (no storage buffers), draws use base vertex 0. In a browser create the scene with `RetainedScene::new_synchronous()` (no worker threads).
- Used by: `inventia-client` (`apps/desktop`, the only runtime user) and `inventia-server` (dev-dependency for `apps/server/tests/assembly_sketch_import.rs`).

## Tests
```powershell
cargo test -p inventia-render
```
Unit tests live next to the code (`lib.rs`: WGSL naga validation of all three shaders and struct sizes; `bvh.rs`, `scene_builder.rs`, `sketch_render.rs`, ...). Integration tests in `tests/`: `gpu_render.rs` (headless pixel tests), `scene_tests.rs` (overlay, retained scene, picking), `sim_render_tests.rs` (simulation display); each part lists what it covers.
