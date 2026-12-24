//! Retained, instanced viewport scene (CPU side; no `wgpu` types so it is unit-testable).
//!
//! # Model
//! * Every unique part mesh is identified by a [`MeshKey`] `(tab_id, part_id, fingerprint)`.
//!   The fingerprint is computed client-side from lengths + a strided sample of the mesh
//!   ([`mesh_fingerprint`], `O(1)`-ish per part) and can later be replaced by a server hash.
//! * A mesh is ingested once: the UI thread clones the protocol mesh into a job, a worker
//!   thread builds the picking data ([`CpuMesh`]: triangle BVH, edge-segment BVH, vertex BVH)
//!   and GPU-ready, chunked vertex/index arrays ([`PreparedGpuMesh`]). The GPU side uploads
//!   ready meshes under a per-frame byte budget and reports them resident.
//! * Every drawable (Part Studio part, assembly instance) is one [`GpuInstanceRecord`] in a
//!   slot of the instance buffer. Slots are grouped by mesh so each mesh is drawn with
//!   contiguous instance runs. [`RetainedScene::sync`] is `O(drawables)`: it recomputes the
//!   records, and only slots whose record changed are reported dirty, so color / visibility /
//!   selection / transform edits become small `write_buffer` calls with no geometry work.
//! * While a new mesh version is still being processed the previous resident version of the
//!   same `(tab, part)` keeps being drawn and picked, so the viewport never goes blank.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use bytemuck::{Pod, Zeroable};
use glam::Mat4;
use inventia_math::{Aabb3, DVec3, Vec3};
use inventia_protocol::{BRepSceneMesh, EdgeId, FaceSurfaceKind, PartId};

use crate::bvh::{BuildAabb, Bvh};
use crate::scene_pick::{PickInstance, PickScene};

// ---------------------------------------------------------------------------------------------
// GPU-shared layouts
// ---------------------------------------------------------------------------------------------

/// Retained mesh vertex (32 B). Positions/normals are mesh-local; the instance transform is
/// applied in the vertex shader.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub struct GpuSceneVertex {
    /// xyz: local position (mm), w: `f32::from_bits(local_face_id)`.
    pub pos_face: [f32; 4],
    /// xyz: local unit normal, w: unused (0).
    pub normal: [f32; 4],
}

/// Retained B-rep edge line vertex (16 B, `LineList`).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub struct GpuEdgeVertex {
    /// xyz: local position (mm), w: `f32::from_bits(local_edge_id)`.
    pub pos_edge: [f32; 4],
}

/// Per-drawable instance record (96 B), fed as an instance-rate vertex buffer.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub struct GpuInstanceRecord {
    /// Column-major model matrix (mesh-local -> world, rigid for assembly instances).
    pub model: [[f32; 4]; 4],
    /// Final base color (selection brightening and transparency alpha already applied).
    pub color: [f32; 4],
    /// x: shader identity `slot + 1` (first word of a [`GpuEntityKey`] pair),
    /// y: `INSTANCE_FLAG_*` bits, z: slot index, w: `1` if the model matrix mirrors (negative
    /// determinant: triangle winding and `front_facing` are flipped), else `0`.
    pub ids: [u32; 4],
}

/// Multi-selection keys, tested in the fragment shader for instances flagged with
/// `INSTANCE_FLAG_HAS_SELECTED_FACES/EDGES`. Every key is a [`GpuEntityKey`] pair
/// `(slot + 1, local id)` packed two per `vec4<u32>`: face pairs first, then edge pairs. A
/// uniform buffer is used (not a storage buffer) so it works on every WebGPU-class backend; the
/// array is bounded to [`MAX_SELECTION_KEYS`] pairs (2 KiB). Keys beyond the bound are not
/// highlighted.
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Pod, Zeroable)]
pub struct GpuSelectionUniform {
    /// x: face pair count, y: edge pair count (edge pairs follow the face pairs), zw: unused.
    pub counts: [u32; 4],
    pub keys: [[u32; 4]; 128],
}

/// Per-frame hover / active highlight (instanced shader `@binding(2)`), one
/// `(slot + 1, local id)` pair each; `(0, 0)` = none.
#[repr(C)]
#[derive(Copy, Clone, Debug, Default, PartialEq, Pod, Zeroable)]
pub struct GpuHighlightUniform {
    /// xy: hovered face pair, zw: hovered edge pair.
    pub hover: [u32; 4],
    /// xy: active (last selected) face pair, zw: unused.
    pub active: [u32; 4],
}

/// Exact GPU identity of one face / edge of one drawable: the drawable's dense instance slot
/// in the current scene layout plus the full (unmasked) local face / edge id. Obtain it with
/// [`RetainedScene::gpu_key`]; it is valid until the next [`RetainedScene::sync`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct GpuEntityKey {
    pub slot: u32,
    pub local: u32,
}

impl GpuEntityKey {
    /// Shader word pair `(slot + 1, local)`.
    #[inline]
    pub fn words(self) -> [u32; 2] {
        [self.slot + 1, self.local]
    }
}

/// Hover / active highlight for the instanced scene (see [`GpuHighlightUniform`]).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct InstanceHighlight {
    pub hovered_face: Option<GpuEntityKey>,
    pub selected_face: Option<GpuEntityKey>,
    pub hovered_edge: Option<GpuEntityKey>,
}

impl InstanceHighlight {
    pub fn uniform(&self) -> GpuHighlightUniform {
        let w = |k: Option<GpuEntityKey>| k.map(GpuEntityKey::words).unwrap_or([0, 0]);
        let (hf, he, sf) = (w(self.hovered_face), w(self.hovered_edge), w(self.selected_face));
        GpuHighlightUniform { hover: [hf[0], hf[1], he[0], he[1]], active: [sf[0], sf[1], 0, 0] }
    }
}

/// Maximum selection key pairs (faces + edges).
pub const MAX_SELECTION_KEYS: usize = 256;
/// Upper bound for face keys so a large face selection cannot starve edge keys entirely.
pub const MAX_SELECTED_FACE_KEYS: usize = 192;

const _: () = assert!(core::mem::size_of::<GpuSceneVertex>().is_multiple_of(16));
const _: () = assert!(core::mem::size_of::<GpuEdgeVertex>().is_multiple_of(16));
const _: () = assert!(core::mem::size_of::<GpuInstanceRecord>().is_multiple_of(16));
const _: () = assert!(core::mem::size_of::<GpuInstanceRecord>() == 96);
const _: () = assert!(core::mem::size_of::<GpuSelectionUniform>().is_multiple_of(16));
const _: () = assert!(core::mem::size_of::<GpuSelectionUniform>() == 16 + MAX_SELECTION_KEYS * 8);
const _: () = assert!(core::mem::size_of::<GpuHighlightUniform>() == 32);

pub const INSTANCE_FLAG_EDGE_HIGHLIGHT: u32 = 1;
pub const INSTANCE_FLAG_HAS_SELECTED_FACES: u32 = 2;
pub const INSTANCE_FLAG_HAS_SELECTED_EDGES: u32 = 4;
pub const INSTANCE_FLAG_TRANSPARENT: u32 = 8;
pub const INSTANCE_FLAG_VISIBLE: u32 = 16;

/// Alpha used for "transparent" parts (matches the legacy alpha pass).
pub const TRANSPARENT_ALPHA: f32 = 0.35;

impl Default for GpuSelectionUniform {
    fn default() -> Self {
        Self::zeroed()
    }
}

// ---------------------------------------------------------------------------------------------
// Keys & inputs
// ---------------------------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MeshKey {
    pub tab_id: u64,
    pub part_id: PartId,
    pub fingerprint: u64,
}

/// Identity of a drawable across syncs.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum DrawableKind {
    /// A Part Studio body drawn with an identity transform.
    Part { tab_id: u64, part_id: PartId },
    /// An assembly instance (shared source mesh + transform).
    Instance { instance_id: u64 },
}

