//! GPU side of the retained instanced scene: mesh arenas, instance buffer, culling and
//! draw-run generation.
//!
//! * Unique meshes live in a few large arena buffers (vertex 32 B, index u32, edge 16 B)
//!   sub-allocated with a first-fit free-list ([`RangeAllocator`]). Arena size is
//!   `min(device max_buffer_size, 128 MiB)`; meshes are pre-chunked on the worker so no
//!   chunk exceeds an arena, and every chunk uses chunk-local `u32` indices.
//! * Instance records are an instance-rate vertex buffer with stable slots grouped per
//!   mesh. A draw binds the slice of its instance run, so no `first_instance` /
//!   `base_vertex` support and no storage buffers in the vertex stage are required.
//! * Per frame, instances are frustum-culled on the CPU (world AABB vs 6 planes) and turned
//!   into contiguous runs per (mesh, pass). Edge lines of sub-pixel instances are skipped.

use std::collections::HashMap;

use glam::{Mat4, Vec4};
use inventia_math::Vec2;

use crate::camera::OrbitCamera;
use crate::pipeline::{DEPTH_COMPARE, DEPTH_FORMAT, FACE_DEPTH_BIAS};
use crate::scene_cache::{
    ChunkLimits, DrawGroup, GpuEdgeVertex, GpuHighlightUniform, GpuInstanceRecord, GpuSceneVertex, GpuSelectionUniform,
    InstanceHighlight, InstanceUpload, MeshKey, RetainedScene, SlotInfo,
};

const VERTEX_SIZE: u64 = core::mem::size_of::<GpuSceneVertex>() as u64;
const EDGE_VERTEX_SIZE: u64 = core::mem::size_of::<GpuEdgeVertex>() as u64;
const INDEX_SIZE: u64 = 4;
const RECORD_SIZE: u64 = core::mem::size_of::<GpuInstanceRecord>() as u64;
const ARENA_TARGET_BYTES: u64 = 128 << 20;
/// Culled gaps of at most this many slots are drawn anyway to keep run counts low.
const MAX_BRIDGED_GAP: u32 = 8;
/// Above this many runs per frame, culling is skipped (draw-call count stays bounded).
const MAX_RUNS_BEFORE_FALLBACK: usize = 4096;
/// Instances smaller than this (projected bounding-sphere radius in px) draw no edges.
const EDGE_LOD_RADIUS_PX: f32 = 1.5;

// ---------------------------------------------------------------------------------------------
// Range allocator
// ---------------------------------------------------------------------------------------------

/// First-fit allocator over `[0, capacity)` with coalescing frees.
#[derive(Clone, Debug)]
pub struct RangeAllocator {
    capacity: u64,
    /// Sorted, non-overlapping, non-adjacent free ranges `(start, len)`.
    free: Vec<(u64, u64)>,
}

impl RangeAllocator {
    pub fn new(capacity: u64) -> Self {
        Self { capacity, free: if capacity > 0 { vec![(0, capacity)] } else { Vec::new() } }
    }

    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn free_total(&self) -> u64 {
        self.free.iter().map(|f| f.1).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.free_total() == self.capacity
    }

    pub fn alloc(&mut self, len: u64) -> Option<u64> {
        if len == 0 {
            return None;
        }
        let i = self.free.iter().position(|f| f.1 >= len)?;
        let (start, flen) = self.free[i];
        if flen == len {
            self.free.remove(i);
        } else {
            self.free[i] = (start + len, flen - len);
        }
        Some(start)
    }

