//! Accelerated picking over the retained scene.
//!
//! * Two-level structure: a top-level BVH over instance world AABBs, and a per-mesh
//!   triangle BVH queried in mesh-local space (the world ray is transformed by the inverse
//!   instance matrix without renormalizing, so `t` stays a world-space parameter).
//! * Edge / vertex picking: the pixel tolerance becomes a world-space cone around the pick
//!   ray; only segments / vertices inside the cone (per-mesh segment / vertex BVH) are
//!   projected to screen. Candidates are ranked by the legacy score and only the best few
//!   get an occlusion raycast.
//! * Everything is shared through `Arc`, so a `PickScene` can be queried from any thread.

use std::collections::HashMap;
use std::sync::Arc;

use glam::{DMat4, Mat4};
use inventia_math::{Aabb3, DVec3, PlaneFrame3, Vec2};
use inventia_protocol::{EdgeRef, PartId};

use crate::bvh::{BuildAabb, Bvh, ConeRay};
use crate::camera::OrbitCamera;
use crate::scene_builder::BuiltGpuGeometry;
use crate::scene_cache::{CpuMesh, DrawableKind};

/// Occlusion raycasts are only spent on this many best-ranked edge / vertex candidates.
pub const MAX_OCCLUSION_TESTS: usize = 24;

#[derive(Clone, Debug)]
pub struct PickInstance {
    pub mesh: Arc<CpuMesh>,
    pub model: Mat4,
    model_d: DMat4,
    inv_d: Option<DMat4>,
    /// Smallest axis scale of `model` (1 for rigid transforms): converts world tolerances
    /// to mesh-local ones conservatively.
    min_scale: f64,
    pub kind: DrawableKind,
    pub tab_id: u64,
    pub part_id: PartId,
    pub visible: bool,
    pub transparent: bool,
    pub world_aabb: Option<Aabb3>,
    pub color: [f32; 4],
}

impl PickInstance {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mesh: Arc<CpuMesh>,
        model: Mat4,
        kind: DrawableKind,
        tab_id: u64,
        part_id: PartId,
        visible: bool,
        transparent: bool,
        world_aabb: Option<Aabb3>,
    ) -> Self {
        let model_d = model.as_dmat4();
        let det = model_d.determinant();
        let inv_d = (det.is_finite() && det.abs() > 1e-18).then(|| model_d.inverse());
        let min_scale = [model_d.x_axis.truncate(), model_d.y_axis.truncate(), model_d.z_axis.truncate()]
            .iter()
            .map(|c| c.length())
            .fold(f64::INFINITY, f64::min)
            .max(1e-9);
        Self {
            mesh,
            model,
            model_d,
            inv_d,
            min_scale,
            kind,
            tab_id,
            part_id,
            visible,
            transparent,
            world_aabb,
            color: [0.76, 0.80, 0.85, 1.0],
        }
    }

    pub fn with_color(mut self, color: [f32; 4]) -> Self {
        self.color = color;
        self
    }

    pub fn instance_id(&self) -> Option<u64> {
        self.kind.instance_id()
    }

    #[inline]
    fn local_ray(&self, ro: DVec3, rd: DVec3) -> Option<(DVec3, DVec3)> {
        let inv = self.inv_d?;
        Some((inv.transform_point3(ro), inv.transform_vector3(rd)))
    }

    #[inline]
    fn to_world(&self, p: [f32; 3]) -> DVec3 {
        // Same f32 path as the legacy pickers / renderer for bit-compatible screen positions.
        self.model.transform_point3(glam::Vec3::from_array(p)).as_dvec3()
    }

    #[inline]
    fn to_world_d(&self, p: DVec3) -> DVec3 {
        self.model_d.transform_point3(p)
    }
}

#[derive(Copy, Clone, Debug)]
pub struct SceneFaceHit {
    pub instance_index: usize,
    pub kind: DrawableKind,
    pub tab_id: u64,
    pub part_id: PartId,
    pub face_id: u32,
    /// World-space distance along the (unit) pick ray.
    pub distance_mm: f64,
    pub hit_world_mm: DVec3,
}

impl SceneFaceHit {
    pub fn instance_id(&self) -> Option<u64> {
        self.kind.instance_id()
    }
}

#[derive(Copy, Clone, Debug)]
pub struct SceneEdgeHit {
    pub instance_index: usize,
    pub kind: DrawableKind,
    /// `midpoint_mm` is in world space.
    pub edge_ref: EdgeRef,
    /// Camera depth of the closest point (same metric as the legacy `EdgePickHit`).
    pub distance_mm: f64,
    pub screen_dist_px: f32,
}

impl SceneEdgeHit {
    pub fn instance_id(&self) -> Option<u64> {
        self.kind.instance_id()
    }
}

#[derive(Copy, Clone, Debug)]
pub struct SceneVertexHit {
    /// `None` for extra (sketch) points.
    pub kind: Option<DrawableKind>,
    pub point_mm: DVec3,
    pub screen_dist_px: f32,
}

/// One entity under the cursor, from [`PickScene::pick_all`].
#[derive(Copy, Clone, Debug)]
pub enum SceneHit {
    /// `distance_mm` is the camera depth of the nearest hit of that face.
    Face(SceneFaceHit),
    Edge(SceneEdgeHit),
    /// `distance_mm`: camera depth of the vertex.
    Vertex { hit: SceneVertexHit, distance_mm: f64 },
}

impl SceneHit {
    /// Camera depth (ortho: along the view direction from the eye; perspective: from the eye).
    pub fn distance_mm(&self) -> f64 {
        match self {
            Self::Face(h) => h.distance_mm,
            Self::Edge(h) => h.distance_mm,
            Self::Vertex { distance_mm, .. } => *distance_mm,
        }
    }

    pub fn kind(&self) -> Option<DrawableKind> {
        match self {
            Self::Face(h) => Some(h.kind),
            Self::Edge(h) => Some(h.kind),
            Self::Vertex { hit, .. } => hit.kind,
        }
    }

    /// Tie order at equal depth: vertex, edge, face (the smaller entity first).
    fn rank(&self) -> u8 {
        match self {
            Self::Vertex { .. } => 0,
            Self::Edge(_) => 1,
            Self::Face(_) => 2,
        }
    }
}

/// Screen projection identical to `OrbitCamera::project_world_to_screen`, with the
/// view-projection matrix computed once per query instead of once per point.
#[derive(Copy, Clone, Debug)]
pub struct ScreenProjector {
    view_proj: Mat4,
    eye: DVec3,
    forward: DVec3,
    ortho: bool,
    w: f32,
    h: f32,
    tan_half_fov: f64,
    distance_mm: f64,
}

impl ScreenProjector {
    pub fn new(camera: &OrbitCamera, viewport_size: Vec2) -> Self {
        let (_, _, d32) = camera.basis();
        Self {
            view_proj: camera.view_proj(viewport_size),
            eye: camera.eye_position().as_dvec3(),
            forward: (-d32).as_dvec3().normalize_or_zero(),
            ortho: camera.orthographic,
            w: viewport_size.x.max(1.0),
            h: viewport_size.y.max(1.0),
            tan_half_fov: (0.5 * f64::from(camera.fov_y_rad)).tan(),
            distance_mm: f64::from(camera.distance_mm),
        }
    }

    #[inline]
    pub fn project(&self, world: DVec3) -> Option<(Vec2, f64)> {
        let clip = self.view_proj * world.as_vec3().extend(1.0);
        if !self.ortho && clip.w <= 1e-5 {
            return None;
        }
        let ndc = if self.ortho { clip.truncate() } else { clip.truncate() / clip.w };
        if ndc.z > 1.0 {
            return None;
        }
        let px = Vec2::new((ndc.x + 1.0) * 0.5 * self.w, (1.0 - ndc.y) * 0.5 * self.h);
        let depth = if self.ortho { (world - self.eye).dot(self.forward) } else { (world - self.eye).length() };
        Some((px, depth))
    }