impl DrawableKind {
    pub fn instance_id(&self) -> Option<u64> {
        match self {
            DrawableKind::Instance { instance_id } => Some(*instance_id),
            DrawableKind::Part { .. } => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DrawableDesc<'a> {
    pub kind: DrawableKind,
    /// Tab and part that own the source mesh (cache key).
    pub source_tab: u64,
    pub source_part: PartId,
    pub mesh: &'a BRepSceneMesh,
    pub model: Mat4,
    /// Raw part color; brightening / transparency are applied by the scene.
    pub color: [f32; 4],
    pub visible: bool,
    pub transparent: bool,
    /// Selected part / instance: color is brightened.
    pub selected: bool,
    /// Draw this drawable's edges in the "selected instance" color.
    pub highlight_edges: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SceneSyncInput<'a> {
    /// Bump whenever mesh data may have changed (new snapshot). Fingerprints are cached per
    /// `(tab, part)` for one generation, so syncs without a new generation do no mesh work.
    pub generation: u64,
    pub drawables: Vec<DrawableDesc<'a>>,
    /// Selected faces: `(drawable, local face id)`. Resolved to slots inside `sync`, so a
    /// selection highlights exactly that drawable's face (never another instance of the mesh).
    pub selected_faces: &'a [(DrawableKind, u32)],
    /// Selected edges: `(drawable, local edge id)`.
    pub selected_edges: &'a [(DrawableKind, EdgeId)],
    /// Server content hashes (folded to 64 bits) index-aligned with `drawables`; used as the
    /// [`MeshKey`] fingerprint instead of [`mesh_fingerprint`]. Empty / `0` = unknown (legacy):
    /// the client-side fingerprint is computed.
    pub content_hashes: &'a [u64],
    /// Index-aligned with `drawables`: `true` when the drawable's mesh is a wire stub whose
    /// arrays have not arrived yet (its `content_hashes` entry must be the real hash). The
    /// stub is never ingested; the drawable resolves to a resident mesh with that hash (e.g.
    /// after a tab switch) or keeps drawing the previous resident version of the same
    /// `(tab, part)` until the real mesh arrives. Empty = nothing pending.
    pub mesh_pending: &'a [bool],
}

#[derive(Copy, Clone, Debug)]
pub struct ChunkLimits {
    pub max_vertices: u32,
    pub max_indices: u32,
    pub max_edge_vertices: u32,
}

impl Default for ChunkLimits {
    fn default() -> Self {
        Self {
            max_vertices: 1 << 22,
            max_indices: 3 << 22,
            max_edge_vertices: 1 << 22,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SceneConfig {
    pub workers: usize,
    pub chunk_limits: ChunkLimits,
    /// Resident meshes no longer referenced are kept (LRU) up to this many CPU+GPU bytes so
    /// switching tabs back and forth does not re-ingest everything.
    pub unreferenced_budget_bytes: u64,
}

impl Default for SceneConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
        Self {
            workers: cores.saturating_sub(1).clamp(1, 6),
            chunk_limits: ChunkLimits::default(),
            unreferenced_budget_bytes: 256 << 20,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Fingerprint
// ---------------------------------------------------------------------------------------------

struct Fnv(u64);
impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
    #[inline]
    fn u64(&mut self, v: u64) {
        // FNV-1a over 8 bytes folded at once, plus a final avalanche in `finish`.
        self.0 ^= v;
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        self.0 ^= self.0 >> 29;
    }
    #[inline]
    fn f32x3(&mut self, p: [f32; 3]) {
        self.u64((p[0].to_bits() as u64) | ((p[1].to_bits() as u64) << 32));
        self.u64(p[2].to_bits() as u64);
    }
    fn finish(mut self) -> u64 {
        self.0 ^= self.0 >> 33;
        self.0 = self.0.wrapping_mul(0xff51_afd7_ed55_8ccd);
        self.0 ^= self.0 >> 33;
        self.0
    }
}

/// Visits up to `samples` evenly strided indices of `0..len` (always including the last).
fn strided(len: usize, samples: usize, mut f: impl FnMut(usize)) {
    if len == 0 {
        return;
    }
    let step = (len / samples.max(1)).max(1);
    let mut i = 0;
    while i < len {
        f(i);
        i += step;
    }
    f(len - 1);
}

/// Cheap content fingerprint: all lengths + bounds + a strided sample of every array.
/// Cost is bounded (~1.5k samples) regardless of mesh size.
pub fn mesh_fingerprint(m: &BRepSceneMesh) -> u64 {
    let mut h = Fnv::new();
    h.u64(m.positions_mm.len() as u64);
    h.u64(m.normals.len() as u64);
    h.u64(m.vertex_face_ids.len() as u64);
    h.u64(m.indices.len() as u64);
    h.u64(m.faces.len() as u64);
    h.u64(m.edges.len() as u64);
    if let Some(b) = m.bounds {
        h.f32x3(b.min.to_array());
        h.f32x3(b.max.to_array());
    }
    strided(m.positions_mm.len(), 512, |i| h.f32x3(m.positions_mm[i]));
    strided(m.normals.len(), 64, |i| h.f32x3(m.normals[i]));
    strided(m.vertex_face_ids.len(), 128, |i| h.u64(m.vertex_face_ids[i] as u64));
    strided(m.indices.len(), 512, |i| h.u64(m.indices[i] as u64 | ((i as u64) << 32)));
    strided(m.faces.len(), 64, |i| h.u64(m.faces[i].face_id as u64));
    strided(m.edges.len(), 128, |i| {
        let e = &m.edges[i];
        h.u64(e.edge_id as u64 | ((e.points_mm.len() as u64) << 32));
        if let Some(p) = e.points_mm.first() {
            h.f32x3(*p);
        }
        if let Some(p) = e.points_mm.last() {
            h.f32x3(*p);
        }
    });
    h.finish()
}

// ---------------------------------------------------------------------------------------------
// CPU mesh (picking data)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct CpuEdge {
    pub edge_id: EdgeId,
    pub part_id: PartId,
    pub local_edge_index: u32,
    /// Range into [`CpuMesh::edge_points`].
    pub first_point: u32,
    pub point_count: u32,
}

/// Immutable per-mesh picking data, shared via `Arc` by the scene, the pick scene and any
/// worker. Built once per unique mesh.
#[derive(Debug)]
pub struct CpuMesh {
    pub key: MeshKey,
    pub positions: Vec<[f32; 3]>,
    /// Validated triangles (all indices in range).
    pub triangles: Vec<[u32; 3]>,
    /// Face id of each triangle (`vertex_face_ids[i0]`, as the legacy picker).
    pub tri_face_ids: Vec<u32>,
    pub tri_bvh: Bvh,
    pub edges: Vec<CpuEdge>,
    pub edge_points: Vec<[f32; 3]>,
    /// Segment `s` spans `edge_points[seg_point[s]] .. edge_points[seg_point[s] + 1]`.
    pub seg_point: Vec<u32>,
    /// Edge index of each segment.
    pub seg_edge: Vec<u32>,
    pub seg_bvh: Bvh,
    /// Vertex pick candidates: edge end points and cylinder axis origins.
    pub vertex_points: Vec<[f64; 3]>,
    pub vertex_bvh: Bvh,
    /// Local bounds of everything drawable (triangles and edges).
    pub bounds: Option<Aabb3>,
    pub face_id_range: Option<(u32, u32)>,
    pub edge_id_range: Option<(u32, u32)>,
    pub cpu_bytes: u64,
}

#[inline]
fn dv(p: [f32; 3]) -> DVec3 {
    DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64)
}

impl CpuMesh {
    pub fn build(key: MeshKey, m: &BRepSceneMesh) -> Self {
        let positions = m.positions_mm.clone();
        let nv = positions.len();
        let mut triangles = Vec::with_capacity(m.indices.len() / 3);
        let mut tri_face_ids = Vec::with_capacity(m.indices.len() / 3);
        for &[a, b, c] in m.indices.as_chunks::<3>().0 {
            if (a as usize) < nv && (b as usize) < nv && (c as usize) < nv {
                triangles.push([a, b, c]);
                tri_face_ids.push(m.vertex_face_ids.get(a as usize).copied().unwrap_or(0));
            }
        }
        let tri_bounds: Vec<BuildAabb> = triangles
            .iter()
            .map(|t| BuildAabb::from_points(&[dv(positions[t[0] as usize]), dv(positions[t[1] as usize]), dv(positions[t[2] as usize])]))
            .collect();
        let tri_bvh = Bvh::build(&tri_bounds);

        let mut edges = Vec::with_capacity(m.edges.len());
        let mut edge_points = Vec::new();
        let mut seg_point = Vec::new();
        let mut seg_edge = Vec::new();
        let mut vertex_points = Vec::new();
        for e in &m.edges {
            if e.points_mm.is_empty() {
                continue;
            }
            let first = edge_points.len() as u32;
            let ei = edges.len() as u32;
            edge_points.extend_from_slice(&e.points_mm);
            for k in 0..e.points_mm.len().saturating_sub(1) {
                seg_point.push(first + k as u32);
                seg_edge.push(ei);
            }
            if let Some(p) = e.points_mm.first() {
                vertex_points.push(dv(*p).to_array());
            }
            if let Some(p) = e.points_mm.last() {
                vertex_points.push(dv(*p).to_array());
            }
            edges.push(CpuEdge {
                edge_id: e.edge_id,
                part_id: e.part_id,
                local_edge_index: e.local_edge_index,
                first_point: first,
                point_count: e.points_mm.len() as u32,
            });
        }
        for f in &m.faces {
            if let FaceSurfaceKind::Cylinder { axis_origin, .. } = f.kind
                && axis_origin.is_finite()
            {
                vertex_points.push(axis_origin.to_array());
            }
        }
        let seg_bounds: Vec<BuildAabb> = seg_point
            .iter()
            .map(|&p| BuildAabb::from_points(&[dv(edge_points[p as usize]), dv(edge_points[p as usize + 1])]))
            .collect();
        let seg_bvh = Bvh::build(&seg_bounds);
        let vtx_bounds: Vec<BuildAabb> = vertex_points
            .iter()
            .map(|p| {
                let d = DVec3::from_array(*p);
                BuildAabb { min: d, max: d }
            })
            .collect();
        let vertex_bvh = Bvh::build(&vtx_bounds);

        let mut bounds = Aabb3::EMPTY;
        for t in &triangles {
            for &i in t {
                bounds.include(Vec3::from_array(positions[i as usize]));
            }
        }
        for p in &edge_points {
            bounds.include(Vec3::from_array(*p));
        }
        let bounds = bounds.is_valid().then_some(bounds);

        let face_id_range = tri_face_ids.iter().fold(None, |acc: Option<(u32, u32)>, &f| {
            Some(acc.map_or((f, f), |(lo, hi)| (lo.min(f), hi.max(f))))
        });
        let edge_id_range = edges.iter().fold(None, |acc: Option<(u32, u32)>, e| {
            Some(acc.map_or((e.edge_id, e.edge_id), |(lo, hi)| (lo.min(e.edge_id), hi.max(e.edge_id))))
        });

        let cpu_bytes = (positions.len() * 12
            + triangles.len() * 16
            + tri_bvh.nodes.len() * 32
            + tri_bvh.prims.len() * 4
            + edge_points.len() * 12
            + seg_point.len() * 8
            + seg_bvh.nodes.len() * 32
            + seg_bvh.prims.len() * 4
            + vertex_points.len() * 24
            + vertex_bvh.nodes.len() * 36) as u64;

        Self {
            key,
            positions,
            triangles,
            tri_face_ids,
            tri_bvh,
            edges,
            edge_points,
            seg_point,
            seg_edge,
            seg_bvh,
            vertex_points,
            vertex_bvh,
            bounds,
            face_id_range,
            edge_id_range,
            cpu_bytes,
        }
    }

    pub fn triangle_count(&self) -> usize {
        self.triangles.len()
    }

    /// Closest triangle hit in mesh-local space. `rd` need not be unit length; `t` is in
    /// units of `rd` (so an affine-transformed world ray keeps its world parameter).
    pub fn raycast(&self, ro: DVec3, rd: DVec3, t_max: f64) -> Option<(u32, f64)> {
        self.tri_bvh.closest_hit(ro, rd, t_max, |p, _| {
            let t = self.triangles[p as usize];
            crate::bvh::ray_triangle(
                ro,
                rd,
                dv(self.positions[t[0] as usize]),
                dv(self.positions[t[1] as usize]),
                dv(self.positions[t[2] as usize]),
            )
        })
    }

    /// `true` if any triangle is hit with `t < t_max`.
    pub fn occludes(&self, ro: DVec3, rd: DVec3, t_max: f64) -> bool {
        self.tri_bvh.any_hit(ro, rd, t_max, |p| {
            let t = self.triangles[p as usize];
            crate::bvh::ray_triangle(
                ro,
                rd,
                dv(self.positions[t[0] as usize]),
                dv(self.positions[t[1] as usize]),
                dv(self.positions[t[2] as usize]),
            )
            .is_some_and(|h| h < t_max)
        })
    }

    pub fn segment(&self, seg: u32) -> ([f32; 3], [f32; 3]) {
        let p = self.seg_point[seg as usize] as usize;
        (self.edge_points[p], self.edge_points[p + 1])
    }
}

// ---------------------------------------------------------------------------------------------
// GPU-ready arrays (built on the worker, consumed by the uploader)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct PreparedChunk {
    pub vertices: Vec<GpuSceneVertex>,
    /// Chunk-local indices (always `< vertices.len()`).
    pub indices: Vec<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct PreparedGpuMesh {
    pub chunks: Vec<PreparedChunk>,
    pub edge_chunks: Vec<Vec<GpuEdgeVertex>>,
}

impl PreparedGpuMesh {
    pub fn byte_size(&self) -> u64 {
        let tri: usize = self.chunks.iter().map(|c| c.vertices.len() * 32 + c.indices.len() * 4).sum();
        let edge: usize = self.edge_chunks.iter().map(|c| c.len() * 16).sum();
        (tri + edge) as u64
    }

    pub fn build(m: &BRepSceneMesh, cpu: &CpuMesh, limits: ChunkLimits) -> Self {
        let max_v = limits.max_vertices.max(3) as usize;
        let max_i = (limits.max_indices.max(3) as usize / 3) * 3;
        let vertex = |i: usize| -> GpuSceneVertex {
            let p = m.positions_mm[i];
            let n = m.normals.get(i).copied().unwrap_or([0.0, 0.0, 1.0]);
            let fid = m.vertex_face_ids.get(i).copied().unwrap_or(0);
            GpuSceneVertex {
                pos_face: [p[0], p[1], p[2], f32::from_bits(fid)],
                normal: [n[0], n[1], n[2], 0.0],
            }
        };

        let mut chunks = Vec::new();
        let nv = m.positions_mm.len();
        if !cpu.triangles.is_empty() {
            if nv <= max_v && cpu.triangles.len() * 3 <= max_i {
                // Fast path: whole mesh in one chunk, indices unchanged.
                chunks.push(PreparedChunk {
                    vertices: (0..nv).map(vertex).collect(),
                    indices: cpu.triangles.iter().flat_map(|t| t.iter().copied()).collect(),
                });
            } else {
                // Split into chunks, re-indexing vertices per chunk.
                let mut remap = vec![u32::MAX; nv];
                let mut touched: Vec<u32> = Vec::new();
                let mut cur = PreparedChunk::default();
                for t in &cpu.triangles {
                    let new_verts = t.iter().filter(|&&i| remap[i as usize] == u32::MAX).count();
                    if cur.vertices.len() + new_verts > max_v || cur.indices.len() + 3 > max_i {
                        for &i in &touched {
                            remap[i as usize] = u32::MAX;
                        }
                        touched.clear();
                        chunks.push(std::mem::take(&mut cur));
                    }
                    for &i in t {
                        let slot = &mut remap[i as usize];
                        if *slot == u32::MAX {
                            *slot = cur.vertices.len() as u32;
                            cur.vertices.push(vertex(i as usize));
                            touched.push(i);
                        }
                        cur.indices.push(*slot);
                    }
                }
                if !cur.indices.is_empty() {
                    chunks.push(cur);
                }
            }
        }

        let max_e = ((limits.max_edge_vertices.max(2) as usize) / 2) * 2;
        let mut edge_chunks: Vec<Vec<GpuEdgeVertex>> = Vec::new();
        let mut cur: Vec<GpuEdgeVertex> = Vec::new();
        for (s, &p) in cpu.seg_point.iter().enumerate() {
            let eid = cpu.edges[cpu.seg_edge[s] as usize].edge_id;
            let a = cpu.edge_points[p as usize];
            let b = cpu.edge_points[p as usize + 1];
            if cur.len() + 2 > max_e {
                edge_chunks.push(std::mem::take(&mut cur));
            }
            let w = f32::from_bits(eid);
            cur.push(GpuEdgeVertex { pos_edge: [a[0], a[1], a[2], w] });
            cur.push(GpuEdgeVertex { pos_edge: [b[0], b[1], b[2], w] });
        }
        if !cur.is_empty() {
            edge_chunks.push(cur);
        }
        Self { chunks, edge_chunks }
    }
}

// ---------------------------------------------------------------------------------------------
// Worker pool
// ---------------------------------------------------------------------------------------------

struct Job {
    key: MeshKey,
    mesh: BRepSceneMesh,
    limits: ChunkLimits,
}

pub struct JobDone {
    pub key: MeshKey,
    pub cpu: Arc<CpuMesh>,
    pub gpu: PreparedGpuMesh,
    pub build_ms: f64,
}

struct Workers {
    tx: Option<Sender<Job>>,
    rx: Receiver<JobDone>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl Workers {
    fn new(n: usize) -> Self {
        let (tx, job_rx) = channel::<Job>();
        let (done_tx, rx) = channel::<JobDone>();
        let job_rx = Arc::new(Mutex::new(job_rx));
        let handles = (0..n.max(1))
            .filter_map(|i| {
                let job_rx = Arc::clone(&job_rx);
                let done_tx = done_tx.clone();
                std::thread::Builder::new()
                    .name(format!("inventia-mesh-{i}"))
                    .spawn(move || {
                        loop {
                            let job = {
                                let Ok(guard) = job_rx.lock() else { return };
                                match guard.recv() {
                                    Ok(j) => j,
                                    Err(_) => return,
                                }
                            };
                            let done = process_job(job);
                            if done_tx.send(done).is_err() {
                                return;
                            }
                        }
                    })
                    .ok()
            })
            .collect();
        Self { tx: Some(tx), rx, handles }
    }

    /// Returns the job back if no worker thread could be started.
    fn submit(&self, job: Job) -> Result<(), Box<Job>> {
        if self.handles.is_empty() {
            return Err(Box::new(job));
        }
        match &self.tx {
            Some(tx) => tx.send(job).map_err(|e| Box::new(e.0)),
            None => Err(Box::new(job)),
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.tx = None;
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn process_job(job: Job) -> JobDone {
    let t0 = web_time::Instant::now();
    let key = job.key;
    let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let cpu = CpuMesh::build(key, &job.mesh);
        let gpu = PreparedGpuMesh::build(&job.mesh, &cpu, job.limits);
        (cpu, gpu)
    }));
    let (cpu, gpu) = built.unwrap_or_else(|_| {
        log::error!("mesh ingestion panicked for {key:?}; drawing it empty");
        (CpuMesh::build(key, &BRepSceneMesh::default()), PreparedGpuMesh::default())
    });
    JobDone {
        key,
        cpu: Arc::new(cpu),
        gpu,
        build_ms: t0.elapsed().as_secs_f64() * 1000.0,
    }
}

// ---------------------------------------------------------------------------------------------
// Retained scene
// ---------------------------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum MeshState {
    Pending,
    Ready,
    Resident,
}

struct MeshEntry {
    state: MeshState,
    cpu: Option<Arc<CpuMesh>>,
    gpu_bytes: u64,
    /// Last sync counter at which a drawable referenced (resolved to) this mesh.
    last_ref: u64,
}

/// Per-slot data the renderer needs for culling and run building.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct SlotInfo {
    pub world_min: [f32; 3],
    pub world_max: [f32; 3],
    pub visible: bool,
    pub transparent: bool,
    pub group: u32,
}

/// Contiguous slots sharing one mesh.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct DrawGroup {
    pub mesh: MeshKey,
    pub first_slot: u32,
    pub slot_count: u32,
    pub triangles: u32,
}

/// What the GPU side must write after a sync.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum InstanceUpload {
    #[default]
    None,
    /// Layout changed: rewrite every record.
    Full,
    /// Only these slot ranges changed.
    Ranges(Vec<Range<usize>>),
}