    pub fn free(&mut self, start: u64, len: u64) {
        if len == 0 || start + len > self.capacity {
            return;
        }
        let i = self.free.partition_point(|f| f.0 < start);
        self.free.insert(i, (start, len));
        // Merge with the next range.
        if i + 1 < self.free.len() && self.free[i].0 + self.free[i].1 == self.free[i + 1].0 {
            self.free[i].1 += self.free[i + 1].1;
            self.free.remove(i + 1);
        }
        // Merge with the previous range.
        if i > 0 && self.free[i - 1].0 + self.free[i - 1].1 == self.free[i].0 {
            self.free[i - 1].1 += self.free[i].1;
            self.free.remove(i);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Arenas & mesh allocations
// ---------------------------------------------------------------------------------------------

struct Arena {
    buffer: wgpu::Buffer,
    alloc: RangeAllocator,
}

#[derive(Copy, Clone, Debug)]
struct ChunkAlloc {
    vtx_arena: u32,
    vtx_off: u64,
    vtx_len: u64,
    idx_arena: u32,
    idx_off: u64,
    idx_len: u64,
}

#[derive(Copy, Clone, Debug)]
struct EdgeAlloc {
    arena: u32,
    off: u64,
    len: u64,
}

#[derive(Clone, Debug, Default)]
struct MeshAlloc {
    chunks: Vec<ChunkAlloc>,
    edges: Vec<EdgeAlloc>,
}

#[derive(Copy, Clone, Debug)]
enum ArenaKind {
    Vertex,
    Index,
    Edge,
}

struct ArenaSet {
    kind: ArenaKind,
    elem_size: u64,
    capacity_elems: u64,
    arenas: Vec<Option<Arena>>,
}

impl ArenaSet {
    fn new(kind: ArenaKind, elem_size: u64, capacity_elems: u64) -> Self {
        Self { kind, elem_size, capacity_elems, arenas: Vec::new() }
    }

    fn alloc(&mut self, device: &wgpu::Device, len: u64) -> Option<(u32, u64)> {
        if len == 0 {
            return None;
        }
        for (i, a) in self.arenas.iter_mut().enumerate() {
            if let Some(a) = a
                && let Some(off) = a.alloc.alloc(len)
            {
                return Some((i as u32, off));
            }
        }
        // Grow geometrically (4 MiB, then the size of everything allocated so far) up to the
        // arena cap, so small scenes do not reserve hundreds of MiB of VRAM.
        let allocated: u64 = self.arenas.iter().flatten().map(|a| a.alloc.capacity()).sum();
        let min_elems = (4u64 << 20) / self.elem_size;
        let cap = allocated.max(min_elems).min(self.capacity_elems).max(len);
        let usage = match self.kind {
            ArenaKind::Index => wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
            _ => wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        };
        let size = cap * self.elem_size;
        if size > device.limits().max_buffer_size {
            log::error!("mesh chunk of {len} elements exceeds the device buffer limit; skipped");
            return None;
        }
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(match self.kind {
                ArenaKind::Vertex => "inventia_mesh_vertex_arena",
                ArenaKind::Index => "inventia_mesh_index_arena",
                ArenaKind::Edge => "inventia_mesh_edge_arena",
            }),
            size,
            usage,
            mapped_at_creation: false,
        });
        let mut alloc = RangeAllocator::new(cap);
        let off = alloc.alloc(len)?;
        let slot = self.arenas.iter().position(Option::is_none).unwrap_or(self.arenas.len());
        let arena = Some(Arena { buffer, alloc });
        if slot == self.arenas.len() {
            self.arenas.push(arena);
        } else {
            self.arenas[slot] = arena;
        }
        Some((slot as u32, off))
    }

    fn free(&mut self, arena: u32, off: u64, len: u64) {
        let live = self.arenas.iter().filter(|a| a.is_some()).count();
        if let Some(slot) = self.arenas.get_mut(arena as usize)
            && let Some(a) = slot
        {
            a.alloc.free(off, len);
            // Release fully empty arenas (keep one around to avoid churn).
            if a.alloc.is_empty() && live > 1 {
                *slot = None;
            }
        }
    }

    fn buffer(&self, arena: u32) -> Option<&wgpu::Buffer> {
        self.arenas.get(arena as usize).and_then(|a| a.as_ref()).map(|a| &a.buffer)
    }

    fn allocated_bytes(&self) -> u64 {
        self.arenas.iter().flatten().map(|a| a.alloc.capacity() * self.elem_size).sum()
    }
}

// ---------------------------------------------------------------------------------------------
// Culling
// ---------------------------------------------------------------------------------------------

#[derive(Copy, Clone, Debug)]
pub struct Frustum {
    planes: [Vec4; 6],
}

impl Frustum {
    /// Planes of a wgpu (`z` in `0..1`) view-projection matrix.
    pub fn from_view_proj(m: &Mat4) -> Self {
        let r0 = m.row(0);
        let r1 = m.row(1);
        let r2 = m.row(2);
        let r3 = m.row(3);
        Self { planes: [r3 + r0, r3 - r0, r3 + r1, r3 - r1, r2, r3 - r2] }
    }