    /// World-space cone around a pick ray covering `tol_px` pixels (with margin).
    pub fn cone(&self, ro: DVec3, rd: DVec3, tol_px: f32) -> ConeRay {
        let tol = f64::from(tol_px.max(0.0)) * 1.5 + 1.0;
        let h = f64::from(self.h);
        if self.ortho {
            let wpp = 2.0 * self.distance_mm * self.tan_half_fov / h;
            ConeRay { origin: ro, dir: rd, radius0: tol * wpp + 1e-4, radius_slope: 0.0 }
        } else {
            let slope = 2.0 * self.tan_half_fov / h;
            ConeRay { origin: ro, dir: rd, radius0: 1e-3, radius_slope: tol * slope }
        }
    }
}

#[inline]
fn point_segment_px(cursor: Vec2, s0: Vec2, s1: Vec2) -> (f32, f32) {
    let v = s1 - s0;
    let len_sq = v.length_squared();
    let t = if len_sq < 1e-6 { 0.0 } else { ((cursor - s0).dot(v) / len_sq).clamp(0.0, 1.0) };
    ((cursor - (s0 + v * t)).length(), t)
}

#[derive(Default)]
pub struct PickScene {
    instances: Vec<PickInstance>,
    tlas: Bvh,
    revision: u64,
    by_kind: HashMap<DrawableKind, usize>,
    by_part: HashMap<PartId, usize>,
    /// The section view: points with `dot(p, normal) > offset` are cut away and cannot be picked.
    section: std::sync::RwLock<Option<(DVec3, f64)>>,
}

impl PickScene {
    pub fn new(instances: Vec<PickInstance>, revision: u64) -> Self {
        let bounds: Vec<BuildAabb> = instances
            .iter()
            .map(|i| match (i.visible && i.inv_d.is_some(), i.world_aabb) {
                (true, Some(b)) if b.is_valid() => BuildAabb { min: b.min.as_dvec3(), max: b.max.as_dvec3() },
                _ => BuildAabb::EMPTY,
            })
            .collect();
        let mut by_kind = HashMap::with_capacity(instances.len());
        let mut by_part = HashMap::new();
        for (i, inst) in instances.iter().enumerate() {
            by_kind.insert(inst.kind, i);
            if let DrawableKind::Part { part_id, .. } = inst.kind {
                by_part.entry(part_id).or_insert(i);
            }
        }
        Self { tlas: Bvh::build(&bounds), instances, revision, by_kind, by_part, section: Default::default() }
    }