#[derive(Clone, Debug, Default)]
pub struct SceneStats {
    pub syncs: u64,
    pub layout_rebuilds: u64,
    /// Slots whose record changed in the last sync (0 for "no change", all on relayout).
    pub slots_written_last_sync: usize,
    pub instance_bytes_written_total: u64,
    pub meshes_submitted: u64,
    pub meshes_completed: u64,
    pub meshes_resident: usize,
    pub meshes_evicted: u64,
    pub pending_jobs: usize,
    pub drawables_waiting: usize,
    pub drawables: usize,
    pub unique_meshes_drawn: usize,
    pub triangles_in_scene: u64,
    pub cpu_mesh_bytes: u64,
    pub last_ingest_clone_ms: f64,
    pub last_worker_build_ms: f64,
    pub last_sync_ms: f64,
}

pub struct RetainedScene {
    config: SceneConfig,
    workers: Option<Workers>,
    meshes: HashMap<MeshKey, MeshEntry>,
    resident_by_part: HashMap<(u64, PartId), MeshKey>,
    fingerprints: HashMap<(u64, PartId), (u64, u64)>,
    ready: VecDeque<JobDone>,
    evicted: Vec<MeshKey>,
    desired_keys: HashSet<MeshKey>,

    slot_kinds: Vec<(DrawableKind, MeshKey)>,
    slot_of: HashMap<DrawableKind, u32>,
    records: Vec<GpuInstanceRecord>,
    slots: Vec<SlotInfo>,
    groups: Vec<DrawGroup>,
    pick_instances: Vec<PickInstance>,
    pending_upload: InstanceUpload,
    selection: GpuSelectionUniform,