    /// Conservative AABB test (false = certainly outside).
    pub fn intersects_aabb(&self, min: [f32; 3], max: [f32; 3]) -> bool {
        for p in &self.planes {
            let x = if p.x >= 0.0 { max[0] } else { min[0] };
            let y = if p.y >= 0.0 { max[1] } else { min[1] };
            let z = if p.z >= 0.0 { max[2] } else { min[2] };
            if p.x * x + p.y * y + p.z * z + p.w < 0.0 {
                return false;
            }
        }
        true
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DrawRun {
    pub group: u32,
    pub first_slot: u32,
    pub slot_count: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DrawRuns {
    pub opaque: Vec<DrawRun>,
    pub alpha: Vec<DrawRun>,
    pub edges: Vec<DrawRun>,
    pub culled: u32,
    pub edge_lod_skipped: u32,
}

/// Projected screen-radius estimator for edge LOD.
#[derive(Copy, Clone, Debug)]
pub struct LodParams {
    pub eye: [f32; 3],
    pub orthographic: bool,
    pub tan_half_fov: f32,
    pub ortho_half_height: f32,
    pub viewport_height_px: f32,
}

impl LodParams {
    pub fn from_camera(camera: &OrbitCamera, viewport_height_px: f32) -> Self {
        let tan = (0.5 * camera.fov_y_rad).tan();
        Self {
            eye: camera.eye_position().to_array(),
            orthographic: camera.orthographic,
            tan_half_fov: tan,
            ortho_half_height: camera.distance_mm * tan,
            viewport_height_px,
        }
    }

    fn radius_px(&self, min: [f32; 3], max: [f32; 3]) -> f32 {
        let c = glam::Vec3::from_array(min).lerp(glam::Vec3::from_array(max), 0.5);
        let r = (glam::Vec3::from_array(max) - glam::Vec3::from_array(min)).length() * 0.5;
        let half_h = self.viewport_height_px * 0.5;
        if self.orthographic {
            r / self.ortho_half_height.max(1e-6) * half_h
        } else {
            let d = (c - glam::Vec3::from_array(self.eye)).length();
            if d <= r {
                return f32::INFINITY;
            }
            r / (d * self.tan_half_fov.max(1e-6)) * half_h
        }
    }
}

/// Builds draw runs. `frustum = None` disables culling. Hidden instances are never drawn;
/// culled gaps of up to [`MAX_BRIDGED_GAP`] slots inside a run are drawn to bound runs.
pub fn build_draw_runs(slots: &[SlotInfo], groups: &[DrawGroup], frustum: Option<&Frustum>, lod: Option<&LodParams>) -> DrawRuns {
    let mut out = DrawRuns::default();
    for (gi, g) in groups.iter().enumerate() {
        // Per pass: current run and culled-gap length since the last drawn slot.
        let mut cur: [Option<(DrawRun, u32)>; 3] = [None, None, None];
        let end = (g.first_slot + g.slot_count).min(slots.len() as u32);
        for s in g.first_slot..end {
            let info = &slots[s as usize];
            let in_view = info.visible && frustum.is_none_or(|f| f.intersects_aabb(info.world_min, info.world_max));
            if info.visible && !in_view {
                out.culled += 1;
            }
            let pass = if info.transparent { 1 } else { 0 };
            let draw_edges = in_view
                && lod.is_none_or(|l| {
                    let small = l.radius_px(info.world_min, info.world_max) < EDGE_LOD_RADIUS_PX;
                    if small {
                        out.edge_lod_skipped += 1;
                    }
                    !small
                });
            for (p, active) in [(0usize, in_view && pass == 0), (1, in_view && pass == 1), (2, draw_edges)] {
                // Hidden slots and (for triangle passes) slots of the other pass must never be
                // covered by a bridged run; culled same-pass slots may be.
                let hard_break = !info.visible || (p < 2 && pass != p);
                match (&mut cur[p], active) {
                    (Some((run, gap)), true) => {
                        if *gap <= MAX_BRIDGED_GAP {
                            run.slot_count = s - run.first_slot + 1;
                            *gap = 0;
                        } else {
                            push_run(&mut out, p, *run);
                            cur[p] = Some((DrawRun { group: gi as u32, first_slot: s, slot_count: 1 }, 0));
                        }
                    }
                    (None, true) => cur[p] = Some((DrawRun { group: gi as u32, first_slot: s, slot_count: 1 }, 0)),
                    (Some((run, gap)), false) => {
                        if hard_break {
                            push_run(&mut out, p, *run);
                            cur[p] = None;
                        } else {
                            *gap += 1;
                        }
                    }
                    (None, false) => {}
                }
            }
        }
        for (p, c) in cur.into_iter().enumerate() {
            if let Some((run, _)) = c {
                push_run(&mut out, p, run);
            }
        }
    }
    out
}

fn push_run(out: &mut DrawRuns, pass: usize, run: DrawRun) {
    match pass {
        0 => out.opaque.push(run),
        1 => out.alpha.push(run),
        _ => out.edges.push(run),
    }
}

// ---------------------------------------------------------------------------------------------
// Frame statistics
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct SceneFrameStats {
    pub draw_calls: u32,
    pub instances_drawn: u32,
    pub triangles_drawn: u64,
    pub culled: u32,
    pub edge_lod_skipped: u32,
    pub geometry_upload_bytes: u64,
    pub instance_upload_bytes: u64,
    pub meshes_uploaded: u32,
    pub resident_meshes: usize,
    pub arena_bytes: u64,
}

// ---------------------------------------------------------------------------------------------
// GPU scene
// ---------------------------------------------------------------------------------------------

pub struct GpuScene {
    opaque_pipeline: wgpu::RenderPipeline,
    alpha_pipeline: wgpu::RenderPipeline,
    edge_pipeline: wgpu::RenderPipeline,
    selection_buffer: wgpu::Buffer,
    highlight_buffer: wgpu::Buffer,
    highlight: GpuHighlightUniform,
    highlight_dirty: bool,
    /// Bumped whenever something drawn changes (meshes, records, selection, highlight): the
    /// renderer's frame cache compares it to decide whether the 3D passes must run again.
    content_generation: u64,
    world_bounds: Option<inventia_math::Aabb3>,
    bind_group: wgpu::BindGroup,
    bind_group_secondary: wgpu::BindGroup,

    vertex_arenas: ArenaSet,
    index_arenas: ArenaSet,
    edge_arenas: ArenaSet,
    meshes: HashMap<MeshKey, MeshAlloc>,
    chunk_limits: ChunkLimits,

    instance_buffer: Option<wgpu::Buffer>,
    instance_capacity: u64,
    max_instances: u64,
    slots: Vec<SlotInfo>,
    groups: Vec<DrawGroup>,
    scene_revision: u64,
    selection_revision: u64,

    runs_key: Option<([f32; 16], u64, bool, [u32; 2])>,
    runs: DrawRuns,

    pending_stats: SceneFrameStats,
    last_stats: SceneFrameStats,
}

fn instance_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: [wgpu::VertexAttribute; 6] = [
        wgpu::VertexAttribute { offset: 0, shader_location: 2, format: wgpu::VertexFormat::Float32x4 },
        wgpu::VertexAttribute { offset: 16, shader_location: 3, format: wgpu::VertexFormat::Float32x4 },
        wgpu::VertexAttribute { offset: 32, shader_location: 4, format: wgpu::VertexFormat::Float32x4 },
        wgpu::VertexAttribute { offset: 48, shader_location: 5, format: wgpu::VertexFormat::Float32x4 },
        wgpu::VertexAttribute { offset: 64, shader_location: 6, format: wgpu::VertexFormat::Float32x4 },
        wgpu::VertexAttribute { offset: 80, shader_location: 7, format: wgpu::VertexFormat::Uint32x4 },
    ];
    wgpu::VertexBufferLayout { array_stride: RECORD_SIZE, step_mode: wgpu::VertexStepMode::Instance, attributes: &ATTRS }
}

fn mesh_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: [wgpu::VertexAttribute; 2] = [
        wgpu::VertexAttribute { offset: 0, shader_location: 0, format: wgpu::VertexFormat::Float32x4 },
        wgpu::VertexAttribute { offset: 16, shader_location: 1, format: wgpu::VertexFormat::Float32x4 },
    ];
    wgpu::VertexBufferLayout { array_stride: VERTEX_SIZE, step_mode: wgpu::VertexStepMode::Vertex, attributes: &ATTRS }
}

fn edge_vertex_layout() -> wgpu::VertexBufferLayout<'static> {
    const ATTRS: [wgpu::VertexAttribute; 1] =
        [wgpu::VertexAttribute { offset: 0, shader_location: 0, format: wgpu::VertexFormat::Float32x4 }];
    wgpu::VertexBufferLayout { array_stride: EDGE_VERTEX_SIZE, step_mode: wgpu::VertexStepMode::Vertex, attributes: &ATTRS }
}

#[allow(clippy::too_many_arguments)]
fn make_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    label: &str,
    vs: &str,
    fs: &str,
    buffers: &[wgpu::VertexBufferLayout<'_>],
    topology: wgpu::PrimitiveTopology,
    color_format: wgpu::TextureFormat,
    msaa: u32,
    blend: wgpu::BlendState,
    depth_write: bool,
    bias: wgpu::DepthBiasState,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(vs),
            buffers,
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        },
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs),
            targets: &[Some(wgpu::ColorTargetState { format: color_format, blend: Some(blend), write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
        primitive: wgpu::PrimitiveState { topology, cull_mode: None, ..Default::default() },
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: depth_write,
            depth_compare: DEPTH_COMPARE,
            stencil: wgpu::StencilState::default(),
            bias,
        }),
        multisample: wgpu::MultisampleState { count: msaa, mask: !0, alpha_to_coverage_enabled: false },
        multiview: None,
        cache: None,
    })
}