    /// Follows the section view (`None`: nothing is cut away), so hidden geometry is not picked.
    pub fn set_section(&self, section: Option<(DVec3, f64)>) {
        if let Ok(mut s) = self.section.write() {
            *s = section;
        }
    }
    fn section(&self) -> Option<(DVec3, f64)> {
        self.section.read().ok().and_then(|s| *s)
    }
    fn is_cut_away(section: Option<(DVec3, f64)>, p: DVec3) -> bool {
        section.is_some_and(|(n, d)| p.dot(n) > d + 1e-4)
    }
    /// The part of a ray the section leaves: distances from `ro`; `None` when all is cut away.
    fn kept_span(&self, ro: DVec3, rd: DVec3) -> Option<(f64, f64)> {
        let Some((n, d)) = self.section() else { return Some((0.0, f64::INFINITY)) };
        let (height, speed) = (ro.dot(n) - d, rd.dot(n));
        let cross = -height / speed;
        match (height > 0.0, speed > 0.0) {
            (true, _) if speed >= 0.0 => None,
            (true, _) => Some((cross, f64::INFINITY)),
            (false, true) => Some((0.0, cross)),
            (false, false) => Some((0.0, f64::INFINITY)),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn instances(&self) -> &[PickInstance] {
        &self.instances
    }
    pub fn is_empty(&self) -> bool {
        self.instances.is_empty()
    }
    /// `true` if the scene holds assembly instances (vs Part Studio parts).
    pub fn is_assembly(&self) -> bool {
        self.instances.iter().any(|i| matches!(i.kind, DrawableKind::Instance { .. }))
    }
    pub fn find_instance(&self, kind: DrawableKind) -> Option<&PickInstance> {
        self.by_kind.get(&kind).map(|&i| &self.instances[i])
    }
    /// Assembly instance by id (`O(1)`).
    pub fn find_assembly_instance(&self, instance_id: u64) -> Option<&PickInstance> {
        self.find_instance(DrawableKind::Instance { instance_id })
    }
    /// Part Studio body by part id (`O(1)`).
    pub fn find_part(&self, part_id: PartId) -> Option<&PickInstance> {
        self.by_part.get(&part_id).map(|&i| &self.instances[i])
    }
    pub fn total_triangles(&self) -> usize {
        self.instances.iter().map(|i| i.mesh.triangle_count()).sum()
    }

    /// Closest visible face along the ray. `rd` should be unit length.
    pub fn pick_face(&self, ro: DVec3, rd: DVec3) -> Option<SceneFaceHit> {
        let (start, end) = self.kept_span(ro, rd)?;
        let ro = ro + rd * start;
        let mut best: Option<(usize, u32, f64)> = None;
        self.tlas.closest_hit(ro, rd, end - start, |ii, best_t| {
            let inst = &self.instances[ii as usize];
            let (lo, ld) = inst.local_ray(ro, rd)?;
            let (tri, t) = inst.mesh.raycast(lo, ld, best_t)?;
            if t < best_t {
                best = Some((ii as usize, tri, t));
                Some(t)
            } else {
                None
            }
        })?;
        let (ii, tri, t) = best?;
        let inst = &self.instances[ii];
        Some(SceneFaceHit {
            instance_index: ii,
            kind: inst.kind,
            tab_id: inst.tab_id,
            part_id: inst.part_id,
            face_id: inst.mesh.tri_face_ids.get(tri as usize).copied().unwrap_or(0),
            distance_mm: start + t,
            hit_world_mm: ro + rd * t,
        })
    }

    /// Distance to the first visible surface along the ray.
    pub fn first_hit_distance(&self, ro: DVec3, rd: DVec3) -> Option<f64> {
        self.pick_face(ro, rd).map(|h| h.distance_mm)
    }

    /// `true` if any visible surface is hit before `max_t` along the (unit) ray.
    pub fn any_hit_before(&self, ro: DVec3, rd: DVec3, max_t: f64) -> bool {
        if max_t.is_nan() || max_t <= 0.0 {
            return false;
        }
        let Some((start, end)) = self.kept_span(ro, rd) else { return false };
        let (ro, max_t) = (ro + rd * start, max_t.min(end) - start);
        if max_t <= 0.0 {
            return false;
        }
        self.tlas.any_hit(ro, rd, max_t, |ii| {
            let inst = &self.instances[ii as usize];
            inst.local_ray(ro, rd).is_some_and(|(lo, ld)| inst.mesh.occludes(lo, ld, max_t))
        })
    }

    /// Legacy occlusion rule: `target` is hidden if a surface lies more than `depth_tol`
    /// in front of it as seen from `ro`.
    pub fn is_occluded(&self, ro: DVec3, target: DVec3, depth_tol: f64) -> bool {
        let d = target - ro;
        let dist = d.length();
        if dist < 1e-12 {
            return false;
        }
        self.any_hit_before(ro, d / dist, dist - depth_tol)
    }

    /// Closest visible B-rep edge within `pixel_tol` px, rejecting occluded edges.
    pub fn pick_edge(&self, camera: &OrbitCamera, cursor_px: Vec2, viewport: Vec2, pixel_tol: f32) -> Option<SceneEdgeHit> {
        if self.instances.is_empty() {
            return None;
        }
        let proj = ScreenProjector::new(camera, viewport);
        let (ro, rd) = camera.screen_ray(cursor_px, viewport);
        let min_face_depth = self.first_hit_distance(ro, rd);
        let depth_tol = (f64::from(camera.distance_mm) * 0.002).clamp(0.12, 0.65);
        let cone = proj.cone(ro, rd, pixel_tol);

        struct Cand {
            inst: usize,
            edge: u32,
            dist_px: f32,
            depth: f64,
            w_pt: DVec3,
            score: f64,
        }
        let section = self.section();
        let mut cands: Vec<Cand> = Vec::new();
        self.tlas.visit_cone(&cone, f64::INFINITY, |ii| {
            let inst = &self.instances[ii as usize];
            let Some((lo, ld)) = inst.local_ray(ro, rd) else { return true };
            let local = ConeRay {
                origin: lo,
                dir: ld,
                radius0: cone.radius0 / inst.min_scale,
                radius_slope: cone.radius_slope / inst.min_scale,
            };
            inst.mesh.seg_bvh.visit_cone(&local, f64::INFINITY, |seg| {
                let (a, b) = inst.mesh.segment(seg);
                let (w0, w1) = (inst.to_world(a), inst.to_world(b));
                let (Some((s0, _)), Some((s1, _))) = (proj.project(w0), proj.project(w1)) else {
                    return true;
                };
                let (dist_px, t) = point_segment_px(cursor_px, s0, s1);
                if dist_px > pixel_tol {
                    return true;
                }
                let w_pt = w0 + (w1 - w0) * f64::from(t);
                if Self::is_cut_away(section, w_pt) {
                    return true;
                }
                let Some((_, depth)) = proj.project(w_pt) else { return true };
                if min_face_depth.is_some_and(|fd| depth > fd + depth_tol) {
                    return true;
                }
                cands.push(Cand {
                    inst: ii as usize,
                    edge: inst.mesh.seg_edge[seg as usize],
                    dist_px,
                    depth,
                    w_pt,
                    score: f64::from(dist_px) + depth * 1e-5,
                });
                true
            });
            true
        });
        cands.sort_by(|a, b| a.score.total_cmp(&b.score));
        let winner = cands
            .iter()
            .take(MAX_OCCLUSION_TESTS)
            .find(|c| !self.is_occluded(ro, c.w_pt, depth_tol))?;

        let inst = &self.instances[winner.inst];
        Some(SceneEdgeHit {
            instance_index: winner.inst,
            kind: inst.kind,
            edge_ref: self.edge_ref(inst, winner.edge),
            distance_mm: winner.depth,
            screen_dist_px: winner.dist_px,
        })
    }

    /// Closest visible B-rep vertex (edge end points, cylinder axis origins) or extra point
    /// (e.g. sketch points) within `pixel_tol` px, rejecting occluded candidates.
    pub fn pick_vertex(
        &self,
        camera: &OrbitCamera,
        cursor_px: Vec2,
        viewport: Vec2,
        pixel_tol: f32,
        extra_points: &[DVec3],
    ) -> Option<SceneVertexHit> {
        let proj = ScreenProjector::new(camera, viewport);
        let (ro, rd) = camera.screen_ray(cursor_px, viewport);
        let min_face_depth = self.first_hit_distance(ro, rd);
        let depth_tol = (f64::from(camera.distance_mm) * 0.0025).clamp(0.15, 0.75);

        struct Cand {
            kind: Option<DrawableKind>,
            p: DVec3,
            dist_px: f32,
            score: f64,
        }
        let section = self.section();
        let mut cands: Vec<Cand> = Vec::new();
        let consider = |kind: Option<DrawableKind>, p: DVec3, cands: &mut Vec<Cand>| {
            let v_depth = (p - ro).dot(rd);
            if Self::is_cut_away(section, p) {
                return;
            }
            if min_face_depth.is_some_and(|fd| v_depth > fd + depth_tol) {
                return;
            }
            if let Some((s, _)) = proj.project(p) {
                let dist = (cursor_px - s).length();
                if dist <= pixel_tol {
                    cands.push(Cand { kind, p, dist_px: dist, score: f64::from(dist) + v_depth * 1e-5 });
                }
            }
        };

        if !self.instances.is_empty() {
            let cone = proj.cone(ro, rd, pixel_tol);
            self.tlas.visit_cone(&cone, f64::INFINITY, |ii| {
                let inst = &self.instances[ii as usize];
                let Some((lo, ld)) = inst.local_ray(ro, rd) else { return true };
                let local = ConeRay {
                    origin: lo,
                    dir: ld,
                    radius0: cone.radius0 / inst.min_scale,
                    radius_slope: cone.radius_slope / inst.min_scale,
                };
                inst.mesh.vertex_bvh.visit_cone(&local, f64::INFINITY, |vi| {
                    let p = inst.mesh.vertex_points[vi as usize];
                    // Legacy path transformed through f32; keep it for identical results.
                    let w = inst.to_world([p[0] as f32, p[1] as f32, p[2] as f32]);
                    consider(Some(inst.kind), w, &mut cands);
                    true
                });
                true
            });
        }
        for &p in extra_points {
            consider(None, p, &mut cands);
        }
        cands.sort_by(|a, b| a.score.total_cmp(&b.score));
        cands
            .iter()
            .take(MAX_OCCLUSION_TESTS)
            .find(|c| !self.is_occluded(ro, c.p, depth_tol))
            .map(|c| SceneVertexHit { kind: c.kind, point_mm: c.p, screen_dist_px: c.dist_px })
    }

    /// Everything under the cursor: every face the pick ray passes through and every
    /// B-rep edge / vertex within `pixel_tol` px of it, occluded ones included (not only the
    /// closest), one entry per entity (its nearest hit), sorted by camera depth (front to
    /// back; same depth metric as [`ScreenProjector::project`]).
    pub fn pick_all(&self, camera: &OrbitCamera, cursor_px: Vec2, viewport: Vec2, pixel_tol: f32) -> Vec<SceneHit> {
        if self.instances.is_empty() {
            return Vec::new();
        }
        let proj = ScreenProjector::new(camera, viewport);
        let (ro, rd) = camera.screen_ray(cursor_px, viewport);
        let section = self.section();
        let depth_of = |p: DVec3, fallback: f64| proj.project(p).map_or(fallback, |(_, d)| d);

        // Faces: every triangle hit, reduced to the nearest hit per (instance, face id).
        let mut faces: HashMap<(usize, u32), (f64, DVec3)> = HashMap::new();
        let ray = ConeRay { origin: ro, dir: rd, radius0: 0.0, radius_slope: 0.0 };
        self.tlas.visit_cone(&ray, f64::INFINITY, |ii| {
            let inst = &self.instances[ii as usize];
            let Some((lo, ld)) = inst.local_ray(ro, rd) else { return true };
            let local = ConeRay { origin: lo, dir: ld, radius0: 0.0, radius_slope: 0.0 };
            inst.mesh.tri_bvh.visit_cone(&local, f64::INFINITY, |p| {
                let t = inst.mesh.triangles[p as usize];
                let v = |k: usize| inst.mesh.positions[t[k] as usize].map(f64::from);
                if let Some(hit_t) = crate::bvh::ray_triangle(lo, ld, DVec3::from_array(v(0)), DVec3::from_array(v(1)), DVec3::from_array(v(2)))
                    && !Self::is_cut_away(section, ro + rd * hit_t)
                {
                    let face_id = inst.mesh.tri_face_ids.get(p as usize).copied().unwrap_or(0);
                    let e = faces.entry((ii as usize, face_id)).or_insert((f64::INFINITY, DVec3::ZERO));
                    if hit_t < e.0 {
                        *e = (hit_t, ro + rd * hit_t);
                    }
                }
                true
            });
            true
        });

        // Edges / vertices inside the pixel cone, reduced per entity to the closest point.
        let cone = proj.cone(ro, rd, pixel_tol);
        let mut edges: HashMap<(usize, u32), (f32, f64)> = HashMap::new();
        let mut verts: HashMap<(usize, [u64; 3]), (f32, f64, DVec3)> = HashMap::new();
        self.tlas.visit_cone(&cone, f64::INFINITY, |ii| {
            let inst = &self.instances[ii as usize];
            let Some((lo, ld)) = inst.local_ray(ro, rd) else { return true };
            let local = ConeRay { origin: lo, dir: ld, radius0: cone.radius0 / inst.min_scale, radius_slope: cone.radius_slope / inst.min_scale };
            inst.mesh.seg_bvh.visit_cone(&local, f64::INFINITY, |seg| {
                let (a, b) = inst.mesh.segment(seg);
                let (w0, w1) = (inst.to_world(a), inst.to_world(b));
                let (Some((s0, _)), Some((s1, _))) = (proj.project(w0), proj.project(w1)) else { return true };
                let (dist_px, t) = point_segment_px(cursor_px, s0, s1);
                if dist_px <= pixel_tol {
                    let w_pt = w0 + (w1 - w0) * f64::from(t);
                    if Self::is_cut_away(section, w_pt) {
                        return true;
                    }
                    let depth = depth_of(w_pt, f64::INFINITY);
                    let e = edges.entry((ii as usize, inst.mesh.seg_edge[seg as usize])).or_insert((f32::INFINITY, f64::INFINITY));
                    if depth < e.1 {
                        *e = (dist_px, depth);
                    }
                }
                true
            });
            inst.mesh.vertex_bvh.visit_cone(&local, f64::INFINITY, |vi| {
                let p = inst.mesh.vertex_points[vi as usize];
                let w = inst.to_world([p[0] as f32, p[1] as f32, p[2] as f32]);
                if !Self::is_cut_away(section, w)
                    && let Some((s, depth)) = proj.project(w)
                {
                    let dist = (cursor_px - s).length();
                    if dist <= pixel_tol {
                        // The same vertex is listed once per edge end / axis origin.
                        verts.entry((ii as usize, w.to_array().map(f64::to_bits))).or_insert((dist, depth, w));
                    }
                }
                true
            });
            true
        });

        let mut out: Vec<SceneHit> = Vec::with_capacity(faces.len() + edges.len() + verts.len());
        for ((ii, face_id), (t, hit)) in faces {
            let inst = &self.instances[ii];
            out.push(SceneHit::Face(SceneFaceHit {
                instance_index: ii,
                kind: inst.kind,
                tab_id: inst.tab_id,
                part_id: inst.part_id,
                face_id,
                distance_mm: depth_of(hit, t),
                hit_world_mm: hit,
            }));
        }
        for ((ii, edge), (dist_px, depth)) in edges {
            let inst = &self.instances[ii];
            out.push(SceneHit::Edge(SceneEdgeHit {
                instance_index: ii,
                kind: inst.kind,
                edge_ref: self.edge_ref(inst, edge),
                distance_mm: depth,
                screen_dist_px: dist_px,
            }));
        }
        for ((ii, _), (dist_px, depth, p)) in verts {
            out.push(SceneHit::Vertex { hit: SceneVertexHit { kind: Some(self.instances[ii].kind), point_mm: p, screen_dist_px: dist_px }, distance_mm: depth });
        }
        out.sort_by(|a, b| a.distance_mm().total_cmp(&b.distance_mm()).then(a.rank().cmp(&b.rank())));
        out
    }

    fn edge_ref(&self, inst: &PickInstance, edge: u32) -> EdgeRef {
        let e = &inst.mesh.edges[edge as usize];
        let pts = &inst.mesh.edge_points[e.first_point as usize..(e.first_point + e.point_count) as usize];
        let midpoint = if pts.len() == 2 {
            (inst.to_world(pts[0]) + inst.to_world(pts[1])) * 0.5
        } else {
            inst.to_world(pts[pts.len() / 2])
        };
        EdgeRef {
            part_id: if e.part_id != 0 { e.part_id } else { inst.part_id },
            edge_id: e.edge_id,
            local_edge_index: e.local_edge_index,
            midpoint_mm: midpoint.to_array(),
            pin: Default::default(),
        }
    }

    /// Mesh-local position of a world point for instance `index` (`None` if singular).
    pub fn world_to_instance_local(&self, index: usize, world: DVec3) -> Option<DVec3> {
        self.instances.get(index).and_then(|i| i.inv_d).map(|inv| inv.transform_point3(world))
    }

    /// World-space point of a mesh-local `f64` position of instance `index`.
    pub fn instance_point_to_world(&self, index: usize, local: DVec3) -> Option<DVec3> {
        self.instances.get(index).map(|i| i.to_world_d(local))
    }

    /// Section-view cap triangles and cut contours for all visible instances.
    pub fn build_section_caps(&self, frame: &PlaneFrame3) -> BuiltGpuGeometry {
        let mut out = BuiltGpuGeometry::default();
        for inst in &self.instances {
            if !inst.visible || inst.mesh.triangles.is_empty() {
                continue;
            }
            // Skip instances whose bounds do not straddle the plane.
            if let Some(b) = inst.world_aabb {
                let mut lo = f64::INFINITY;
                let mut hi = f64::NEG_INFINITY;
                for i in 0..8 {
                    let p = DVec3::new(
                        if i & 1 == 0 { b.min.x } else { b.max.x } as f64,
                        if i & 2 == 0 { b.min.y } else { b.max.y } as f64,
                        if i & 4 == 0 { b.min.z } else { b.max.z } as f64,
                    );
                    let d = (p - frame.origin).dot(frame.normal);
                    lo = lo.min(d);
                    hi = hi.max(d);
                }
                if lo > 1e-6 || hi < -1e-6 {
                    continue;
                }
            }
            let world: Vec<[f64; 3]> = inst.mesh.positions.iter().map(|p| inst.to_world(*p).to_array()).collect();
            let indices: &[u32] = bytemuck::cast_slice(&inst.mesh.triangles);
            crate::scene_builder::append_section_cap_for_triangles(
                &world,
                indices,
                inst.color,
                frame,
                &mut out.opaque_verts,
                &mut out.opaque_indices,
                &mut out.line_verts,
            );
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Box (rectangle) selection
// ---------------------------------------------------------------------------------------------

/// CAD rectangle-selection semantics, chosen by the drag direction on screen.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BoxSelectMode {
    /// Left -> right: only entities completely inside the box.
    Window,
    /// Right -> left: everything the box touches / crosses.
    Crossing,
}

impl BoxSelectMode {
    /// Window when the drag goes left -> right (or is vertical), crossing otherwise.
    pub fn from_drag(start_px: Vec2, end_px: Vec2) -> Self {
        if end_px.x >= start_px.x { Self::Window } else { Self::Crossing }
    }
}

/// Result of classifying a bounding box against a [`SelectionFrustum`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Containment {
    Outside,
    Partial,
    Inside,
}

/// The selection volume of a screen rectangle: four side planes plus the near plane
/// (unbounded towards the far side). Planes are `(n, d)` with `n . p + d >= 0` inside, so a
/// world frustum is moved to an instance's mesh space with `M^T * plane` (no inverse needed).
#[derive(Copy, Clone, Debug)]
pub struct SelectionFrustum {
    pub planes: [glam::DVec4; 5],
}

impl SelectionFrustum {
    /// Frustum of the pixel rectangle spanned by `a` and `b` (any corner order). Uses the
    /// exact view-projection of the renderer, so it agrees with what is drawn on screen.
    pub fn from_screen_rect(camera: &OrbitCamera, viewport: Vec2, a: Vec2, b: Vec2) -> Self {
        Self::from_view_proj(camera.view_proj(viewport).as_dmat4(), viewport, a, b)
    }

    pub fn from_view_proj(view_proj: DMat4, viewport: Vec2, a: Vec2, b: Vec2) -> Self {
        let w = f64::from(viewport.x.max(1.0));
        let h = f64::from(viewport.y.max(1.0));
        let to_ndc_x = |px: f32| f64::from(px) / w * 2.0 - 1.0;
        let to_ndc_y = |py: f32| 1.0 - f64::from(py) / h * 2.0;
        let (x0, x1) = (to_ndc_x(a.x.min(b.x)), to_ndc_x(a.x.max(b.x)));
        let (y0, y1) = (to_ndc_y(a.y.max(b.y)), to_ndc_y(a.y.min(b.y)));
        let r0 = view_proj.row(0);
        let r1 = view_proj.row(1);
        let r2 = view_proj.row(2);
        let r3 = view_proj.row(3);
        Self {
            planes: [
                r0 - r3 * x0, // x_ndc >= x0
                r3 * x1 - r0, // x_ndc <= x1
                r1 - r3 * y0, // y_ndc >= y0
                r3 * y1 - r1, // y_ndc <= y1
                r3 - r2,      // z_ndc <= 1 (reversed-Z: beyond the near plane; implies w > 0)
            ],
        }
    }

    /// The same volume expressed in the local space of an instance with matrix `model`.
    pub fn to_local(&self, model: &DMat4) -> Self {
        let mt = model.transpose();
        Self { planes: self.planes.map(|p| mt * p) }
    }

    #[inline]
    fn eval(p: &glam::DVec4, x: DVec3) -> f64 {
        p.x * x.x + p.y * x.y + p.z * x.z + p.w
    }

    #[inline]
    pub fn contains_point(&self, x: DVec3) -> bool {
        self.planes.iter().all(|p| Self::eval(p, x) >= 0.0)
    }

    /// Conservative box classification (exact `Inside` / `Outside`, `Partial` otherwise).
    pub fn classify_aabb(&self, min: DVec3, max: DVec3) -> Containment {
        let mut inside = true;
        for p in &self.planes {
            let hi = DVec3::new(
                if p.x >= 0.0 { max.x } else { min.x },
                if p.y >= 0.0 { max.y } else { min.y },
                if p.z >= 0.0 { max.z } else { min.z },
            );
            let lo = DVec3::new(
                if p.x >= 0.0 { min.x } else { max.x },
                if p.y >= 0.0 { min.y } else { max.y },
                if p.z >= 0.0 { min.z } else { max.z },
            );
            if Self::eval(p, hi) < 0.0 {
                return Containment::Outside;
            }
            if Self::eval(p, lo) < 0.0 {
                inside = false;
            }
        }
        if inside { Containment::Inside } else { Containment::Partial }
    }

    /// Exact convex-polygon test: clips the triangle against every plane.
    pub fn intersects_triangle(&self, a: DVec3, b: DVec3, c: DVec3) -> bool {
        let mut poly = [DVec3::ZERO; 12];
        let mut tmp = [DVec3::ZERO; 12];
        poly[..3].copy_from_slice(&[a, b, c]);
        let mut n = 3usize;
        for p in &self.planes {
            let mut m = 0usize;
            for i in 0..n {
                let cur = poly[i];
                let nxt = poly[(i + 1) % n];
                let dc = Self::eval(p, cur);
                let dn = Self::eval(p, nxt);
                if dc >= 0.0 && m < tmp.len() {
                    tmp[m] = cur;
                    m += 1;
                }
                if ((dc >= 0.0) != (dn >= 0.0)) && m < tmp.len() {
                    let t = dc / (dc - dn);
                    tmp[m] = cur + (nxt - cur) * t;
                    m += 1;
                }
            }
            if m == 0 {
                return false;
            }
            poly[..m].copy_from_slice(&tmp[..m]);
            n = m;
        }
        true
    }

    /// Exact segment test (parametric clipping).
    pub fn intersects_segment(&self, a: DVec3, b: DVec3) -> bool {
        let (mut t0, mut t1) = (0.0f64, 1.0f64);
        for p in &self.planes {
            let da = Self::eval(p, a);
            let db = Self::eval(p, b);
            if da < 0.0 && db < 0.0 {
                return false;
            }
            if da < 0.0 {
                t0 = t0.max(da / (da - db));
            } else if db < 0.0 {
                t1 = t1.min(da / (da - db));
            }
            if t0 > t1 {
                return false;
            }
        }
        true
    }
}

/// Visits BVH primitives against a frustum. `visit(prim, fully_inside)`: `fully_inside` is
/// `true` when the primitive's node box lies completely inside the frustum.
fn visit_frustum(bvh: &Bvh, fr: &SelectionFrustum, mut visit: impl FnMut(u32, bool) -> bool) {
    if bvh.nodes.is_empty() {
        return;
    }
    // (node, known fully inside)
    let mut stack: Vec<(u32, bool)> = Vec::with_capacity(64);
    stack.push((0, false));
    while let Some((ni, known_inside)) = stack.pop() {
        let node = &bvh.nodes[ni as usize];
        let inside = known_inside || {
            let min = DVec3::new(f64::from(node.min[0]), f64::from(node.min[1]), f64::from(node.min[2]));
            let max = DVec3::new(f64::from(node.max[0]), f64::from(node.max[1]), f64::from(node.max[2]));
            match fr.classify_aabb(min, max) {
                Containment::Outside => continue,
                Containment::Inside => true,
                Containment::Partial => false,
            }
        };
        if node.is_leaf() {
            let s = node.start as usize;
            for &p in &bvh.prims[s..s + node.count as usize] {
                if !visit(p, inside) {
                    return;
                }
            }
        } else {
            stack.push((node.start, inside));
            stack.push((node.start + 1, inside));
        }
    }
}

/// Window / crossing test of one mesh (positions + triangle indices + polyline segments, all
/// in mesh space) against a world frustum. Brute-force reference / fallback for callers
/// without a [`PickScene`]; `PickScene::box_select` gives the same answers using the BVHs.
pub fn mesh_in_selection(
    world: &SelectionFrustum,
    model: &DMat4,
    positions: &[[f32; 3]],
    triangles: &[u32],
    segments: &[([f32; 3], [f32; 3])],
    mode: BoxSelectMode,
) -> bool {
    let local = world.to_local(model);
    let p = |v: [f32; 3]| DVec3::new(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]));
    match mode {
        BoxSelectMode::Window => {
            !(positions.is_empty() && segments.is_empty())
                && positions.iter().all(|&v| local.contains_point(p(v)))
                && segments.iter().all(|&(a, b)| local.contains_point(p(a)) && local.contains_point(p(b)))
        }
        BoxSelectMode::Crossing => {
            triangles.as_chunks::<3>().0.iter().any(|t| {
                let v = |i: u32| positions.get(i as usize).copied().map(p);
                matches!((v(t[0]), v(t[1]), v(t[2])), (Some(a), Some(b), Some(c)) if local.intersects_triangle(a, b, c))
            }) || segments.iter().any(|&(a, b)| local.intersects_segment(p(a), p(b)))
        }
    }
}

impl PickInstance {
    /// Window / crossing test of this instance against a world-space selection frustum.
    pub fn in_selection(&self, world: &SelectionFrustum, mode: BoxSelectMode) -> bool {
        if !self.visible {
            return false;
        }
        // Fast paths on the world AABB.
        if let Some(b) = self.world_aabb.filter(|b| b.is_valid()) {
            match world.classify_aabb(b.min.as_dvec3(), b.max.as_dvec3()) {
                Containment::Outside => return false,
                Containment::Inside => return true,
                Containment::Partial => {}
            }
        }
        let local = world.to_local(&self.model_d);
        let mesh = &self.mesh;
        let pt = |v: [f32; 3]| DVec3::new(f64::from(v[0]), f64::from(v[1]), f64::from(v[2]));
        match mode {
            BoxSelectMode::Window => {
                if mesh.positions.is_empty() && mesh.edge_points.is_empty() {
                    return false;
                }
                // Precise: every mesh vertex (and edge polyline point) must be inside.
                mesh.positions.iter().all(|&v| local.contains_point(pt(v)))
                    && mesh.edge_points.iter().all(|&v| local.contains_point(pt(v)))
            }
            BoxSelectMode::Crossing => {
                let mut hit = false;
                visit_frustum(&mesh.tri_bvh, &local, |tri, fully_inside| {
                    let Some(t) = mesh.triangles.get(tri as usize) else { return true };
                    if fully_inside {
                        hit = true;
                        return false;
                    }
                    let v = t.map(|i| mesh.positions.get(i as usize).copied().map(pt).unwrap_or(DVec3::ZERO));
                    if local.intersects_triangle(v[0], v[1], v[2]) {
                        hit = true;
                        return false;
                    }
                    true
                });
                if !hit {
                    visit_frustum(&mesh.seg_bvh, &local, |seg, fully_inside| {
                        let (a, b) = mesh.segment(seg);
                        if fully_inside || local.intersects_segment(pt(a), pt(b)) {
                            hit = true;
                            return false;
                        }
                        true
                    });
                }
                hit
            }
        }
    }
}

impl PickScene {
    /// Indices of visible instances selected by a screen rectangle (window or crossing).
    /// Occluded instances are included (standard CAD behaviour); hidden ones never are.
    /// The top-level BVH culls whole subtrees outside the rectangle and accepts whole
    /// subtrees inside it, so the cost scales with the instances on the box boundary.
    pub fn box_select(&self, world: &SelectionFrustum, mode: BoxSelectMode) -> Vec<usize> {
        let mut out = Vec::new();
        visit_frustum(&self.tlas, world, |ii, fully_inside| {
            let inst = &self.instances[ii as usize];
            if inst.visible && (fully_inside || inst.in_selection(world, mode)) {
                out.push(ii as usize);
            }
            true
        });
        out.sort_unstable();
        out
    }