    /// Bumped on every change of slot layout or slot contents.
    revision: u64,
    selection_revision: u64,
    pick_cache: Option<(u64, Arc<PickScene>)>,
    sync_counter: u64,
    needs_resync: bool,
    stats: SceneStats,
}

impl RetainedScene {
    pub fn new(config: SceneConfig) -> Self {
        let workers = (config.workers > 0).then(|| Workers::new(config.workers));
        Self {
            config,
            workers,
            meshes: HashMap::new(),
            resident_by_part: HashMap::new(),
            fingerprints: HashMap::new(),
            ready: VecDeque::new(),
            evicted: Vec::new(),
            desired_keys: HashSet::new(),
            slot_kinds: Vec::new(),
            slot_of: HashMap::new(),
            records: Vec::new(),
            slots: Vec::new(),
            groups: Vec::new(),
            pick_instances: Vec::new(),
            pending_upload: InstanceUpload::None,
            selection: GpuSelectionUniform::default(),
            revision: 1,
            selection_revision: 1,
            pick_cache: None,
            sync_counter: 0,
            needs_resync: false,
            stats: SceneStats::default(),
        }
    }

    /// Synchronous scene (no worker threads): meshes are processed inside [`Self::sync`].
    /// Used by tests and as a fallback when threads cannot be spawned.
    pub fn new_synchronous() -> Self {
        Self::new(SceneConfig { workers: 0, ..Default::default() })
    }

    pub fn set_chunk_limits(&mut self, limits: ChunkLimits) {
        self.config.chunk_limits = limits;
    }

    pub fn stats(&self) -> &SceneStats {
        &self.stats
    }
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn selection_revision(&self) -> u64 {
        self.selection_revision
    }
    pub fn records(&self) -> &[GpuInstanceRecord] {
        &self.records
    }
    pub fn slots(&self) -> &[SlotInfo] {
        &self.slots
    }
    pub fn groups(&self) -> &[DrawGroup] {
        &self.groups
    }
    pub fn selection_uniform(&self) -> &GpuSelectionUniform {
        &self.selection
    }
    /// `true` when a mesh finished processing / uploading and drawables should re-resolve.
    pub fn needs_resync(&self) -> bool {
        self.needs_resync
    }
    /// `true` while mesh jobs are queued, running, or waiting for upload.
    pub fn is_busy(&self) -> bool {
        !self.ready.is_empty() || self.meshes.values().any(|m| m.state != MeshState::Resident)
    }
    pub fn take_instance_upload(&mut self) -> InstanceUpload {
        std::mem::take(&mut self.pending_upload)
    }
    /// Mesh keys freed since the last call (GPU side releases their allocations).
    pub fn take_evicted(&mut self) -> Vec<MeshKey> {
        std::mem::take(&mut self.evicted)
    }
    /// Exact shader key of face / edge `local_id` of drawable `kind` in the current layout
    /// (`None` if the drawable is not drawn yet). Valid until the next [`Self::sync`].
    pub fn gpu_key(&self, kind: DrawableKind, local_id: u32) -> Option<GpuEntityKey> {
        (local_id != 0).then_some(())?;
        self.slot_of.get(&kind).map(|&slot| GpuEntityKey { slot, local: local_id })
    }