impl GpuScene {
    pub fn new(
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        msaa: u32,
        camera_buffer: &wgpu::Buffer,
        secondary_camera_buffer: &wgpu::Buffer,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("inventia_instanced_wgsl"),
            source: wgpu::ShaderSource::Wgsl(include_str!("instanced.wgsl").into()),
        });
        let uniform_entry = |binding: u32, visibility: wgpu::ShaderStages| wgpu::BindGroupLayoutEntry {
            binding,
            visibility,
            ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: None },
            count: None,
        };
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("inventia_instanced_bgl"),
            entries: &[
                uniform_entry(0, wgpu::ShaderStages::VERTEX_FRAGMENT),
                uniform_entry(1, wgpu::ShaderStages::FRAGMENT),
                uniform_entry(2, wgpu::ShaderStages::FRAGMENT),
            ],
        });
        let selection_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("inventia_selection_ubo"),
            size: core::mem::size_of::<GpuSelectionUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let highlight_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("inventia_highlight_ubo"),
            size: core::mem::size_of::<GpuHighlightUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let make_bg = |cam: &wgpu::Buffer, label: &str| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(label),
                layout: &bgl,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: cam.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: selection_buffer.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 2, resource: highlight_buffer.as_entire_binding() },
                ],
            })
        };
        let bind_group = make_bg(camera_buffer, "inventia_instanced_bg");
        let bind_group_secondary = make_bg(secondary_camera_buffer, "inventia_instanced_bg_secondary");
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("inventia_instanced_layout"),
            bind_group_layouts: &[&bgl],
            push_constant_ranges: &[],
        });
        let mesh_buffers = [mesh_vertex_layout(), instance_layout()];
        let edge_buffers = [edge_vertex_layout(), instance_layout()];
        let opaque_pipeline = make_pipeline(
            device,
            &layout,
            &shader,
            "inventia_instanced_opaque",
            "vs_inst_mesh",
            "fs_inst_mesh",
            &mesh_buffers,
            wgpu::PrimitiveTopology::TriangleList,
            color_format,
            msaa,
            wgpu::BlendState::REPLACE,
            true,
            FACE_DEPTH_BIAS,
        );
        let alpha_pipeline = make_pipeline(
            device,
            &layout,
            &shader,
            "inventia_instanced_alpha",
            "vs_inst_mesh",
            "fs_inst_mesh",
            &mesh_buffers,
            wgpu::PrimitiveTopology::TriangleList,
            color_format,
            msaa,
            wgpu::BlendState::ALPHA_BLENDING,
            false,
            wgpu::DepthBiasState::default(),
        );
        let edge_pipeline = make_pipeline(
            device,
            &layout,
            &shader,
            "inventia_instanced_edges",
            "vs_inst_edge",
            "fs_inst_edge",
            &edge_buffers,
            wgpu::PrimitiveTopology::LineList,
            color_format,
            msaa,
            wgpu::BlendState::ALPHA_BLENDING,
            false,
            wgpu::DepthBiasState::default(),
        );

        let max_buf = device.limits().max_buffer_size;
        let arena_bytes = max_buf.clamp(1 << 20, ARENA_TARGET_BYTES);
        let vtx_elems = arena_bytes / VERTEX_SIZE;
        let idx_elems = arena_bytes / INDEX_SIZE;
        let edge_elems = arena_bytes / EDGE_VERTEX_SIZE;
        let chunk_limits = ChunkLimits {
            max_vertices: vtx_elems.min(1 << 22) as u32,
            max_indices: ((idx_elems.min(3 << 22) / 3) * 3) as u32,
            max_edge_vertices: ((edge_elems.min(1 << 22) / 2) * 2) as u32,
        };

        Self {
            opaque_pipeline,
            alpha_pipeline,
            edge_pipeline,
            selection_buffer,
            highlight_buffer,
            highlight: GpuHighlightUniform::default(),
            highlight_dirty: true,
            content_generation: 0,
            world_bounds: None,
            bind_group,
            bind_group_secondary,
            vertex_arenas: ArenaSet::new(ArenaKind::Vertex, VERTEX_SIZE, vtx_elems),
            index_arenas: ArenaSet::new(ArenaKind::Index, INDEX_SIZE, idx_elems),
            edge_arenas: ArenaSet::new(ArenaKind::Edge, EDGE_VERTEX_SIZE, edge_elems),
            meshes: HashMap::new(),
            chunk_limits,
            instance_buffer: None,
            instance_capacity: 0,
            max_instances: max_buf / RECORD_SIZE,
            slots: Vec::new(),
            groups: Vec::new(),
            scene_revision: 0,
            selection_revision: 0,
            runs_key: None,
            runs: DrawRuns::default(),
            pending_stats: SceneFrameStats::default(),
            last_stats: SceneFrameStats::default(),
        }
    }

    /// Hover / active highlight keys; uploaded on the next [`Self::flush_highlight`].
    pub fn set_highlight(&mut self, h: &InstanceHighlight) {
        let u = h.uniform();
        if u != self.highlight {
            self.highlight = u;
            self.highlight_dirty = true;
            self.content_generation += 1;
        }
    }

    /// Changes whenever the drawn content changes (see the field docs).
    pub fn content_generation(&self) -> u64 {
        self.content_generation
    }

    pub fn flush_highlight(&mut self, queue: &wgpu::Queue) {
        if self.highlight_dirty {
            queue.write_buffer(&self.highlight_buffer, 0, bytemuck::bytes_of(&self.highlight));
            self.highlight_dirty = false;
        }
    }

    /// World bounds of every visible drawn instance (from the last applied scene).
    pub fn world_bounds(&self) -> Option<inventia_math::Aabb3> {
        self.world_bounds
    }

    pub fn chunk_limits(&self) -> ChunkLimits {
        self.chunk_limits
    }

    pub fn last_frame_stats(&self) -> &SceneFrameStats {
        &self.last_stats
    }

    fn free_mesh(&mut self, key: &MeshKey) {
        if let Some(m) = self.meshes.remove(key) {
            for c in m.chunks {
                self.vertex_arenas.free(c.vtx_arena, c.vtx_off, c.vtx_len);
                self.index_arenas.free(c.idx_arena, c.idx_off, c.idx_len);
            }
            for e in m.edges {
                self.edge_arenas.free(e.arena, e.off, e.len);
            }
        }
    }

    /// Applies evictions, uploads ready meshes within `upload_budget_bytes`, and writes the
    /// instance records / selection keys that changed. Returns the number of meshes made
    /// resident (the scene then needs a re-sync to start drawing them).
    pub fn apply(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, scene: &mut RetainedScene, upload_budget_bytes: u64) -> usize {
        let mut changed = false;
        for key in scene.take_evicted() {
            self.free_mesh(&key);
            changed = true;
        }
        let ready = scene.take_ready_uploads(upload_budget_bytes);
        let uploaded = ready.len();
        changed |= uploaded > 0;
        for done in ready {
            self.free_mesh(&done.key);
            let mut alloc = MeshAlloc::default();
            let mut ok = true;
            for chunk in &done.gpu.chunks {
                let (vl, il) = (chunk.vertices.len() as u64, chunk.indices.len() as u64);
                let Some((va, vo)) = self.vertex_arenas.alloc(device, vl) else {
                    ok = false;
                    break;
                };
                let Some((ia, io)) = self.index_arenas.alloc(device, il) else {
                    self.vertex_arenas.free(va, vo, vl);
                    ok = false;
                    break;
                };
                if let (Some(vb), Some(ib)) = (self.vertex_arenas.buffer(va), self.index_arenas.buffer(ia)) {
                    queue.write_buffer(vb, vo * VERTEX_SIZE, bytemuck::cast_slice(&chunk.vertices));
                    queue.write_buffer(ib, io * INDEX_SIZE, bytemuck::cast_slice(&chunk.indices));
                }
                alloc.chunks.push(ChunkAlloc { vtx_arena: va, vtx_off: vo, vtx_len: vl, idx_arena: ia, idx_off: io, idx_len: il });
            }
            for edges in done.gpu.edge_chunks.iter().filter(|_| ok) {
                let len = edges.len() as u64;
                let Some((a, o)) = self.edge_arenas.alloc(device, len) else { continue };
                if let Some(b) = self.edge_arenas.buffer(a) {
                    queue.write_buffer(b, o * EDGE_VERTEX_SIZE, bytemuck::cast_slice(edges));
                }
                alloc.edges.push(EdgeAlloc { arena: a, off: o, len });
            }
            self.pending_stats.geometry_upload_bytes += done.gpu.byte_size();
            self.pending_stats.meshes_uploaded += 1;
            self.meshes.insert(done.key, alloc);
            scene.mark_resident(done.key);
        }

        // Instance records.
        let upload = scene.take_instance_upload();
        changed |= !matches!(upload, InstanceUpload::None);
        let records = scene.records();
        let n = (records.len() as u64).min(self.max_instances);
        let mut full = matches!(upload, InstanceUpload::Full);
        if n > self.instance_capacity || self.instance_buffer.is_none() {
            let cap = n.next_power_of_two().clamp(64, self.max_instances.max(64));
            self.instance_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("inventia_instance_records"),
                size: cap * RECORD_SIZE,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.instance_capacity = cap;
            full = true;
        }
        if let Some(buf) = &self.instance_buffer {
            if full {
                if n > 0 {
                    queue.write_buffer(buf, 0, bytemuck::cast_slice(&records[..n as usize]));
                }
                self.pending_stats.instance_upload_bytes += n * RECORD_SIZE;
            } else if let InstanceUpload::Ranges(ranges) = upload {
                for r in ranges {
                    let end = (r.end as u64).min(n) as usize;
                    if r.start >= end {
                        continue;
                    }
                    queue.write_buffer(buf, r.start as u64 * RECORD_SIZE, bytemuck::cast_slice(&records[r.start..end]));
                    self.pending_stats.instance_upload_bytes += (end - r.start) as u64 * RECORD_SIZE;
                }
            }
        }
        if scene.revision() != self.scene_revision {
            self.scene_revision = scene.revision();
            self.slots.clear();
            self.slots.extend_from_slice(&scene.slots()[..n as usize]);
            self.groups.clear();
            self.groups.extend_from_slice(scene.groups());
            self.world_bounds = crate::scene_cache::world_bounds_of(&self.slots);
            self.runs_key = None;
            changed = true;
        }
        if scene.selection_revision() != self.selection_revision {
            self.selection_revision = scene.selection_revision();
            queue.write_buffer(&self.selection_buffer, 0, bytemuck::bytes_of(scene.selection_uniform()));
            changed = true;
        }
        if changed {
            self.content_generation += 1;
        }
        uploaded
    }

    /// Recomputes culling runs when the camera or the scene changed.
    pub fn prepare_runs(&mut self, camera: &OrbitCamera, viewport: Vec2, culling: bool) {
        let vp = camera.view_proj(viewport);
        let key = (vp.to_cols_array(), self.scene_revision, culling, [viewport.x as u32, viewport.y as u32]);
        if self.runs_key == Some(key) {
            return;
        }
        let frustum = Frustum::from_view_proj(&vp);
        let lod = LodParams::from_camera(camera, viewport.y);
        self.runs = build_draw_runs(&self.slots, &self.groups, culling.then_some(&frustum), culling.then_some(&lod));
        if self.runs.opaque.len() + self.runs.alpha.len() + self.runs.edges.len() > MAX_RUNS_BEFORE_FALLBACK {
            self.runs = build_draw_runs(&self.slots, &self.groups, None, None);
        }
        self.runs_key = Some(key);
    }

    fn draw_tri_runs<'a>(&'a self, rpass: &mut wgpu::RenderPass<'a>, runs: &[DrawRun], stats: &mut SceneFrameStats) {
        let Some(inst_buf) = &self.instance_buffer else { return };
        for run in runs {
            let Some(group) = self.groups.get(run.group as usize) else { continue };
            let Some(mesh) = self.meshes.get(&group.mesh) else { continue };
            let lo = run.first_slot as u64 * RECORD_SIZE;
            let hi = (run.first_slot + run.slot_count) as u64 * RECORD_SIZE;
            rpass.set_vertex_buffer(1, inst_buf.slice(lo..hi));
            for c in &mesh.chunks {
                let (Some(vb), Some(ib)) = (self.vertex_arenas.buffer(c.vtx_arena), self.index_arenas.buffer(c.idx_arena)) else {
                    continue;
                };
                rpass.set_vertex_buffer(0, vb.slice(c.vtx_off * VERTEX_SIZE..(c.vtx_off + c.vtx_len) * VERTEX_SIZE));
                rpass.set_index_buffer(ib.slice(c.idx_off * INDEX_SIZE..(c.idx_off + c.idx_len) * INDEX_SIZE), wgpu::IndexFormat::Uint32);
                rpass.draw_indexed(0..c.idx_len as u32, 0, 0..run.slot_count);
                stats.draw_calls += 1;
                stats.triangles_drawn += c.idx_len / 3 * run.slot_count as u64;
            }
            if !mesh.chunks.is_empty() {
                stats.instances_drawn += run.slot_count;
            }
        }
    }

    /// Opaque instanced pass (call with the opaque depth-writing state).
    pub fn draw_opaque<'a>(&'a self, rpass: &mut wgpu::RenderPass<'a>, secondary: bool, stats: &mut SceneFrameStats) {
        if self.runs.opaque.is_empty() {
            return;
        }
        rpass.set_pipeline(&self.opaque_pipeline);
        rpass.set_bind_group(0, if secondary { &self.bind_group_secondary } else { &self.bind_group }, &[]);
        self.draw_tri_runs(rpass, &self.runs.opaque, stats);
    }

    pub fn draw_alpha<'a>(&'a self, rpass: &mut wgpu::RenderPass<'a>, secondary: bool, stats: &mut SceneFrameStats) {
        if self.runs.alpha.is_empty() {
            return;
        }
        rpass.set_pipeline(&self.alpha_pipeline);
        rpass.set_bind_group(0, if secondary { &self.bind_group_secondary } else { &self.bind_group }, &[]);
        self.draw_tri_runs(rpass, &self.runs.alpha, stats);
    }

    pub fn draw_edges<'a>(&'a self, rpass: &mut wgpu::RenderPass<'a>, secondary: bool, stats: &mut SceneFrameStats) {
        let Some(inst_buf) = &self.instance_buffer else { return };
        if self.runs.edges.is_empty() {
            return;
        }
        rpass.set_pipeline(&self.edge_pipeline);
        rpass.set_bind_group(0, if secondary { &self.bind_group_secondary } else { &self.bind_group }, &[]);
        for run in &self.runs.edges {
            let Some(group) = self.groups.get(run.group as usize) else { continue };
            let Some(mesh) = self.meshes.get(&group.mesh) else { continue };
            if mesh.edges.is_empty() {
                continue;
            }
            let lo = run.first_slot as u64 * RECORD_SIZE;
            let hi = (run.first_slot + run.slot_count) as u64 * RECORD_SIZE;
            rpass.set_vertex_buffer(1, inst_buf.slice(lo..hi));
            for e in &mesh.edges {
                let Some(b) = self.edge_arenas.buffer(e.arena) else { continue };
                rpass.set_vertex_buffer(0, b.slice(e.off * EDGE_VERTEX_SIZE..(e.off + e.len) * EDGE_VERTEX_SIZE));
                rpass.draw(0..e.len as u32, 0..run.slot_count);
                stats.draw_calls += 1;
            }
        }
    }

    /// Finalizes per-frame counters (call once after drawing).
    pub fn end_frame(&mut self, mut drawn: SceneFrameStats) {
        drawn.geometry_upload_bytes = self.pending_stats.geometry_upload_bytes;
        drawn.instance_upload_bytes = self.pending_stats.instance_upload_bytes;
        drawn.meshes_uploaded = self.pending_stats.meshes_uploaded;
        drawn.culled = self.runs.culled;
        drawn.edge_lod_skipped = self.runs.edge_lod_skipped;
        drawn.resident_meshes = self.meshes.len();
        drawn.arena_bytes =
            self.vertex_arenas.allocated_bytes() + self.index_arenas.allocated_bytes() + self.edge_arenas.allocated_bytes();
        self.last_stats = drawn;
        self.pending_stats = SceneFrameStats::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_allocator_first_fit_and_coalescing() {
        let mut a = RangeAllocator::new(100);
        let x = a.alloc(30).expect("x");
        let y = a.alloc(30).expect("y");
        let z = a.alloc(40).expect("z");
        assert_eq!((x, y, z), (0, 30, 60));
        assert!(a.alloc(1).is_none());
        a.free(y, 30);
        assert_eq!(a.alloc(10), Some(30));
        a.free(30, 10);
        a.free(x, 30);
        a.free(z, 40);
        assert!(a.is_empty());
        assert_eq!(a.alloc(100), Some(0));
        assert!(a.alloc(0).is_none());
        // Out of range frees are ignored.
        a.free(90, 50);
    }

    fn slot(x: f32, visible: bool, transparent: bool) -> SlotInfo {
        SlotInfo { world_min: [x, 0.0, 0.0], world_max: [x + 1.0, 1.0, 1.0], visible, transparent, group: 0 }
    }

    #[test]
    fn draw_runs_split_by_pass_visibility_and_culling() {
        let slots = vec![
            slot(0.0, true, false),
            slot(1.0, true, false),
            slot(2.0, false, false), // hidden -> hard break
            slot(3.0, true, false),
            slot(4.0, true, true), // alpha
            slot(5.0, true, false),
        ];
        let groups = vec![DrawGroup {
            mesh: MeshKey { tab_id: 0, part_id: 0, fingerprint: 0 },
            first_slot: 0,
            slot_count: 6,
            triangles: 12,
        }];
        let runs = build_draw_runs(&slots, &groups, None, None);
        assert_eq!(
            runs.opaque,
            vec![
                DrawRun { group: 0, first_slot: 0, slot_count: 2 },
                DrawRun { group: 0, first_slot: 3, slot_count: 1 },
                DrawRun { group: 0, first_slot: 5, slot_count: 1 },
            ]
        );
        assert_eq!(runs.alpha, vec![DrawRun { group: 0, first_slot: 4, slot_count: 1 }]);
        // Hidden slot breaks edge runs; everything else draws edges.
        assert_eq!(
            runs.edges,
            vec![DrawRun { group: 0, first_slot: 0, slot_count: 2 }, DrawRun { group: 0, first_slot: 3, slot_count: 3 }]
        );

        // Culling: a camera looking at x ~ 0 must cull a far-away slot.
        let mut far = slots.clone();
        far.push(slot(10_000.0, true, false));
        let groups = vec![DrawGroup { slot_count: 7, ..groups[0] }];
        let cam = OrbitCamera { target: glam::Vec3::new(2.0, 0.5, 0.5), distance_mm: 30.0, orthographic: false, ..Default::default() };
        let vp = cam.view_proj(Vec2::new(800.0, 600.0));
        let f = Frustum::from_view_proj(&vp);
        let runs = build_draw_runs(&far, &groups, Some(&f), None);
        assert_eq!(runs.culled, 1);
        assert!(runs.opaque.iter().all(|r| r.first_slot + r.slot_count <= 6));
    }

    #[test]
    fn frustum_accepts_visible_and_rejects_behind() {
        let cam = OrbitCamera { target: glam::Vec3::ZERO, distance_mm: 100.0, orthographic: false, ..Default::default() };
        let f = Frustum::from_view_proj(&cam.view_proj(Vec2::new(800.0, 600.0)));
        assert!(f.intersects_aabb([-1.0; 3], [1.0; 3]));
        let eye = cam.eye_position();
        let behind = eye + (eye - cam.target).normalize() * 500.0;
        assert!(!f.intersects_aabb((behind - 1.0).to_array(), (behind + 1.0).to_array()));
        let ortho = OrbitCamera { orthographic: true, ..cam };
        let f = Frustum::from_view_proj(&ortho.view_proj(Vec2::new(800.0, 600.0)));
        assert!(f.intersects_aabb([-1.0; 3], [1.0; 3]));
        assert!(!f.intersects_aabb([5000.0, 5000.0, 0.0], [5001.0, 5001.0, 1.0]));
    }
}