    /// Point of the visible geometry closest to the cursor ray within `pixel_tol`: the face
    /// hit under the cursor if any, otherwise the nearest edge point (by screen distance) in
    /// a cone around the ray. Used as the orbit / zoom pivot. No occlusion test (a pivot on
    /// a hidden edge near the silhouette is harmless).
    pub fn nearest_point_to_cursor(&self, camera: &OrbitCamera, cursor_px: Vec2, viewport: Vec2, pixel_tol: f32) -> Option<DVec3> {
        let (ro, rd) = camera.screen_ray(cursor_px, viewport);
        if let Some(h) = self.pick_face(ro, rd) {
            return Some(h.hit_world_mm);
        }
        if self.instances.is_empty() {
            return None;
        }
        let proj = ScreenProjector::new(camera, viewport);
        let cone = proj.cone(ro, rd, pixel_tol);
        let mut best: Option<(f32, DVec3)> = None;
        self.tlas.visit_cone(&cone, f64::INFINITY, |ii| {
            let inst = &self.instances[ii as usize];
            let Some((lo, ld)) = inst.local_ray(ro, rd) else { return true };
            let local = ConeRay {
                origin: lo,
                dir: ld,
                radius0: cone.radius0 / inst.min_scale,
                radius_slope: cone.radius_slope / inst.min_scale,
            };
            inst.mesh.seg_bvh.visit_cone(&local, f64::INFINITY, |seg| {
                let (a, b) = inst.mesh.segment(seg);
                let (w0, w1) = (inst.to_world(a), inst.to_world(b));
                if let (Some((s0, _)), Some((s1, _))) = (proj.project(w0), proj.project(w1)) {
                    let (d, t) = point_segment_px(cursor_px, s0, s1);
                    if d <= pixel_tol && best.is_none_or(|(bd, _)| d < bd) {
                        best = Some((d, w0 + (w1 - w0) * f64::from(t)));
                    }
                }
                true
            });
            true
        });
        best.map(|(_, p)| p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bvh::ray_triangle;
    use crate::scene_cache::tests::grid_mesh;
    use crate::scene_cache::{DrawableDesc, MeshKey, RetainedScene, SceneSyncInput};
    use inventia_math::Vec3;
    use inventia_protocol::BRepSceneMesh;

    fn brute_face(scene: &PickScene, ro: DVec3, rd: DVec3) -> Option<(usize, f64)> {
        let mut best: Option<(usize, f64)> = None;
        for (ii, inst) in scene.instances().iter().enumerate() {
            if !inst.visible {
                continue;
            }
            for t in &inst.mesh.triangles {
                let v = t.map(|i| inst.model.as_dmat4().transform_point3(DVec3::from_array(inst.mesh.positions[i as usize].map(f64::from))));
                if let Some(h) = ray_triangle(ro, rd, v[0], v[1], v[2])
                    && best.is_none_or(|b| h < b.1)
                {
                    best = Some((ii, h));
                }
            }
        }
        best
    }

    fn assembly_scene(meshes: &[BRepSceneMesh], copies: usize, seed: u64) -> (RetainedScene, Vec<Mat4>) {
        let mut rng = crate::bvh::tests::Rng::new(seed);
        let mut mats = Vec::new();
        let mut drawables = Vec::new();
        for c in 0..copies {
            for (mi, m) in meshes.iter().enumerate() {
                let model = Mat4::from_translation(Vec3::new(
                    rng.range(-200.0, 200.0) as f32,
                    rng.range(-200.0, 200.0) as f32,
                    rng.range(-50.0, 50.0) as f32,
                )) * Mat4::from_euler(glam::EulerRot::XYZ, rng.range(0.0, 6.0) as f32, rng.range(0.0, 6.0) as f32, rng.range(0.0, 6.0) as f32);
                mats.push(model);
                drawables.push(DrawableDesc {
                    kind: DrawableKind::Instance { instance_id: (c * meshes.len() + mi) as u64 + 1 },
                    source_tab: 1,
                    source_part: mi as u32,
                    mesh: m,
                    model,
                    color: [0.5; 4],
                    visible: (c + mi) % 13 != 5,
                    transparent: false,
                    selected: false,
                    highlight_edges: false,
                });
            }
        }
        let mut scene = RetainedScene::new_synchronous();
        let input = SceneSyncInput { generation: 1, drawables, ..Default::default() };
        scene.sync(&input);
        scene.mark_all_ready_resident();
        scene.sync(&input);
        (scene, mats)
    }

    /// What the section view cuts away is neither picked nor in the way.
    #[test]
    fn the_cut_away_half_is_not_picked() {
        let (mut scene, _) = assembly_scene(&[grid_mesh(4, 30.0, 0.0, 1)], 1, 5);
        let ps = scene.pick_scene();
        let b = ps.instances()[0].world_aabb.unwrap();
        let mid = b.center().as_dvec3();
        let (ro, rd) = (mid + DVec3::Z * 500.0, -DVec3::Z);
        let hit = ps.pick_face(ro, rd).expect("the mesh is hit").hit_world_mm;
        for (section, seen) in [
            (Some((DVec3::Z, hit.z - 1.0)), false),
            (Some((DVec3::Z, hit.z + 1.0)), true),
            (Some((-DVec3::Z, 1.0 - hit.z)), true),
            (Some((-DVec3::Z, -1.0 - hit.z)), false),
            (Some((DVec3::X, hit.x - 1.0)), false),
            (Some((DVec3::X, hit.x + 1.0)), true),
            (None, true),
        ] {
            ps.set_section(section);
            let got = ps.pick_face(ro, rd);
            assert_eq!(got.is_some(), seen, "{section:?}");
            assert_eq!(ps.any_hit_before(ro, rd, 1000.0), seen, "{section:?}");
            if let Some(h) = got {
                assert!((h.distance_mm - 500.0 - (mid.z - hit.z)).abs() < 1e-3 && (h.hit_world_mm - hit).length() < 1e-3);
            }
        }
    }

    #[test]
    fn transformed_instances_face_pick_equals_brute_force() {
        let meshes: Vec<BRepSceneMesh> = (0..4).map(|i| grid_mesh(6 + i, 30.0, 0.0, 10 * i as u32 + 1)).collect();
        let (mut scene, _) = assembly_scene(&meshes, 12, 99);
        let ps = scene.pick_scene();
        let mut rng = crate::bvh::tests::Rng::new(5);
        let mut hits = 0;
        for _ in 0..500 {
            let ro = DVec3::new(rng.range(-300.0, 300.0), rng.range(-300.0, 300.0), 400.0);
            let target = DVec3::new(rng.range(-200.0, 200.0), rng.range(-200.0, 200.0), rng.range(-50.0, 50.0));
            let rd = (target - ro).normalize();
            let fast = ps.pick_face(ro, rd);
            let brute = brute_face(&ps, ro, rd);
            match (fast, brute) {
                (None, None) => {}
                (Some(f), Some(b)) => {
                    hits += 1;
                    assert!((f.distance_mm - b.1).abs() < 1e-6, "{} vs {}", f.distance_mm, b.1);
                }
                other => panic!("mismatch {other:?}"),
            }
            assert_eq!(ps.any_hit_before(ro, rd, f64::INFINITY), brute.is_some());
        }
        assert!(hits > 20, "test rays should hit something ({hits})");
    }

    fn camera_looking_down(distance: f32) -> OrbitCamera {
        let mut cam = OrbitCamera { target: Vec3::new(5.0, 5.0, 0.0), distance_mm: distance, ..Default::default() };
        cam.set_view_direction(Vec3::new(0.0, -0.001, 1.0));
        cam
    }

    #[test]
    fn edge_and_vertex_pick_candidates_and_occlusion() {
        let vp = Vec2::new(800.0, 600.0);
        // Lower plate (z=0) with edges, and an upper plate (z=5) covering x in [0,10], y in [0,10].
        let lower = grid_mesh(4, 10.0, 0.0, 1);
        let mut drawables = vec![DrawableDesc {
            kind: DrawableKind::Part { tab_id: 1, part_id: 1 },
            source_tab: 1,
            source_part: 1,
            mesh: &lower,
            model: Mat4::IDENTITY,
            color: [0.5; 4],
            visible: true,
            transparent: false,
            selected: false,
            highlight_edges: false,
        }];
        let mut scene = RetainedScene::new_synchronous();
        let input = SceneSyncInput { generation: 1, drawables: drawables.clone(), ..Default::default() };
        scene.sync(&input);
        scene.mark_all_ready_resident();
        scene.sync(&input);
        let cam = camera_looking_down(60.0);
        let ps = scene.pick_scene();

        // Edge 102 runs along x=10 (screen right of center): cursor on its projection.
        let (s, _) = ScreenProjector::new(&cam, vp).project(DVec3::new(10.0, 5.0, 0.0)).expect("projects");
        let hit = ps.pick_edge(&cam, s + Vec2::new(2.0, 0.0), vp, 7.0).expect("edge hit");
        assert_eq!(hit.edge_ref.edge_id, 102, "grid_mesh edge ids are face_base + 100/101");
        assert!(hit.screen_dist_px <= 7.0);
        assert!(ps.pick_edge(&cam, s + Vec2::new(40.0, 0.0), vp, 7.0).is_none());

        // Vertex at (10, 0, 0) is an edge end point.
        let (sv, _) = ScreenProjector::new(&cam, vp).project(DVec3::new(10.0, 0.0, 0.0)).expect("projects");
        let v = ps.pick_vertex(&cam, sv + Vec2::new(1.0, 1.0), vp, 8.0, &[]).expect("vertex hit");
        assert!((v.point_mm - DVec3::new(10.0, 0.0, 0.0)).length() < 1e-4);
        // Extra (sketch) points participate.
        let extra = [DVec3::new(3.0, 3.0, 0.0)];
        let (se, _) = ScreenProjector::new(&cam, vp).project(extra[0]).expect("projects");
        let v2 = ps.pick_vertex(&cam, se, vp, 8.0, &extra).expect("extra hit");
        assert!(v2.kind.is_none());

        // Add an occluding plate above: the lower edge must now be rejected.
        let mut upper = grid_mesh(2, 30.0, 0.0, 50);
        upper.edges.clear();
        for p in &mut upper.positions_mm {
            p[0] -= 10.0;
            p[1] -= 10.0;
            p[2] = 5.0;
        }
        drawables.push(DrawableDesc {
            kind: DrawableKind::Part { tab_id: 1, part_id: 2 },
            source_tab: 1,
            source_part: 2,
            mesh: &upper,
            ..drawables[0].clone()
        });
        let input = SceneSyncInput { generation: 2, drawables, ..Default::default() };
        scene.sync(&input);
        scene.mark_all_ready_resident();
        scene.sync(&input);
        let ps = scene.pick_scene();
        assert!(ps.pick_edge(&cam, s + Vec2::new(2.0, 0.0), vp, 7.0).is_none(), "edge is covered by the upper plate");
        assert!(ps.pick_vertex(&cam, sv, vp, 8.0, &[]).is_none(), "vertex is covered by the upper plate");
        let f = ps.pick_face(cam.screen_ray(s, vp).0, cam.screen_ray(s, vp).1).expect("upper face");
        assert_eq!(f.part_id, 2);
        let _ = MeshKey { tab_id: 0, part_id: 0, fingerprint: 0 };
    }

    fn plates_scene(items: &[(Mat4, bool)], plate: &BRepSceneMesh) -> RetainedScene {
        let drawables: Vec<DrawableDesc> = items
            .iter()
            .enumerate()
            .map(|(i, &(model, visible))| DrawableDesc {
                kind: DrawableKind::Instance { instance_id: i as u64 + 1 },
                source_tab: 1,
                source_part: 1,
                mesh: plate,
                model,
                color: [0.5; 4],
                visible,
                transparent: false,
                selected: false,
                highlight_edges: false,
            })
            .collect();
        let mut scene = RetainedScene::new_synchronous();
        let input = SceneSyncInput { generation: 1, drawables, ..Default::default() };
        scene.sync(&input);
        scene.mark_all_ready_resident();
        scene.sync(&input);
        scene
    }

    fn selected_ids(ps: &PickScene, fr: &SelectionFrustum, mode: BoxSelectMode) -> Vec<u64> {
        let mut ids: Vec<u64> = ps.box_select(fr, mode).into_iter().filter_map(|i| ps.instances()[i].instance_id()).collect();
        ids.sort_unstable();
        ids
    }

    fn top_cam(ortho: bool) -> OrbitCamera {
        let mut cam = OrbitCamera { target: Vec3::ZERO, distance_mm: 200.0, orthographic: ortho, ..Default::default() };
        cam.set_view_direction(Vec3::new(0.0, -0.001, 1.0));
        cam
    }

    #[test]
    fn box_select_window_vs_crossing() {
        let plate = grid_mesh(3, 10.0, 0.0, 1); // [0,10]^2 at z = 0
        let t = |x: f32, y: f32| Mat4::from_translation(Vec3::new(x, y, 0.0));
        // 1: inside, 2: straddles the right border, 3: outside, 4: hidden but inside,
        // 5: inside but rotated 30 deg about Z (and tilted) around its own center.
        let rotated = t(-15.0, -15.0)
            * Mat4::from_translation(Vec3::new(5.0, 5.0, 0.0))
            * Mat4::from_rotation_z(0.5)
            * Mat4::from_rotation_x(0.3)
            * Mat4::from_translation(Vec3::new(-5.0, -5.0, 0.0));
        let items = [(t(-5.0, -5.0), true), (t(15.0, 0.0), true), (t(60.0, 60.0), true), (t(-5.0, -20.0), true), (rotated, true)];
        let mut items = items.to_vec();
        items[3].1 = false;
        let mut scene = plates_scene(&items, &plate);
        let ps = scene.pick_scene();
        let vp = Vec2::new(800.0, 600.0);
        for ortho in [true, false] {
            let cam = top_cam(ortho);
            let proj = ScreenProjector::new(&cam, vp);
            // Box over world [-20, 20] x [-25, 8].
            let (a, _) = proj.project(DVec3::new(-20.0, 8.0, 0.0)).expect("on screen");
            let (b, _) = proj.project(DVec3::new(20.0, -25.0, 0.0)).expect("on screen");
            let fr = SelectionFrustum::from_screen_rect(&cam, vp, a, b);
            assert_eq!(selected_ids(&ps, &fr, BoxSelectMode::Window), vec![1, 5], "ortho={ortho}");
            assert_eq!(selected_ids(&ps, &fr, BoxSelectMode::Crossing), vec![1, 2, 5], "ortho={ortho}");
            // Drag direction decides the mode.
            assert_eq!(BoxSelectMode::from_drag(a, b), BoxSelectMode::Window);
            assert_eq!(BoxSelectMode::from_drag(b, a), BoxSelectMode::Crossing);
            // A box entirely inside one plate: crossing selects it (touches), window does not.
            let (c, _) = proj.project(DVec3::new(-4.0, 4.0, 0.0)).expect("on screen");
            let (d, _) = proj.project(DVec3::new(-2.0, 2.0, 0.0)).expect("on screen");
            let fr2 = SelectionFrustum::from_screen_rect(&cam, vp, c, d);
            assert_eq!(selected_ids(&ps, &fr2, BoxSelectMode::Crossing), vec![1]);
            assert!(selected_ids(&ps, &fr2, BoxSelectMode::Window).is_empty());
        }
    }

    #[test]
    fn box_select_partially_outside_view_and_behind_camera() {
        let plate = grid_mesh(2, 40.0, 0.0, 1);
        let items = [
            // Half of it is beyond the right edge of the viewport.
            (Mat4::from_translation(Vec3::new(30.0, -20.0, 0.0)), true),
            // Above the perspective eye (eye at z = 200): behind the camera.
            (Mat4::from_translation(Vec3::new(-20.0, -20.0, 260.0)), true),
            // Fully visible.
            (Mat4::from_translation(Vec3::new(-20.0, -20.0, -10.0)) * Mat4::from_scale(Vec3::splat(0.25)), true),
        ];
        let mut scene = plates_scene(&items, &plate);
        let ps = scene.pick_scene();
        let vp = Vec2::new(400.0, 400.0);
        let cam = top_cam(false);
        let fr = SelectionFrustum::from_screen_rect(&cam, vp, Vec2::ZERO, vp);
        assert_eq!(selected_ids(&ps, &fr, BoxSelectMode::Crossing), vec![1, 3]);
        assert_eq!(selected_ids(&ps, &fr, BoxSelectMode::Window), vec![3]);
        assert!(!fr.contains_point(DVec3::new(0.0, 0.0, 260.0)), "behind the eye");
    }

    #[test]
    fn box_select_bvh_matches_brute_force() {
        let meshes: Vec<BRepSceneMesh> = (0..3).map(|i| grid_mesh(4 + i, 20.0, 0.0, 10 * i as u32 + 1)).collect();
        let (mut scene, _) = assembly_scene(&meshes, 20, 7);
        let ps = scene.pick_scene();
        let vp = Vec2::new(1024.0, 768.0);
        let mut rng = crate::bvh::tests::Rng::new(3);
        for persp in [false, true] {
            let mut cam = OrbitCamera { target: Vec3::ZERO, distance_mm: 900.0, orthographic: !persp, ..Default::default() };
            cam.set_isometric();
            for _ in 0..40 {
                let a = Vec2::new(rng.range(0.0, 1024.0) as f32, rng.range(0.0, 768.0) as f32);
                let b = Vec2::new(rng.range(0.0, 1024.0) as f32, rng.range(0.0, 768.0) as f32);
                let fr = SelectionFrustum::from_screen_rect(&cam, vp, a, b);
                for mode in [BoxSelectMode::Window, BoxSelectMode::Crossing] {
                    let fast = ps.box_select(&fr, mode);
                    let brute: Vec<usize> = ps
                        .instances()
                        .iter()
                        .enumerate()
                        .filter(|(_, inst)| {
                            let segs: Vec<([f32; 3], [f32; 3])> = (0..inst.mesh.seg_edge.len() as u32).map(|s| inst.mesh.segment(s)).collect();
                            let idx: &[u32] = bytemuck::cast_slice(&inst.mesh.triangles);
                            inst.visible && mesh_in_selection(&fr, &inst.model.as_dmat4(), &inst.mesh.positions, idx, &segs, mode)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    assert_eq!(fast, brute, "mode {mode:?} persp {persp}");
                }
            }
        }
    }

    #[test]
    fn nearest_point_prefers_face_then_edge() {
        let plate = grid_mesh(2, 10.0, 0.0, 1);
        let mut scene = plates_scene(&[(Mat4::IDENTITY, true)], &plate);
        let ps = scene.pick_scene();
        let vp = Vec2::new(800.0, 600.0);
        let cam = top_cam(true);
        let proj = ScreenProjector::new(&cam, vp);
        let (s, _) = proj.project(DVec3::new(5.0, 5.0, 0.0)).expect("on screen");
        let p = ps.nearest_point_to_cursor(&cam, s, vp, 20.0).expect("face hit");
        assert!((p - DVec3::new(5.0, 5.0, 0.0)).length() < 1e-3);
        // Just outside the plate's x = 10 edge: snaps to the edge point.
        let (s2, _) = proj.project(DVec3::new(10.0, 5.0, 0.0)).expect("on screen");
        let p2 = ps.nearest_point_to_cursor(&cam, s2 + Vec2::new(6.0, 0.0), vp, 20.0).expect("edge near");
        assert!((p2 - DVec3::new(10.0, 5.0, 0.0)).length() < 0.2, "{p2:?}");
        assert!(ps.nearest_point_to_cursor(&cam, s2 + Vec2::new(200.0, 0.0), vp, 20.0).is_none());
    }

    /// Synthetic scale test: 5,000 instances of a 2k-triangle mesh + 500 unique meshes.
    /// Asserts that face picks stay far below a frame budget and that transform / selection
    /// edits only touch instance records (no geometry work).
    #[test]
    fn large_assembly_pick_and_edit_budget() {
        let shared = grid_mesh(32, 20.0, 0.0, 1); // 2,048 triangles
        let uniques: Vec<BRepSceneMesh> = (0..500).map(|i| grid_mesh(4 + (i % 5), 8.0, 0.0, 1 + i as u32)).collect();
        let mut rng = crate::bvh::tests::Rng::new(1234);
        let mut drawables = Vec::new();
        let place = |rng: &mut crate::bvh::tests::Rng| {
            Mat4::from_translation(Vec3::new(rng.range(-2000.0, 2000.0) as f32, rng.range(-2000.0, 2000.0) as f32, rng.range(-300.0, 300.0) as f32))
                * Mat4::from_rotation_z(rng.range(0.0, std::f64::consts::TAU) as f32)
        };
        for i in 0..5000u64 {
            drawables.push(DrawableDesc {
                kind: DrawableKind::Instance { instance_id: i + 1 },
                source_tab: 1,
                source_part: 1,
                mesh: &shared,
                model: place(&mut rng),
                color: [0.6; 4],
                visible: true,
                transparent: false,
                selected: false,
                highlight_edges: false,
            });
        }
        for (i, m) in uniques.iter().enumerate() {
            drawables.push(DrawableDesc {
                kind: DrawableKind::Instance { instance_id: 10_000 + i as u64 },
                source_tab: 2,
                source_part: i as u32,
                mesh: m,
                model: place(&mut rng),
                color: [0.6; 4],
                visible: true,
                transparent: false,
                selected: false,
                highlight_edges: false,
            });
        }
        let mut scene = RetainedScene::new(crate::scene_cache::SceneConfig::default());
        let t_ingest = web_time::Instant::now();
        let input = SceneSyncInput { generation: 1, drawables: drawables.clone(), ..Default::default() };
        scene.sync(&input);
        scene.wait_for_workers();
        scene.mark_all_ready_resident();
        scene.sync(&input);
        let ingest_ms = t_ingest.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(scene.stats().meshes_submitted, 501);
        assert_eq!(scene.records().len(), 5500);

        let t_tlas = web_time::Instant::now();
        let ps = scene.pick_scene();
        let tlas_ms = t_tlas.elapsed().as_secs_f64() * 1000.0;
        assert!(ps.total_triangles() > 10_000_000);

        let mut worst = 0.0f64;
        let mut total = 0.0f64;
        let n = 300;
        for _ in 0..n {
            let ro = DVec3::new(rng.range(-2500.0, 2500.0), rng.range(-2500.0, 2500.0), 3000.0);
            let target = DVec3::new(rng.range(-2000.0, 2000.0), rng.range(-2000.0, 2000.0), 0.0);
            let rd = (target - ro).normalize();
            let t0 = web_time::Instant::now();
            let _ = ps.pick_face(ro, rd);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            worst = worst.max(ms);
            total += ms;
        }
        let avg = total / n as f64;

        // Edit one transform and the selection: instance records only.
        let geometry_before = scene.stats().meshes_submitted;
        let layouts_before = scene.stats().layout_rebuilds;
        let mut edited = drawables.clone();
        edited[42].model = Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0));
        edited[43].selected = true;
        let t_sync = web_time::Instant::now();
        scene.sync(&SceneSyncInput { generation: 1, drawables: edited, ..Default::default() });
        let sync_ms = t_sync.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(scene.stats().meshes_submitted, geometry_before, "no mesh re-ingestion");
        assert_eq!(scene.stats().layout_rebuilds, layouts_before, "no relayout");
        assert_eq!(scene.stats().slots_written_last_sync, 2, "exactly two instance records rewritten");

        println!(
            "[bench] 5500 instances / {} tris: ingest {ingest_ms:.0} ms, tlas {tlas_ms:.2} ms, face pick avg {avg:.4} ms worst {worst:.4} ms, edit sync {sync_ms:.3} ms",
            ps.total_triangles()
        );
        // Generous bounds (debug builds, loaded CI machines).
        assert!(avg < 2.0, "average face pick {avg} ms");
        assert!(worst < 25.0, "worst face pick {worst} ms");
    }
}