    /// Dense slot of a drawable in the current layout (== `PickScene` instance index).
    pub fn slot_of(&self, kind: DrawableKind) -> Option<u32> {
        self.slot_of.get(&kind).copied()
    }

    /// Drawable occupying `slot` in the current layout.
    pub fn kind_at_slot(&self, slot: u32) -> Option<DrawableKind> {
        self.slot_kinds.get(slot as usize).map(|(k, _)| *k)
    }

    /// Union of the world bounds of all visible drawn slots (instance transforms applied).
    pub fn visible_world_bounds(&self) -> Option<Aabb3> {
        world_bounds_of(&self.slots)
    }

    pub fn cpu_mesh(&self, key: &MeshKey) -> Option<&Arc<CpuMesh>> {
        self.meshes.get(key).and_then(|m| m.cpu.as_ref())
    }

    fn fingerprint_for(&mut self, tab: u64, part: PartId, generation: u64, mesh: &BRepSceneMesh) -> u64 {
        if let Some(&(g, fp)) = self.fingerprints.get(&(tab, part))
            && g == generation
        {
            return fp;
        }
        let fp = mesh_fingerprint(mesh);
        self.fingerprints.insert((tab, part), (generation, fp));
        fp
    }

    fn submit(&mut self, key: MeshKey, mesh: &BRepSceneMesh) {
        let t0 = web_time::Instant::now();
        let job = Job { key, mesh: mesh.clone(), limits: self.config.chunk_limits };
        self.stats.last_ingest_clone_ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.stats.meshes_submitted += 1;
        self.meshes.insert(key, MeshEntry { state: MeshState::Pending, cpu: None, gpu_bytes: 0, last_ref: self.sync_counter });
        let job = match &self.workers {
            Some(w) => match w.submit(job) {
                Ok(()) => return,
                Err(job) => *job,
            },
            None => job,
        };
        // Synchronous fallback.
        let done = process_job(job);
        self.accept_done(done);
    }

    fn accept_done(&mut self, done: JobDone) {
        self.stats.meshes_completed += 1;
        self.stats.last_worker_build_ms = done.build_ms;
        if let Some(e) = self.meshes.get_mut(&done.key) {
            e.state = MeshState::Ready;
            e.cpu = Some(Arc::clone(&done.cpu));
            e.gpu_bytes = done.gpu.byte_size();
        }
        self.ready.push_back(done);
    }

    /// Collects finished worker jobs. Cheap; call once per frame.
    pub fn poll_workers(&mut self) -> usize {
        let mut done = Vec::new();
        if let Some(w) = &self.workers {
            while let Ok(d) = w.rx.try_recv() {
                done.push(d);
            }
        }
        let n = done.len();
        for d in done {
            self.accept_done(d);
        }
        n
    }

    /// Blocks until all submitted jobs completed (tests / benchmarks).
    pub fn wait_for_workers(&mut self) {
        loop {
            let pending = self.meshes.values().filter(|m| m.state == MeshState::Pending).count();
            if pending == 0 {
                return;
            }
            let Some(w) = &self.workers else { return };
            match w.rx.recv_timeout(std::time::Duration::from_secs(30)) {
                Ok(d) => self.accept_done(d),
                Err(_) => return,
            }
        }
    }

    /// Pops ready meshes for upload, at most `byte_budget` bytes (always at least one so a
    /// single huge mesh still progresses). Meshes no longer wanted are dropped unuploaded.
    pub fn take_ready_uploads(&mut self, byte_budget: u64) -> Vec<JobDone> {
        let mut out = Vec::new();
        let mut used = 0u64;
        while let Some(front) = self.ready.front() {
            if !self.desired_keys.contains(&front.key) {
                let d = self.ready.pop_front().expect("front exists");
                self.meshes.remove(&d.key);
                continue;
            }
            let sz = front.gpu.byte_size();
            if !out.is_empty() && used + sz > byte_budget {
                break;
            }
            used += sz;
            out.push(self.ready.pop_front().expect("front exists"));
        }
        out
    }

    /// Reports a mesh as uploaded; drawables re-resolve on the next sync.
    pub fn mark_resident(&mut self, key: MeshKey) {
        if let Some(e) = self.meshes.get_mut(&key) {
            e.state = MeshState::Resident;
            self.resident_by_part.insert((key.tab_id, key.part_id), key);
            self.needs_resync = true;
        }
    }

    /// Headless helper: marks every ready mesh resident without a GPU (tests / benches).
    pub fn mark_all_ready_resident(&mut self) {
        for d in self.take_ready_uploads(u64::MAX) {
            self.mark_resident(d.key);
        }
    }

    /// Resolves drawables against resident meshes, recomputes instance records and reports
    /// the minimal instance upload. `O(drawables)`; never touches mesh data except to submit
    /// new meshes (cloned once) when `generation` reveals a new fingerprint.
    pub fn sync(&mut self, input: &SceneSyncInput<'_>) {
        let t0 = web_time::Instant::now();
        self.sync_counter += 1;
        self.needs_resync = false;
        let sc = self.sync_counter;

        // 1. Desired keys and submissions.
        let mut desired = HashSet::with_capacity(input.drawables.len().min(4096));
        let mut want: Vec<MeshKey> = Vec::with_capacity(input.drawables.len());
        for (i, d) in input.drawables.iter().enumerate() {
            let fp = match input.content_hashes.get(i) {
                Some(&h) if h != 0 => h,
                _ => self.fingerprint_for(d.source_tab, d.source_part, input.generation, d.mesh),
            };
            let key = MeshKey { tab_id: d.source_tab, part_id: d.source_part, fingerprint: fp };
            let pending = input.mesh_pending.get(i).copied().unwrap_or(false);
            if !pending {
                if !self.meshes.contains_key(&key) {
                    self.submit(key, d.mesh);
                }
                desired.insert(key);
            } else if self.meshes.contains_key(&key) {
                desired.insert(key);
            }
            want.push(key);
        }
        self.desired_keys = desired;

        // 2. Resolve each drawable to a resident mesh (desired or previous version).
        let mut resolved: Vec<(usize, MeshKey)> = Vec::with_capacity(want.len());
        let mut waiting = 0usize;
        for (i, key) in want.iter().enumerate() {
            let r = if self.meshes.get(key).is_some_and(|m| m.state == MeshState::Resident) {
                Some(*key)
            } else {
                self.resident_by_part
                    .get(&(key.tab_id, key.part_id))
                    .copied()
                    .filter(|k| self.meshes.get(k).is_some_and(|m| m.state == MeshState::Resident))
            };
            match r {
                Some(k) => {
                    if k != *key {
                        waiting += 1;
                    }
                    resolved.push((i, k));
                }
                None => waiting += 1,
            }
        }
        for (_, k) in &resolved {
            if let Some(e) = self.meshes.get_mut(k) {
                e.last_ref = sc;
            }
        }
        // Group by mesh (stable within a mesh so slot order follows drawable order).
        resolved.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));

        // 3. Slots of the new layout, then selection pairs resolved against them.
        let slot_of: HashMap<DrawableKind, u32> =
            resolved.iter().enumerate().map(|(slot, &(i, _))| (input.drawables[i].kind, slot as u32)).collect();
        let resolve = |sel: &[(DrawableKind, u32)], cap: usize| -> Vec<GpuEntityKey> {
            let mut out: Vec<GpuEntityKey> = sel
                .iter()
                .filter(|(_, local)| *local != 0)
                .filter_map(|(kind, local)| slot_of.get(kind).map(|&slot| GpuEntityKey { slot, local: *local }))
                .collect();
            out.sort_unstable_by_key(|k| (k.slot, k.local));
            out.dedup();
            out.truncate(cap);
            out
        };
        let face_keys = resolve(input.selected_faces, MAX_SELECTED_FACE_KEYS);
        let edge_keys = resolve(input.selected_edges, MAX_SELECTION_KEYS - face_keys.len());
        let mut sel = GpuSelectionUniform {
            counts: [face_keys.len() as u32, edge_keys.len() as u32, 0, 0],
            ..Default::default()
        };
        for (i, k) in face_keys.iter().chain(edge_keys.iter()).enumerate() {
            let [a, b] = k.words();
            sel.keys[i / 2][(i % 2) * 2] = a;
            sel.keys[i / 2][(i % 2) * 2 + 1] = b;
        }
        if sel != self.selection {
            self.selection = sel;
            self.selection_revision += 1;
        }
        let face_slots: HashSet<u32> = face_keys.iter().map(|k| k.slot).collect();
        let edge_slots: HashSet<u32> = edge_keys.iter().map(|k| k.slot).collect();

        // 4. Records.
        let layout: Vec<(DrawableKind, MeshKey)> =
            resolved.iter().map(|&(i, k)| (input.drawables[i].kind, k)).collect();
        let relayout = layout != self.slot_kinds;
        let mut records = Vec::with_capacity(resolved.len());
        let mut slots = Vec::with_capacity(resolved.len());
        let mut groups: Vec<DrawGroup> = Vec::new();
        let mut picks = Vec::with_capacity(resolved.len());
        for (slot, &(i, key)) in resolved.iter().enumerate() {
            let d = &input.drawables[i];
            let cpu = self.meshes.get(&key).and_then(|m| m.cpu.clone()).unwrap_or_else(|| Arc::new(CpuMesh::build(key, &BRepSceneMesh::default())));
            let mut flags = if d.visible { INSTANCE_FLAG_VISIBLE } else { 0 };
            if d.transparent {
                flags |= INSTANCE_FLAG_TRANSPARENT;
            }
            if d.highlight_edges {
                flags |= INSTANCE_FLAG_EDGE_HIGHLIGHT;
            }
            if face_slots.contains(&(slot as u32)) {
                flags |= INSTANCE_FLAG_HAS_SELECTED_FACES;
            }
            if edge_slots.contains(&(slot as u32)) {
                flags |= INSTANCE_FLAG_HAS_SELECTED_EDGES;
            }
            let mut color = if d.selected { crate::scene_builder::brighten_color(d.color) } else { d.color };
            if d.transparent {
                color[3] = TRANSPARENT_ALPHA;
            }
            records.push(GpuInstanceRecord {
                model: d.model.to_cols_array_2d(),
                color,
                ids: [slot as u32 + 1, flags, slot as u32, u32::from(d.model.determinant() < 0.0)],
            });

            let world = cpu.bounds.map(|b| transform_aabb(&d.model, &b));
            let (wmin, wmax) = world.map(|b| (b.min.to_array(), b.max.to_array())).unwrap_or(([0.0; 3], [-1.0; 3]));
            match groups.last_mut() {
                Some(g) if g.mesh == key => g.slot_count += 1,
                _ => groups.push(DrawGroup {
                    mesh: key,
                    first_slot: slot as u32,
                    slot_count: 1,
                    triangles: cpu.triangle_count() as u32,
                }),
            }
            slots.push(SlotInfo {
                world_min: wmin,
                world_max: wmax,
                visible: d.visible,
                transparent: d.transparent,
                group: (groups.len() - 1) as u32,
            });
            picks.push(PickInstance::new(cpu, d.model, d.kind, d.source_tab, d.source_part, d.visible, d.transparent, world).with_color(color));
        }

        let upload = if relayout {
            self.stats.layout_rebuilds += 1;
            InstanceUpload::Full
        } else {
            let mut dirty: Vec<usize> = Vec::new();
            for (i, r) in records.iter().enumerate() {
                if self.records.get(i) != Some(r) {
                    dirty.push(i);
                }
            }
            if dirty.is_empty() { InstanceUpload::None } else { InstanceUpload::Ranges(coalesce(&dirty, 2)) }
        };
        let written = match &upload {
            InstanceUpload::None => 0,
            InstanceUpload::Full => records.len(),
            InstanceUpload::Ranges(r) => r.iter().map(|r| r.len()).sum(),
        };
        if written > 0 || relayout || slots != self.slots {
            self.revision += 1;
        }
        self.pending_upload = merge_uploads(std::mem::take(&mut self.pending_upload), upload);
        self.stats.slots_written_last_sync = written;
        self.stats.instance_bytes_written_total += (written * core::mem::size_of::<GpuInstanceRecord>()) as u64;

        self.slot_of = slot_of;
        self.slot_kinds = layout;
        self.records = records;
        self.slots = slots;
        self.groups = groups;
        self.pick_instances = picks;

        self.collect_garbage();
        self.stats.syncs += 1;
        self.stats.drawables = input.drawables.len();
        self.stats.drawables_waiting = waiting;
        self.stats.unique_meshes_drawn = self.groups.len();
        self.stats.triangles_in_scene = self.groups.iter().map(|g| g.triangles as u64 * g.slot_count as u64).sum();
        self.stats.pending_jobs = self.meshes.values().filter(|m| m.state == MeshState::Pending).count();
        self.stats.meshes_resident = self.meshes.values().filter(|m| m.state == MeshState::Resident).count();
        self.stats.cpu_mesh_bytes = self.meshes.values().filter_map(|m| m.cpu.as_ref()).map(|c| c.cpu_bytes).sum();
        self.stats.last_sync_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn collect_garbage(&mut self) {
        let sc = self.sync_counter;
        // Pending / ready meshes nobody wants any more are dropped when they complete
        // (see `take_ready_uploads`); here only resident ones are considered.
        let mut unreferenced: Vec<(u64, MeshKey, u64)> = self
            .meshes
            .iter()
            .filter(|(k, m)| m.state == MeshState::Resident && m.last_ref != sc && !self.desired_keys.contains(k))
            .map(|(k, m)| (m.last_ref, *k, m.gpu_bytes + m.cpu.as_ref().map_or(0, |c| c.cpu_bytes)))
            .collect();
        let mut total: u64 = unreferenced.iter().map(|u| u.2).sum();
        if total <= self.config.unreferenced_budget_bytes {
            return;
        }
        unreferenced.sort_by_key(|u| u.0);
        for (_, key, bytes) in unreferenced {
            if total <= self.config.unreferenced_budget_bytes {
                break;
            }
            total -= bytes;
            self.meshes.remove(&key);
            if self.resident_by_part.get(&(key.tab_id, key.part_id)) == Some(&key) {
                self.resident_by_part.remove(&(key.tab_id, key.part_id));
            }
            self.evicted.push(key);
            self.stats.meshes_evicted += 1;
        }
    }

    /// Shared picking structure for the current slots (rebuilt lazily, `O(I log I)`, only
    /// after the scene changed).
    pub fn pick_scene(&mut self) -> Arc<PickScene> {
        if let Some((rev, ps)) = &self.pick_cache
            && *rev == self.revision
        {
            return Arc::clone(ps);
        }
        let ps = Arc::new(PickScene::new(self.pick_instances.clone(), self.revision));
        self.pick_cache = Some((self.revision, Arc::clone(&ps)));
        ps
    }

    /// `true` if the cached pick scene is current (no rebuild needed).
    pub fn pick_scene_is_current(&self) -> bool {
        self.pick_cache.as_ref().is_some_and(|(r, _)| *r == self.revision)
    }
}

/// Union of the world AABBs of visible slots.
pub fn world_bounds_of(slots: &[SlotInfo]) -> Option<Aabb3> {
    let mut b = Aabb3::EMPTY;
    for s in slots.iter().filter(|s| s.visible) {
        if s.world_min[0] <= s.world_max[0] {
            b.include(Vec3::from_array(s.world_min));
            b.include(Vec3::from_array(s.world_max));
        }
    }
    b.is_valid().then_some(b)
}

pub fn transform_aabb(m: &Mat4, b: &Aabb3) -> Aabb3 {
    let mut out = Aabb3::EMPTY;
    for i in 0..8 {
        let p = Vec3::new(
            if i & 1 == 0 { b.min.x } else { b.max.x },
            if i & 2 == 0 { b.min.y } else { b.max.y },
            if i & 4 == 0 { b.min.z } else { b.max.z },
        );
        out.include(m.transform_point3(p));
    }
    out
}

/// Merges sorted indices into ranges, bridging gaps of at most `max_gap` slots.
fn coalesce(sorted: &[usize], max_gap: usize) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for &i in sorted {
        match out.last_mut() {
            Some(r) if i <= r.end + max_gap => r.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

fn merge_uploads(a: InstanceUpload, b: InstanceUpload) -> InstanceUpload {
    match (a, b) {
        (InstanceUpload::Full, _) | (_, InstanceUpload::Full) => InstanceUpload::Full,
        (InstanceUpload::None, x) | (x, InstanceUpload::None) => x,
        (InstanceUpload::Ranges(mut x), InstanceUpload::Ranges(y)) => {
            x.extend(y);
            x.sort_by_key(|r| r.start);
            let mut out: Vec<Range<usize>> = Vec::new();
            for r in x {
                match out.last_mut() {
                    Some(l) if r.start <= l.end => l.end = l.end.max(r.end),
                    _ => out.push(r),
                }
            }
            InstanceUpload::Ranges(out)
        }
    }
}

#[cfg(test)]
#[allow(clippy::single_range_in_vec_init)]
pub(crate) mod tests {
    use super::*;
    use inventia_protocol::EdgePolyline;

    /// A closed box-like grid mesh with `n*n*2` triangles per face pair, edges and face ids.
    pub(crate) fn grid_mesh(n: usize, size: f32, z: f32, face_base: u32) -> BRepSceneMesh {
        let mut m = BRepSceneMesh::default();
        for j in 0..=n {
            for i in 0..=n {
                let x = size * i as f32 / n as f32;
                let y = size * j as f32 / n as f32;
                m.positions_mm.push([x, y, z]);
                m.normals.push([0.0, 0.0, 1.0]);
                m.vertex_face_ids.push(face_base + ((i * 4 / (n + 1)) as u32));
            }
        }
        let w = (n + 1) as u32;
        for j in 0..n as u32 {
            for i in 0..n as u32 {
                let a = j * w + i;
                m.indices.extend_from_slice(&[a, a + 1, a + w, a + 1, a + w + 1, a + w]);
            }
        }
        m.edges.push(EdgePolyline { edge_id: face_base + 100, part_id: 0, local_edge_index: 0, points_mm: vec![[0.0, 0.0, z], [size, 0.0, z]] });
        m.edges.push(EdgePolyline { edge_id: face_base + 101, part_id: 0, local_edge_index: 1, points_mm: vec![[size, 0.0, z], [size, size, z], [0.0, size, z]] });
        m.bounds = Some(Aabb3::from_points(m.positions_mm.iter().map(|p| Vec3::from_array(*p))));
        m
    }

    fn part_desc(mesh: &BRepSceneMesh, part: PartId) -> DrawableDesc<'_> {
        DrawableDesc {
            kind: DrawableKind::Part { tab_id: 1, part_id: part },
            source_tab: 1,
            source_part: part,
            mesh,
            model: Mat4::IDENTITY,
            color: [0.5, 0.5, 0.5, 1.0],
            visible: true,
            transparent: false,
            selected: false,
            highlight_edges: false,
        }
    }

    #[test]
    fn fingerprint_detects_changes_and_is_stable() {
        let a = grid_mesh(8, 10.0, 0.0, 1);
        let mut b = a.clone();
        assert_eq!(mesh_fingerprint(&a), mesh_fingerprint(&b));
        b.positions_mm[0][2] += 0.5;
        assert_ne!(mesh_fingerprint(&a), mesh_fingerprint(&b));
        let c = grid_mesh(9, 10.0, 0.0, 1);
        assert_ne!(mesh_fingerprint(&a), mesh_fingerprint(&c));
        assert_eq!(mesh_fingerprint(&BRepSceneMesh::default()), mesh_fingerprint(&BRepSceneMesh::default()));
    }

    #[test]
    fn empty_and_degenerate_meshes_do_not_panic() {
        let mut bad = BRepSceneMesh {
            positions_mm: vec![[0.0; 3], [1.0, 0.0, 0.0]],
            indices: vec![0, 1, 7, 0, 0, 0, 1], // out of range + degenerate + dangling
            ..Default::default()
        };
        bad.edges.push(EdgePolyline { edge_id: 3, part_id: 0, local_edge_index: 0, points_mm: vec![] });
        bad.edges.push(EdgePolyline { edge_id: 4, part_id: 0, local_edge_index: 0, points_mm: vec![[0.0; 3]] });
        let key = MeshKey { tab_id: 0, part_id: 0, fingerprint: 0 };
        let cpu = CpuMesh::build(key, &bad);
        assert_eq!(cpu.triangles.len(), 1);
        assert!(cpu.raycast(DVec3::new(0.5, 0.0, 5.0), DVec3::NEG_Z, f64::INFINITY).is_none());
        let gpu = PreparedGpuMesh::build(&bad, &cpu, ChunkLimits::default());
        assert_eq!(gpu.chunks.len(), 1);
        assert!(gpu.edge_chunks.is_empty());

        let empty = CpuMesh::build(key, &BRepSceneMesh::default());
        assert!(empty.bounds.is_none());
        assert!(PreparedGpuMesh::build(&BRepSceneMesh::default(), &empty, ChunkLimits::default()).chunks.is_empty());

        let mut scene = RetainedScene::new_synchronous();
        let e = BRepSceneMesh::default();
        scene.sync(&SceneSyncInput { generation: 1, drawables: vec![part_desc(&e, 1)], ..Default::default() });
        scene.mark_all_ready_resident();
        scene.sync(&SceneSyncInput { generation: 1, drawables: vec![part_desc(&e, 1)], ..Default::default() });
        assert_eq!(scene.records().len(), 1);
        assert!(scene.pick_scene().pick_face(DVec3::new(0.0, 0.0, 5.0), DVec3::NEG_Z).is_none());
    }

    #[test]
    fn chunking_respects_limits_and_preserves_triangles() {
        let m = grid_mesh(40, 50.0, 0.0, 1);
        let key = MeshKey { tab_id: 0, part_id: 0, fingerprint: 0 };
        let cpu = CpuMesh::build(key, &m);
        let limits = ChunkLimits { max_vertices: 100, max_indices: 150, max_edge_vertices: 2 };
        let gpu = PreparedGpuMesh::build(&m, &cpu, limits);
        assert!(gpu.chunks.len() > 1);
        let mut tri_total = 0;
        for c in &gpu.chunks {
            assert!(c.vertices.len() <= 100);
            assert!(c.indices.len() <= 150);
            assert!(c.indices.iter().all(|&i| (i as usize) < c.vertices.len()));
            tri_total += c.indices.len() / 3;
        }
        assert_eq!(tri_total, cpu.triangles.len());
        // 3 segments total -> 3 chunks of one line each.
        assert_eq!(gpu.edge_chunks.len(), 3);
        assert!(gpu.edge_chunks.iter().all(|c| c.len() == 2));
    }

    #[test]
    fn selection_and_transform_changes_touch_only_instance_records() {
        let m = grid_mesh(10, 10.0, 0.0, 1);
        let mut scene = RetainedScene::new_synchronous();
        let make = |model: Mat4, selected: bool| DrawableDesc {
            kind: DrawableKind::Instance { instance_id: 7 },
            source_tab: 2,
            source_part: 3,
            mesh: &m,
            model,
            color: [0.5, 0.5, 0.5, 1.0],
            visible: true,
            transparent: false,
            selected,
            highlight_edges: selected,
        };
        let other = DrawableDesc { kind: DrawableKind::Instance { instance_id: 8 }, ..make(Mat4::from_translation(Vec3::X * 20.0), false) };
        scene.sync(&SceneSyncInput { generation: 1, drawables: vec![make(Mat4::IDENTITY, false), other.clone()], ..Default::default() });
        assert_eq!(scene.stats().meshes_submitted, 1, "one unique mesh for two instances");
        scene.mark_all_ready_resident();
        scene.sync(&SceneSyncInput { generation: 1, drawables: vec![make(Mat4::IDENTITY, false), other.clone()], ..Default::default() });
        assert_eq!(scene.take_instance_upload(), InstanceUpload::Full);
        let layouts = scene.stats().layout_rebuilds;

        // Transform change -> one dirty slot, no relayout, no new mesh.
        scene.sync(&SceneSyncInput {
            generation: 1,
            drawables: vec![make(Mat4::from_translation(Vec3::Z * 3.0), false), other.clone()],
            ..Default::default()
        });
        assert_eq!(scene.stats().layout_rebuilds, layouts);
        assert_eq!(scene.stats().slots_written_last_sync, 1);
        assert_eq!(scene.stats().meshes_submitted, 1);
        assert_eq!(scene.take_instance_upload(), InstanceUpload::Ranges(vec![0..1]));

        // Selection change -> one dirty slot.
        let sel = [(DrawableKind::Instance { instance_id: 7 }, 2u32)];
        scene.sync(&SceneSyncInput {
            generation: 1,
            drawables: vec![make(Mat4::from_translation(Vec3::Z * 3.0), true), other.clone()],
            selected_faces: &sel,
            ..Default::default()
        });
        assert_eq!(scene.stats().slots_written_last_sync, 1);
        assert_eq!(scene.stats().meshes_submitted, 1);
        assert_ne!(scene.records()[0].ids[1] & INSTANCE_FLAG_HAS_SELECTED_FACES, 0);
        assert_eq!(scene.records()[1].ids[1] & INSTANCE_FLAG_HAS_SELECTED_FACES, 0);
        assert_eq!(scene.selection_uniform().counts[0], 1);

        // Identical sync -> nothing to write.
        scene.take_instance_upload();
        scene.sync(&SceneSyncInput {
            generation: 1,
            drawables: vec![make(Mat4::from_translation(Vec3::Z * 3.0), true), other],
            selected_faces: &sel,
            ..Default::default()
        });
        assert_eq!(scene.stats().slots_written_last_sync, 0);
        assert_eq!(scene.take_instance_upload(), InstanceUpload::None);
    }

    /// Salted ids that agree in their low bits (and a low part 0xFFF that used to wrap the old
    /// 12-bit prefix to 0) must get distinct GPU keys: selecting one never flags the other.
    #[test]
    fn colliding_instance_ids_get_distinct_gpu_keys() {
        let m = grid_mesh(4, 10.0, 0.0, 1);
        let ids = [(1u64 << 32) | 5, (2u64 << 32) | 5, (3u64 << 32) | 0xFFF, 0xFFF];
        let drawables: Vec<DrawableDesc> = ids
            .iter()
            .enumerate()
            .map(|(i, &id)| DrawableDesc {
                kind: DrawableKind::Instance { instance_id: id },
                model: Mat4::from_translation(Vec3::X * 20.0 * i as f32),
                ..part_desc(&m, 1)
            })
            .collect();
        let mut scene = RetainedScene::new_synchronous();
        let input = SceneSyncInput { generation: 1, drawables: drawables.clone(), ..Default::default() };
        scene.sync(&input);
        scene.mark_all_ready_resident();
        scene.sync(&input);
        let keys: Vec<GpuEntityKey> = ids
            .iter()
            .map(|&id| scene.gpu_key(DrawableKind::Instance { instance_id: id }, 2).expect("drawn"))
            .collect();
        let unique: HashSet<GpuEntityKey> = keys.iter().copied().collect();
        assert_eq!(unique.len(), ids.len());
        for (k, &id) in keys.iter().zip(&ids) {
            assert_eq!(scene.kind_at_slot(k.slot), Some(DrawableKind::Instance { instance_id: id }));
            assert_eq!(scene.records()[k.slot as usize].ids[0], k.slot + 1);
        }
        // Select face 2 of the first instance only.
        let sel = [(DrawableKind::Instance { instance_id: ids[0] }, 2u32)];
        scene.sync(&SceneSyncInput { selected_faces: &sel, ..input.clone() });
        let flagged: Vec<usize> = scene
            .records()
            .iter()
            .enumerate()
            .filter(|(_, r)| r.ids[1] & INSTANCE_FLAG_HAS_SELECTED_FACES != 0)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(flagged, vec![keys[0].slot as usize]);
        let u = scene.selection_uniform();
        assert_eq!(u.counts[0], 1);
        assert_eq!([u.keys[0][0], u.keys[0][1]], keys[0].words());
        // Part Studio drawables are keyed by slot too, and a large local id (part 200 ->
        // 2_000_007) is kept whole.
        let parts = [part_desc(&m, 1), part_desc(&m, 2)];
        let sel = [(DrawableKind::Part { tab_id: 1, part_id: 2 }, 2_000_007u32)];
        let input = SceneSyncInput { generation: 1, drawables: parts.to_vec(), selected_faces: &sel, ..Default::default() };
        scene.sync(&input);
        scene.mark_all_ready_resident();
        scene.sync(&input);
        let k = scene.gpu_key(DrawableKind::Part { tab_id: 1, part_id: 2 }, 2_000_007).expect("part drawn");
        assert_eq!(k.local, 2_000_007);
        assert_eq!(scene.selection_uniform().keys[0][1], 2_000_007);
        assert!(scene.gpu_key(DrawableKind::Part { tab_id: 1, part_id: 2 }, 0).is_none());
    }

    /// A stub (mesh arrays still in flight) keeps the previous resident version on screen,
    /// is never ingested, and resolves immediately when its hash is already resident.
    #[test]
    fn pending_stub_mesh_keeps_previous_version_and_reuses_resident_hash() {
        let v1 = grid_mesh(4, 10.0, 0.0, 1);
        let stub = BRepSceneMesh::default();
        let mut scene = RetainedScene::new(SceneConfig { workers: 0, ..Default::default() });
        let real = SceneSyncInput { generation: 1, drawables: vec![part_desc(&v1, 1)], content_hashes: &[11], ..Default::default() };
        scene.sync(&real);
        scene.mark_all_ready_resident();
        scene.sync(&real);
        let k1 = scene.groups()[0].mesh;
        assert_eq!(k1.fingerprint, 11);
        // New version announced as a stub with hash 22: v1 stays drawn, nothing is submitted.
        let submitted = scene.stats().meshes_submitted;
        let pending = SceneSyncInput {
            generation: 2,
            drawables: vec![part_desc(&stub, 1)],
            content_hashes: &[22],
            mesh_pending: &[true],
            ..Default::default()
        };
        scene.sync(&pending);
        assert_eq!(scene.stats().meshes_submitted, submitted, "a stub is never ingested");
        assert_eq!(scene.groups()[0].mesh, k1, "previous version keeps drawing");
        assert_eq!(scene.stats().drawables_waiting, 1);
        // Back to a stub of the resident hash (tab switch): resolves without waiting.
        let back = SceneSyncInput { content_hashes: &[11], ..pending.clone() };
        scene.sync(&back);
        assert_eq!(scene.groups()[0].mesh, k1);
        assert_eq!(scene.stats().drawables_waiting, 0);
    }

    #[test]
    fn new_mesh_version_keeps_previous_until_resident_then_evicts() {
        let v1 = grid_mesh(4, 10.0, 0.0, 1);
        let v2 = grid_mesh(5, 10.0, 0.0, 1);
        let mut scene = RetainedScene::new(SceneConfig { workers: 0, unreferenced_budget_bytes: 0, ..Default::default() });
        scene.sync(&SceneSyncInput { generation: 1, drawables: vec![part_desc(&v1, 1)], ..Default::default() });
        scene.mark_all_ready_resident();
        scene.sync(&SceneSyncInput { generation: 1, drawables: vec![part_desc(&v1, 1)], ..Default::default() });
        let k1 = scene.groups()[0].mesh;

        scene.sync(&SceneSyncInput { generation: 2, drawables: vec![part_desc(&v2, 1)], ..Default::default() });
        // v2 is ready but not uploaded: still drawing v1.
        assert_eq!(scene.groups()[0].mesh, k1);
        assert_eq!(scene.stats().drawables_waiting, 1);
        scene.mark_all_ready_resident();
        assert!(scene.needs_resync());
        scene.sync(&SceneSyncInput { generation: 2, drawables: vec![part_desc(&v2, 1)], ..Default::default() });
        assert_ne!(scene.groups()[0].mesh, k1);
        assert_eq!(scene.take_evicted(), vec![k1]);
    }

    #[test]
    fn worker_pool_ingests_meshes() {
        let meshes: Vec<BRepSceneMesh> = (0..12).map(|i| grid_mesh(6 + i, 10.0, i as f32, 1)).collect();
        let mut scene = RetainedScene::new(SceneConfig { workers: 3, ..Default::default() });
        let drawables: Vec<DrawableDesc> = meshes.iter().enumerate().map(|(i, m)| part_desc(m, i as u32)).collect();
        scene.sync(&SceneSyncInput { generation: 1, drawables: drawables.clone(), ..Default::default() });
        scene.wait_for_workers();
        scene.mark_all_ready_resident();
        scene.sync(&SceneSyncInput { generation: 1, drawables, ..Default::default() });
        assert_eq!(scene.records().len(), 12);
        assert_eq!(scene.groups().len(), 12);
        assert_eq!(scene.stats().drawables_waiting, 0);
    }
}
