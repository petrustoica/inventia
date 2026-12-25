use glam::Mat4;
use inventia_math::{
    Aabb3, DVec2, DVec3, DatumPlane, DimensionKind, MateFrame, PlaneFrame3, SketchConstraint,
    SketchCurve, Vec2, Vec3,
};
use inventia_protocol::datum::{datum_plane_bounds, datum_visible};
use inventia_protocol::{
    AssemblyInstance, BRepSceneMesh, DatumDisplay, DatumKind, EdgeId, EdgePolyline, EdgeRef, FaceId,
    FaceSurfaceKind, FeatureId, PartBody, PartId, PlaneData, RegionRef, SketchData,
};

use crate::camera::OrbitCamera;
use crate::scene_pick::ScreenProjector;

pub type PartSummary = PartBody;

/// Half extent of the DEFAULT plane card (section plane card is scaled from it).
pub const DATUM_EXTENT_MM: f64 = inventia_protocol::datum::DEFAULT_PLANE_SIZE_MM * 0.5;

#[derive(Copy, Clone, Debug)]
pub struct FacePickHit {
    pub face_id: FaceId,
    pub hit_world_mm: DVec3,
    pub distance_mm: f64,
}

#[derive(Copy, Clone, Debug)]
pub struct EdgePickHit {
    pub edge_ref: EdgeRef,
    pub distance_mm: f64,
    pub screen_dist_px: f32,
}

/// Robust slab ray-AABB test.
pub fn ray_aabb_intersect(ro: DVec3, rd: DVec3, aabb: &Aabb3) -> bool {
    if !aabb.is_valid() {
        return false;
    }
    let min = aabb.min.as_dvec3();
    let max = aabb.max.as_dvec3();

    let mut tmin = -f64::INFINITY;
    let mut tmax = f64::INFINITY;

    for i in 0..3 {
        let inv_d = 1.0 / rd[i];
        let mut t0 = (min[i] - ro[i]) * inv_d;
        let mut t1 = (max[i] - ro[i]) * inv_d;
        if inv_d < 0.0 {
            std::mem::swap(&mut t0, &mut t1);
        }
        tmin = tmin.max(t0);
        tmax = tmax.min(t1);
        if tmax < tmin || tmax < 0.0 {
            return false;
        }
    }
    true
}

/// Raycasts against the `BRepSceneMesh` triangles and returns the closest `FaceId` hit.
pub fn pick_brep_face(
    scene: &BRepSceneMesh,
    ray_origin: DVec3,
    ray_dir: DVec3,
) -> Option<FacePickHit> {
    if let Some(ref bounds) = scene.bounds
        && !ray_aabb_intersect(ray_origin, ray_dir, bounds)
    {
        return None;
    }

    let mut best: Option<FacePickHit> = None;

    for &[t0, t1, t2] in scene.indices.as_chunks::<3>().0 {
        let i0 = t0 as usize;
        let i1 = t1 as usize;
        let i2 = t2 as usize;
        if i2 >= scene.positions_mm.len() {
            continue;
        }
        let v0 = DVec3::from_array(scene.positions_mm[i0].map(f64::from));
        let v1 = DVec3::from_array(scene.positions_mm[i1].map(f64::from));
        let v2 = DVec3::from_array(scene.positions_mm[i2].map(f64::from));

        if let Some(t) = ray_triangle_intersect(ray_origin, ray_dir, v0, v1, v2)
            && best.is_none_or(|b| t < b.distance_mm)
        {
            best = Some(FacePickHit {
                face_id: scene.vertex_face_ids[i0],
                hit_world_mm: ray_origin + ray_dir * t,
                distance_mm: t,
            });
        }
    }
    best
}

/// Raycasts against visible parts and returns `(part_id, face_id, t_hit, hit_pos_world)` for the closest hit.
pub fn pick_brep_face_from_parts(
    parts: &[PartSummary],
    ray_origin: Vec3,
    ray_dir: Vec3,
) -> Option<(PartId, u32, f32, Vec3)> {
    let mut best: Option<(PartId, u32, f32, Vec3)> = None;
    let ro_d = DVec3::new(ray_origin.x as f64, ray_origin.y as f64, ray_origin.z as f64);
    let rd_d = DVec3::new(ray_dir.x as f64, ray_dir.y as f64, ray_dir.z as f64).normalize_or_zero();

    for part in parts {
        if !part.visible {
            continue;
        }
        if let Some(hit) = pick_brep_face(&part.mesh, ro_d, rd_d) {
            let t = hit.distance_mm as f32;
            let hit_pos = ray_origin + ray_dir * t;
            if t > 0.0 && best.as_ref().is_none_or(|(_, _, best_t, _)| t < *best_t) {
                best = Some((part.part_id, hit.face_id, t, hit_pos));
            }
        }
    }

    best
}

/// Raycasts against visible assembly instances, each given with the part it shows (part ids repeat
/// between Part Studios). As everywhere in an assembly only the instance's visibility counts:
/// hiding a part in its Part Studio does not hide its instances. Returns `(instance_id, source_part_id, face_id, t_hit, hit_pos_world)` for the closest hit.
pub fn pick_assembly_face(
    instances: &[(AssemblyInstance, &PartBody)],
    ray_origin: Vec3,
    ray_dir: Vec3,
) -> Option<(u64, PartId, u32, f32, Vec3)> {
    let mut best: Option<(u64, PartId, u32, f32, Vec3)> = None;

    for (inst, part) in instances {
        if !inst.visible {
            continue;
        }

        let mat = crate::scene_builder::assembly_instance_matrix(inst);
        let inv_mat = mat.inverse();
        let ro_loc = inv_mat.transform_point3(ray_origin);
        let rd_loc = inv_mat.transform_vector3(ray_dir);

        let ro_loc_d = DVec3::new(ro_loc.x as f64, ro_loc.y as f64, ro_loc.z as f64);
        let rd_loc_d = DVec3::new(rd_loc.x as f64, rd_loc.y as f64, rd_loc.z as f64).normalize_or_zero();

        if let Some(hit) = pick_brep_face(&part.mesh, ro_loc_d, rd_loc_d) {
            let hit_local_f32 = Vec3::new(
                hit.hit_world_mm.x as f32,
                hit.hit_world_mm.y as f32,
                hit.hit_world_mm.z as f32,
            );
            let hit_world = mat.transform_point3(hit_local_f32);
            let t_world = (hit_world - ray_origin).dot(ray_dir);
            if t_world > 0.0 && best.as_ref().is_none_or(|(_, _, _, best_t, _)| t_world < *best_t) {
                best = Some((inst.instance_id, part.part_id, hit.face_id, t_world, hit_world));
            }
        }
    }

    best
}

/// Something near the cursor: `at` in the world, lowest `score` is best.
struct Near<T> {
    item: T,
    at: DVec3,
    score: f64,
}

/// The best candidate no face hides. Only the best few are tested: far out, a whole machine lies
/// within the tolerance, and each test goes through every triangle.
fn nearest_visible<T>(mut near: Vec<Near<T>>, ro: DVec3, depth_tol: f64, face_distance: impl Fn(DVec3) -> Option<f64>) -> Option<T> {
    near.sort_by(|a, b| a.score.total_cmp(&b.score));
    near.into_iter()
        .take(crate::scene_pick::MAX_OCCLUSION_TESTS)
        .find(|n| {
            let d = n.at - ro;
            face_distance(d.normalize_or_zero()).is_none_or(|t| t + depth_tol >= d.length())
        })
        .map(|n| n.item)
}

/// Distance to the first face of visible `parts` along a ray.
fn parts_distance(parts: &[PartBody], ro: DVec3, rd: DVec3) -> Option<f64> {
    parts.iter().filter(|p| p.visible).filter_map(|p| pick_brep_face(&p.mesh, ro, rd)).map(|h| h.distance_mm).min_by(f64::total_cmp)
}

/// Picks the closest visible 3D B-Rep edge within `pixel_tol` screen pixels,
/// rejecting edges occluded behind solid faces.
pub fn pick_brep_edge(
    parts: &[PartBody],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
    pixel_tol: f32,
) -> Option<EdgePickHit> {
    let (ro, rd) = camera.screen_ray(cursor_px, viewport_size);
    let mut min_face_depth: Option<f64> = None;
    for part in parts {
        if !part.visible {
            continue;
        }
        if let Some(hit) = pick_brep_face(&part.mesh, ro, rd) {
            min_face_depth = Some(min_face_depth.map_or(hit.distance_mm, |d| d.min(hit.distance_mm)));
        }
    }

    let depth_tol = (camera.distance_mm as f64 * 0.002).clamp(0.12, 0.65);

    let proj = ScreenProjector::new(camera, viewport_size);
    let mut near: Vec<Near<EdgePickHit>> = Vec::new();

    for part in parts {
        if !part.visible {
            continue;
        }
        for edge in &part.mesh.edges {
            if edge.points_mm.len() < 2 {
                continue;
            }
            let midpoint_mm = if edge.points_mm.len() == 2 {
                let (p0, p1) = (edge.points_mm[0], edge.points_mm[1]);
                [(p0[0] as f64 + p1[0] as f64) * 0.5, (p0[1] as f64 + p1[1] as f64) * 0.5, (p0[2] as f64 + p1[2] as f64) * 0.5]
            } else {
                let pt = edge.points_mm[edge.points_mm.len() / 2];
                [pt[0] as f64, pt[1] as f64, pt[2] as f64]
            };

            let part_id = if edge.part_id != 0 { edge.part_id } else { part.part_id };
            let edge_ref = EdgeRef {
                part_id,
                edge_id: edge.edge_id,
                local_edge_index: edge.local_edge_index,
                midpoint_mm,
                pin: Default::default(),
            };

            for pair in edge.points_mm.windows(2) {
                let w0 = DVec3::new(pair[0][0] as f64, pair[0][1] as f64, pair[0][2] as f64);
                let w1 = DVec3::new(pair[1][0] as f64, pair[1][1] as f64, pair[1][2] as f64);

                let (Some((s0, _d0)), Some((s1, _d1))) = (
                    proj.project(w0),
                    proj.project(w1),
                ) else {
                    continue;
                };

                let v = s1 - s0;
                let len_sq = v.length_squared();
                let t = if len_sq < 1e-6 { 0.0 } else { ((cursor_px - s0).dot(v) / len_sq).clamp(0.0, 1.0) };

                let closest_px = s0 + v * t;
                let dist_px = (cursor_px - closest_px).length();
                if dist_px > pixel_tol {
                    continue;
                }

                let w_pt = w0 + (w1 - w0) * (t as f64);
                let Some((_, seg_depth)) = proj.project(w_pt) else {
                    continue;
                };

                if min_face_depth.is_some_and(|fd| seg_depth > fd + depth_tol) {
                    continue;
                }

                near.push(Near {
                    item: EdgePickHit { edge_ref, distance_mm: seg_depth, screen_dist_px: dist_px },
                    at: w_pt,
                    score: (dist_px as f64) + (seg_depth * 1e-5),
                });
            }
        }
    }

    nearest_visible(near, ro, depth_tol, |rd| parts_distance(parts, ro, rd))
}

/// Picks the closest visible 3D B-Rep edge in an assembly within `pixel_tol` screen pixels,
/// rejecting edges occluded behind solid faces. Returns `(instance_id, world_edge_ref)`.
pub fn pick_assembly_edge(
    instances: &[(AssemblyInstance, &PartBody)],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_px: Vec2,
    pixel_tol: f32,
) -> Option<(u64, EdgeRef)> {
    let (ro, rd) = camera.screen_ray(cursor_px, viewport_px);
    let ro_f = Vec3::new(ro.x as f32, ro.y as f32, ro.z as f32);
    let rd_f = Vec3::new(rd.x as f32, rd.y as f32, rd.z as f32);
    let min_face_depth = pick_assembly_face(instances, ro_f, rd_f).map(|(_, _, _, t, _)| t as f64);
    let depth_tol = (camera.distance_mm as f64 * 0.002).clamp(0.12, 0.65);

    let proj = ScreenProjector::new(camera, viewport_px);
    let mut near: Vec<Near<(u64, EdgeRef)>> = Vec::new();

    for (inst, part) in instances {
        if !inst.visible {
            continue;
        }
        let mat = crate::scene_builder::assembly_instance_matrix(inst);

        for edge in &part.mesh.edges {
            if edge.points_mm.len() < 2 {
                continue;
            }
            let pts_world: Vec<DVec3> = edge
                .points_mm
                .iter()
                .map(|p| mat.transform_point3(Vec3::from_array(*p)).as_dvec3())
                .collect();

            let midpoint_mm = if pts_world.len() == 2 {
                ((pts_world[0] + pts_world[1]) * 0.5).to_array()
            } else {
                pts_world[pts_world.len() / 2].to_array()
            };

            let part_id = if edge.part_id != 0 { edge.part_id } else { part.part_id };
            let edge_ref = EdgeRef {
                part_id,
                edge_id: edge.edge_id,
                local_edge_index: edge.local_edge_index,
                midpoint_mm,
                pin: Default::default(),
            };

            for pair in pts_world.windows(2) {
                let (Some((s0, _d0)), Some((s1, _d1))) = (
                    proj.project(pair[0]),
                    proj.project(pair[1]),
                ) else {
                    continue;
                };

                let v = s1 - s0;
                let len_sq = v.length_squared();
                let t = if len_sq < 1e-6 { 0.0 } else { ((cursor_px - s0).dot(v) / len_sq).clamp(0.0, 1.0) };

                let closest_px = s0 + v * t;
                let dist_px = (cursor_px - closest_px).length();
                if dist_px > pixel_tol {
                    continue;
                }

                let w_pt = pair[0] + (pair[1] - pair[0]) * (t as f64);
                let Some((_, seg_depth)) = proj.project(w_pt) else {
                    continue;
                };

                if min_face_depth.is_some_and(|fd| seg_depth > fd + depth_tol) {
                    continue;
                }

                near.push(Near { item: (inst.instance_id, edge_ref), at: w_pt, score: (dist_px as f64) + (seg_depth * 1e-5) });
            }
        }
    }

    nearest_visible(near, ro, depth_tol, |rd| pick_assembly_face(instances, ro_f, rd.as_vec3()).map(|(_, _, _, t, _)| t as f64))
}

/// Picks the closest visible 3D B-Rep vertex in an assembly within `pixel_tol` screen pixels,
/// rejecting vertices occluded behind solid faces. Returns `(instance_id, world_vertex_mm)`.
pub fn pick_assembly_vertex(
    instances: &[(AssemblyInstance, &PartBody)],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_px: Vec2,
    pixel_tol: f32,
) -> Option<(u64, [f64; 3])> {
    let (ro, rd) = camera.screen_ray(cursor_px, viewport_px);
    let ro_f = Vec3::new(ro.x as f32, ro.y as f32, ro.z as f32);
    let rd_f = Vec3::new(rd.x as f32, rd.y as f32, rd.z as f32);
    let min_face_depth = pick_assembly_face(instances, ro_f, rd_f).map(|(_, _, _, t, _)| t as f64);
    let depth_tol = (camera.distance_mm as f64 * 0.0025).clamp(0.15, 0.75);

    let proj = ScreenProjector::new(camera, viewport_px);
    let mut near: Vec<Near<(u64, [f64; 3])>> = Vec::new();

    for (inst, part) in instances {
        if !inst.visible {
            continue;
        }
        let mat = crate::scene_builder::assembly_instance_matrix(inst);

        let mut check_candidate = |p_local: [f64; 3]| {
            let p_world = mat.transform_point3(Vec3::new(p_local[0] as f32, p_local[1] as f32, p_local[2] as f32)).as_dvec3();
            let v_depth = (p_world - ro).dot(rd);
            if min_face_depth.is_some_and(|fd| v_depth > fd + depth_tol) {
                return;
            }
            let Some((s_px, _)) = proj.project(p_world) else {
                return;
            };
            let dist = (cursor_px - s_px).length();
            if dist > pixel_tol {
                return;
            }
            near.push(Near { item: (inst.instance_id, p_world.to_array()), at: p_world, score: (dist as f64) + (v_depth * 1e-5) });
        };

        for edge in &part.mesh.edges {
            if let Some(&p) = edge.points_mm.first() {
                check_candidate([p[0] as f64, p[1] as f64, p[2] as f64]);
            }
            if let Some(&p) = edge.points_mm.last() {
                check_candidate([p[0] as f64, p[1] as f64, p[2] as f64]);
            }
        }
        for face in &part.mesh.faces {
            if let FaceSurfaceKind::Cylinder { axis_origin, .. } = face.kind {
                check_candidate(axis_origin.to_array());
            }
        }
    }

    nearest_visible(near, ro, depth_tol, |rd| pick_assembly_face(instances, ro_f, rd.as_vec3()).map(|(_, _, _, t, _)| t as f64))
}

/// Projects visible sketch curves into 2D screen space to pick sketch lines, arcs, or circles
/// outside of an active sketch. Returns `(sketch_feature_id, curve_id, pt0_world_3d, pt1_world_3d)`.
pub fn pick_sketch_curve_3d(
    sketches: &[(PlaneFrame3, &SketchData)],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_px: Vec2,
    pixel_tol: f32,
) -> Option<(FeatureId, u32, DVec3, DVec3)> {
    struct BestHit {
        sketch_id: FeatureId,
        curve_id: u32,
        p0_3d: DVec3,
        p1_3d: DVec3,
        score: f64,
    }
    let mut best: Option<BestHit> = None;

    for (frame, sk) in sketches {
        if !sk.visible {
            continue;
        }

        for curve in &sk.curves {
            // Projected datum axes are not drawn outside sketch editing (see `append_sketch`).
            if sk.external_bindings.iter().any(|b| {
                b.local_curve_id == Some(curve.id()) && b.source.is_datum()
            }) {
                continue;
            }
            let poly = curve.sample_polyline(&sk.points, 32);
            if poly.is_empty() {
                continue;
            }

            let pts_world: Vec<DVec3> = poly.iter().map(|uv| frame.to_world(*uv)).collect();

            let (p0_3d, p1_3d) = match *curve {
                SketchCurve::Line { start_idx, end_idx, .. } => {
                    if start_idx < sk.points.len() && end_idx < sk.points.len() {
                        (frame.to_world(sk.points[start_idx]), frame.to_world(sk.points[end_idx]))
                    } else if pts_world.len() >= 2 {
                        (pts_world[0], pts_world[pts_world.len() - 1])
                    } else {
                        continue;
                    }
                }
                SketchCurve::Arc { start_idx, end_idx, .. } | SketchCurve::Spline { start_idx, end_idx, .. } => {
                    if start_idx < sk.points.len() && end_idx < sk.points.len() {
                        (frame.to_world(sk.points[start_idx]), frame.to_world(sk.points[end_idx]))
                    } else if pts_world.len() >= 2 {
                        (pts_world[0], pts_world[pts_world.len() - 1])
                    } else {
                        continue;
                    }
                }
                SketchCurve::Circle { center_idx, radius_mm, .. } => {
                    if center_idx < sk.points.len() {
                        let center_3d = frame.to_world(sk.points[center_idx]);
                        let rim_3d = frame.to_world(sk.points[center_idx] + DVec2::new(radius_mm, 0.0));
                        (center_3d, rim_3d)
                    } else if !pts_world.is_empty() {
                        (pts_world[0], pts_world[0])
                    } else {
                        continue;
                    }
                }
            };

            for pair in pts_world.windows(2) {
                let (Some((s0, d0)), Some((s1, d1))) = (
                    camera.project_world_to_screen(pair[0], viewport_px),
                    camera.project_world_to_screen(pair[1], viewport_px),
                ) else {
                    continue;
                };

                let v = s1 - s0;
                let len_sq = v.length_squared();
                let t = if len_sq < 1e-6 { 0.0 } else { ((cursor_px - s0).dot(v) / len_sq).clamp(0.0, 1.0) };

                let closest_px = s0 + v * t;
                let dist_px = (cursor_px - closest_px).length();
                if dist_px > pixel_tol {
                    continue;
                }

                let seg_depth = d0 + (t as f64) * (d1 - d0);
                let score = (dist_px as f64) + (seg_depth * 1e-5);
                if best.as_ref().is_none_or(|b| score < b.score) {
                    best = Some(BestHit {
                        sketch_id: sk.id,
                        curve_id: curve.id(),
                        p0_3d,
                        p1_3d,
                        score,
                    });
                }
            }
        }
    }

    best.map(|b| (b.sketch_id, b.curve_id, b.p0_3d, b.p1_3d))
}

/// Raycasts against the datum planes (`Top`, `Front`, `Right`), respecting the per-tab
/// visibility and display bounds of `datums`.
pub fn pick_datum_plane_filtered(
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
    datums: &[DatumDisplay],
) -> Option<(DatumPlane, f64)> {
    let (ro, rd) = camera.screen_ray(cursor_px, viewport_size);
    pick_datum_plane_ray_filtered(ro, rd, datums)
}

/// Raycasts against the datum plane cards with explicit ray origin & direction, respecting the
/// per-tab visibility and display bounds of `datums`.
pub fn pick_datum_plane_ray_filtered(
    ray_origin: DVec3,
    ray_dir: DVec3,
    datums: &[DatumDisplay],
) -> Option<(DatumPlane, f64)> {
    let mut best: Option<(DatumPlane, f64)> = None;
    for kind in DatumKind::PLANES {
        let Some(datum) = kind.plane() else { continue };
        if !datum_visible(datums, kind) {
            continue;
        }
        let b = datum_plane_bounds(datums, kind);
        let frame = PlaneFrame3::from_datum(datum);
        if let Some((t, DVec2 { x: u, y: v })) = frame.intersect_ray_uv(ray_origin, ray_dir)
            && t > 1e-5
            && in_card(b, u, v)
            && best.is_none_or(|(_, bt)| t < bt)
        {
            best = Some((datum, t));
        }
    }
    best
}

/// `true` when plane-local `(u, v)` lies on a card with bounds `[u_min, v_min, u_max, v_max]`.
fn in_card(b: [f64; 4], u: f64, v: f64) -> bool {
    (b[0]..=b[2]).contains(&u) && (b[1]..=b[3]).contains(&v)
}

/// Raycasts against visible custom plane cards (within their display bounds).
pub fn pick_custom_plane(
    planes: &[&PlaneData],
    ray_origin: DVec3,
    ray_dir: DVec3,
) -> Option<(FeatureId, f64)> {
    let mut best: Option<(FeatureId, f64)> = None;
    for plane in planes {
        if !plane.visible {
            continue;
        }
        let b = plane.display_bounds();
        if let Some((t, DVec2 { x: u, y: v })) = plane.frame.intersect_ray_uv(ray_origin, ray_dir)
            && t > 1e-5
            && in_card(b, u, v)
            && best.is_none_or(|(_, bt)| t < bt)
        {
            best = Some((plane.id, t));
        }
    }
    best
}

/// Intersects a 3D ray with visible sketches and picks the closest bounded 2D region.
pub fn pick_sketch_region_3d(
    sketches: &[&SketchData],
    ray_origin: DVec3,
    ray_dir: DVec3,
) -> Option<(RegionRef, f64)> {
    let mut best: Option<(RegionRef, f64)> = None;
    for sk in sketches {
        if !sk.visible {
            continue;
        }
        let frame = sk.plane.frame();
        if let Some((t, uv)) = frame.intersect_ray_uv(ray_origin, ray_dir)
            && t > 1e-5
            && best.is_none_or(|(_, bt)| t < bt)
            && let Some(region_index) = inventia_math::pick_sketch_region(&sk.regions, uv)
        {
            best = Some((RegionRef { sketch_id: sk.id, region_index, pin: Default::default() }, t));
        }
    }
    best
}

fn ray_triangle_intersect(ro: DVec3, rd: DVec3, v0: DVec3, v1: DVec3, v2: DVec3) -> Option<f64> {
    let e1 = v1 - v0;
    let e2 = v2 - v0;
    let h = rd.cross(e2);
    let a = e1.dot(h);
    if a.abs() < 1e-10 {
        return None;
    }
    let f = 1.0 / a;
    let s = ro - v0;
    let u = f * s.dot(h);
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = s.cross(e1);
    let v = f * rd.dot(q);
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = f * e2.dot(q);
    (t > 1e-5).then_some(t)
}

/// Picks the closest sketch dimension constraint within `tol_mm` of its leader, witness lines,
/// angle arc, or within `tol_mm * 2.2` of its label badge.
pub fn pick_sketch_dimension_2d(sketch: &SketchData, uv: DVec2, tol_mm: f64) -> Option<usize> {
    let mut best_score = f64::INFINITY;
    let mut best_idx = None;

    for (idx, c) in sketch.constraints.iter().enumerate() {
        let SketchConstraint::Dimension { kind, label_pos_uv, .. } = *c else {
            continue;
        };

        let dist_label = (uv - label_pos_uv).length();
        let mut min_dist = if dist_label <= tol_mm * 2.2 {
            dist_label / 2.2
        } else {
            f64::INFINITY
        };

        match kind {
            DimensionKind::Horizontal { p0, p1 } => {
                if p0 < sketch.points.len() && p1 < sketch.points.len() {
                    let (pt0, pt1) = (sketch.points[p0], sketch.points[p1]);
                    let vl = label_pos_uv.y;
                    let s0 = if vl >= pt0.y { 1.5 } else { -1.5 };
                    let s1 = if vl >= pt1.y { 1.5 } else { -1.5 };
                    let min_u = pt0.x.min(pt1.x).min(label_pos_uv.x);
                    let max_u = pt0.x.max(pt1.x).max(label_pos_uv.x);

                    let mut d = dist_to_segment_2d(uv, DVec2::new(min_u, vl), DVec2::new(max_u, vl));
                    d = d.min(dist_to_segment_2d(uv, pt0, DVec2::new(pt0.x, vl + s0)));
                    d = d.min(dist_to_segment_2d(uv, pt1, DVec2::new(pt1.x, vl + s1)));
                    if d <= tol_mm {
                        min_dist = min_dist.min(d);
                    }
                }
            }
            DimensionKind::Vertical { p0, p1 } => {
                if p0 < sketch.points.len() && p1 < sketch.points.len() {
                    let (pt0, pt1) = (sketch.points[p0], sketch.points[p1]);
                    let ul = label_pos_uv.x;
                    let s0 = if ul >= pt0.x { 1.5 } else { -1.5 };
                    let s1 = if ul >= pt1.x { 1.5 } else { -1.5 };
                    let min_v = pt0.y.min(pt1.y).min(label_pos_uv.y);
                    let max_v = pt0.y.max(pt1.y).max(label_pos_uv.y);

                    let mut d = dist_to_segment_2d(uv, DVec2::new(ul, min_v), DVec2::new(ul, max_v));
                    d = d.min(dist_to_segment_2d(uv, pt0, DVec2::new(ul + s0, pt0.y)));
                    d = d.min(dist_to_segment_2d(uv, pt1, DVec2::new(ul + s1, pt1.y)));
                    if d <= tol_mm {
                        min_dist = min_dist.min(d);
                    }
                }
            }
            DimensionKind::Direct { p0, p1 } => {
                if p0 < sketch.points.len() && p1 < sketch.points.len() {
                    let (pt0, pt1) = (sketch.points[p0], sketch.points[p1]);
                    let d_vec = pt1 - pt0;
                    let len = d_vec.length();
                    if len >= 1e-6 {
                        let dir = d_vec / len;
                        let n = DVec2::new(-dir.y, dir.x);
                        let offset = (label_pos_uv - pt0).dot(n);
                        let p0_ext = pt0 + n * offset;
                        let p1_ext = pt1 + n * offset;
                        let s = if offset >= 0.0 { 1.5 } else { -1.5 };

                        let t_label = (label_pos_uv - pt0).dot(dir);
                        let t_min = 0.0_f64.min(t_label);
                        let t_max = len.max(t_label);

                        let mut d = dist_to_segment_2d(uv, p0_ext + dir * t_min, p0_ext + dir * t_max);
                        d = d.min(dist_to_segment_2d(uv, pt0, p0_ext + n * s));
                        d = d.min(dist_to_segment_2d(uv, pt1, p1_ext + n * s));
                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
            DimensionKind::Diameter { curve_id } | DimensionKind::Radius { curve_id } => {
                if let Some(curve) = sketch.curves.iter().find(|c| c.id() == curve_id)
                    && let Some(c_idx) = curve.center_idx()
                    && c_idx < sketch.points.len()
                {
                    let c = sketch.points[c_idx];
                    let r = curve.radius(&sketch.points).unwrap_or(0.0);
                    let v = label_pos_uv - c;
                    let dist = v.length();
                    if dist >= 1e-6 {
                        let dir = v / dist;
                        // Same geometry as `sketch_render`: a leader from an outside label
                        // to the rim, else a radius line / diameter chord through the label.
                        let (seg_a, seg_b) = if dist > r {
                            (label_pos_uv, c + dir * r)
                        } else if matches!(kind, DimensionKind::Diameter { .. }) {
                            (c - dir * r, c + dir * r)
                        } else {
                            (c, c + dir * r)
                        };
                        let d = dist_to_segment_2d(uv, seg_a, seg_b);
                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
            DimensionKind::LineLineDistance { line_a, line_b } => {
                let ca = sketch.curves.iter().find(|c| c.id() == line_a);
                let cb = sketch.curves.iter().find(|c| c.id() == line_b);
                if let (
                    Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }),
                    Some(SketchCurve::Line { start_idx: sb, end_idx: eb, .. }),
                ) = (ca.copied(), cb.copied())
                    && sa < sketch.points.len()
                    && ea < sketch.points.len()
                    && sb < sketch.points.len()
                    && eb < sketch.points.len()
                {
                    let start_a = sketch.points[sa];
                    let end_a = sketch.points[ea];
                    let start_b = sketch.points[sb];
                    let end_b = sketch.points[eb];
                    let va = end_a - start_a;
                    let len_a = va.length();
                    if len_a >= 1e-9 {
                        let t_a = va / len_a;
                        let n_a = DVec2::new(-t_a.y, t_a.x);

                        let s_a = (label_pos_uv - start_a).dot(t_a);
                        let p_a = start_a + t_a * s_a;
                        let mid_b = (start_b + end_b) * 0.5;
                        let d_ab = (mid_b - start_a).dot(n_a);
                        let p_b = p_a + n_a * d_ab;

                        let offset_n = (label_pos_uv - p_a).dot(n_a);
                        let n_min = 0.0_f64.min(d_ab).min(offset_n);
                        let n_max = 0.0_f64.max(d_ab).max(offset_n);
                        let seg_start = p_a + n_a * n_min;
                        let seg_end = p_a + n_a * n_max;

                        let mut d = dist_to_segment_2d(uv, seg_start, seg_end);
                        d = d.min(dist_to_segment_2d(uv, start_a, p_a));
                        d = d.min(dist_to_segment_2d(uv, end_a, p_a));
                        d = d.min(dist_to_segment_2d(uv, start_b, p_b));
                        d = d.min(dist_to_segment_2d(uv, end_b, p_b));
                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
            DimensionKind::LinePointDistance { line_id, pt_idx } => {
                if pt_idx < sketch.points.len()
                    && let Some(SketchCurve::Line { start_idx, end_idx, .. }) = sketch.curves.iter().find(|c| c.id() == line_id)
                    && *start_idx < sketch.points.len()
                    && *end_idx < sketch.points.len()
                {
                    let pt = sketch.points[pt_idx];
                    let p0 = sketch.points[*start_idx];
                    let p1 = sketch.points[*end_idx];
                    let v = p1 - p0;
                    let len = v.length();
                    if len >= 1e-9 {
                        let t = v / len;
                        let n = DVec2::new(-t.y, t.x);
                        let s_pt = (pt - p0).dot(t);
                        let p_proj = p0 + t * s_pt;

                        let offset_t = (label_pos_uv - p_proj).dot(t);
                        let p_line = p_proj + t * offset_t;
                        let p_target = pt + t * offset_t;

                        let d_norm = (p_target - p_line).dot(n);
                        let offset_n = (label_pos_uv - p_line).dot(n);
                        let n_min = 0.0_f64.min(d_norm).min(offset_n);
                        let n_max = 0.0_f64.max(d_norm).max(offset_n);
                        let seg_start = p_line + n * n_min;
                        let seg_end = p_line + n * n_max;

                        let mut d = dist_to_segment_2d(uv, seg_start, seg_end);
                        d = d.min(dist_to_segment_2d(uv, pt, p_target));
                        d = d.min(dist_to_segment_2d(uv, p_proj, p_line));
                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
            DimensionKind::CircleLineDistance { circle_id, line_id, circle_anchor } => {
                let circle_curve = sketch.curves.iter().find(|c| c.id() == circle_id);
                let line_curve = sketch.curves.iter().find(|c| c.id() == line_id);
                if let (
                    Some(curve),
                    Some(SketchCurve::Line { start_idx: sl, end_idx: el, .. }),
                ) = (circle_curve, line_curve)
                    && let Some(c_idx) = curve.center_idx()
                    && c_idx < sketch.points.len()
                    && *sl < sketch.points.len()
                    && *el < sketch.points.len()
                {
                    let c = sketch.points[c_idx];
                    let r = curve.radius(&sketch.points).unwrap_or(0.0);
                    let l0 = sketch.points[*sl];
                    let l1 = sketch.points[*el];
                    let vl = l1 - l0;
                    let len = vl.length();
                    if len >= 1e-9 {
                        let t = vl / len;
                        let s_c = (c - l0).dot(t);
                        let p_proj_c = l0 + t * s_c;
                        let diff_c = c - p_proj_c;
                        let dist_c = diff_c.length();
                        let n = if dist_c >= 1e-6 {
                            diff_c / dist_c
                        } else {
                            DVec2::new(-t.y, t.x)
                        };

                        let anchor_c = match circle_anchor {
                            1 => c - n * r,
                            2 => c + n * r,
                            _ => c,
                        };

                        let s_anchor = (anchor_c - l0).dot(t);
                        let p_proj = l0 + t * s_anchor;
                        let offset_t = (label_pos_uv - p_proj).dot(t);
                        let p_line = p_proj + t * offset_t;
                        let p_target = anchor_c + t * offset_t;

                        let d_norm = (p_target - p_line).dot(n);
                        let offset_n = (label_pos_uv - p_line).dot(n);
                        let n_min = 0.0_f64.min(d_norm).min(offset_n);
                        let n_max = 0.0_f64.max(d_norm).max(offset_n);
                        let seg_start = p_line + n * n_min;
                        let seg_end = p_line + n * n_max;

                        let mut d = dist_to_segment_2d(uv, seg_start, seg_end);
                        d = d.min(dist_to_segment_2d(uv, anchor_c, p_target));
                        d = d.min(dist_to_segment_2d(uv, p_proj, p_line));
                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
            DimensionKind::CirclePointDistance { circle_id, pt_idx, circle_anchor } => {
                let circle_curve = sketch.curves.iter().find(|c| c.id() == circle_id);
                if let Some(curve) = circle_curve
                    && let Some(c_idx) = curve.center_idx()
                    && c_idx < sketch.points.len()
                    && pt_idx < sketch.points.len()
                {
                    let c = sketch.points[c_idx];
                    let r = curve.radius(&sketch.points).unwrap_or(0.0);
                    let pt = sketch.points[pt_idx];
                    let diff = pt - c;
                    let len = diff.length();
                    let u = if len >= 1e-6 {
                        diff / len
                    } else {
                        DVec2::X
                    };

                    let anchor_c = match circle_anchor {
                        1 => c + u * r,
                        2 => c - u * r,
                        _ => c,
                    };

                    let d_vec = pt - anchor_c;
                    let total_len = d_vec.length();
                    if total_len >= 1e-6 {
                        let u_dir = d_vec / total_len;
                        let n = DVec2::new(-u_dir.y, u_dir.x);
                        let offset = (label_pos_uv - anchor_c).dot(n);
                        let p0_ext = anchor_c + n * offset;
                        let p1_ext = pt + n * offset;

                        let t_label = (label_pos_uv - anchor_c).dot(u_dir);
                        let t_min = 0.0_f64.min(t_label);
                        let t_max = total_len.max(t_label);
                        let seg_start = p0_ext + u_dir * t_min;
                        let seg_end = p0_ext + u_dir * t_max;

                        let mut d = dist_to_segment_2d(uv, seg_start, seg_end);
                        d = d.min(dist_to_segment_2d(uv, anchor_c, p0_ext));
                        d = d.min(dist_to_segment_2d(uv, pt, p1_ext));
                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
            DimensionKind::CircleCircleDistance { circle_a, circle_b, anchor_a, anchor_b } => {
                let ca_opt = sketch.curves.iter().find(|c| c.id() == circle_a);
                let cb_opt = sketch.curves.iter().find(|c| c.id() == circle_b);
                if let (Some(ca_curve), Some(cb_curve)) = (ca_opt, cb_opt)
                    && let (Some(ca_idx), Some(cb_idx)) = (ca_curve.center_idx(), cb_curve.center_idx())
                    && ca_idx < sketch.points.len()
                    && cb_idx < sketch.points.len()
                {
                    let ca = sketch.points[ca_idx];
                    let cb = sketch.points[cb_idx];
                    let ra = ca_curve.radius(&sketch.points).unwrap_or(0.0);
                    let rb = cb_curve.radius(&sketch.points).unwrap_or(0.0);
                    let diff = cb - ca;
                    let len = diff.length();
                    let u = if len >= 1e-6 {
                        diff / len
                    } else {
                        DVec2::X
                    };

                    let anchor_a_pt = match anchor_a {
                        1 => ca + u * ra,
                        2 => ca - u * ra,
                        _ => ca,
                    };
                    let anchor_b_pt = match anchor_b {
                        1 => cb - u * rb,
                        2 => cb + u * rb,
                        _ => cb,
                    };

                    let d_vec = anchor_b_pt - anchor_a_pt;
                    let total_len = d_vec.length();
                    if total_len >= 1e-6 {
                        let u_dir = d_vec / total_len;
                        let n = DVec2::new(-u_dir.y, u_dir.x);
                        let offset = (label_pos_uv - anchor_a_pt).dot(n);
                        let p0_ext = anchor_a_pt + n * offset;
                        let p1_ext = anchor_b_pt + n * offset;

                        let t_label = (label_pos_uv - anchor_a_pt).dot(u_dir);
                        let t_min = 0.0_f64.min(t_label);
                        let t_max = total_len.max(t_label);
                        let seg_start = p0_ext + u_dir * t_min;
                        let seg_end = p0_ext + u_dir * t_max;

                        let mut d = dist_to_segment_2d(uv, seg_start, seg_end);
                        d = d.min(dist_to_segment_2d(uv, anchor_a_pt, p0_ext));
                        d = d.min(dist_to_segment_2d(uv, anchor_b_pt, p1_ext));
                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
            DimensionKind::Angle { line_a, line_b } => {
                let ca = sketch.curves.iter().find(|c| c.id() == line_a);
                let cb = sketch.curves.iter().find(|c| c.id() == line_b);
                if let (
                    Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }),
                    Some(SketchCurve::Line { start_idx: sb, end_idx: eb, .. }),
                ) = (ca.copied(), cb.copied())
                    && sa < sketch.points.len()
                    && ea < sketch.points.len()
                    && sb < sketch.points.len()
                    && eb < sketch.points.len()
                {
                    let (a0, a1) = (sketch.points[sa], sketch.points[ea]);
                    let (b0, b1) = (sketch.points[sb], sketch.points[eb]);
                    let va = a1 - a0;
                    let vb = b1 - b0;
                    let denom = va.perp_dot(vb);
                    let len_a = va.length();
                    let len_b = vb.length();
                    if denom.abs() >= 1e-9 && len_a >= 1e-9 && len_b >= 1e-9 {
                        let t = (b0 - a0).perp_dot(vb) / denom;
                        let p_int = a0 + va * t;
                        let v_lab = label_pos_uv - p_int;
                        let r_arc = v_lab.length().clamp(6.0, 200.0);

                        let sgn_a = if v_lab.dot(va) >= 0.0 { 1.0 } else { -1.0 };
                        let sgn_b = if v_lab.dot(vb) >= 0.0 { 1.0 } else { -1.0 };
                        let ray_a = sgn_a * (va / len_a);
                        let ray_b = sgn_b * (vb / len_b);

                        let ang_a = ray_a.y.atan2(ray_a.x);
                        let ang_b = ray_b.y.atan2(ray_b.x);
                        let mut diff = ang_b - ang_a;
                        while diff <= -std::f64::consts::PI {
                            diff += 2.0 * std::f64::consts::PI;
                        }
                        while diff > std::f64::consts::PI {
                            diff -= 2.0 * std::f64::consts::PI;
                        }

                        let mut d = dist_to_arc_2d(uv, p_int, r_arc, ang_a, diff);
                        let dist_a0 = (a0 - p_int).dot(ray_a);
                        let dist_a1 = (a1 - p_int).dot(ray_a);
                        let min_a = dist_a0.min(dist_a1);
                        let max_a = dist_a0.max(dist_a1);
                        if r_arc > max_a {
                            d = d.min(dist_to_segment_2d(uv, p_int + ray_a * max_a, p_int + ray_a * (r_arc + 1.5)));
                        } else if r_arc < min_a && min_a > 0.0 {
                            d = d.min(dist_to_segment_2d(uv, p_int + ray_a * min_a, p_int + ray_a * (r_arc - 1.5)));
                        }

                        let dist_b0 = (b0 - p_int).dot(ray_b);
                        let dist_b1 = (b1 - p_int).dot(ray_b);
                        let min_b = dist_b0.min(dist_b1);
                        let max_b = dist_b0.max(dist_b1);
                        if r_arc > max_b {
                            d = d.min(dist_to_segment_2d(uv, p_int + ray_b * max_b, p_int + ray_b * (r_arc + 1.5)));
                        } else if r_arc < min_b && min_b > 0.0 {
                            d = d.min(dist_to_segment_2d(uv, p_int + ray_b * min_b, p_int + ray_b * (r_arc - 1.5)));
                        }

                        if d <= tol_mm {
                            min_dist = min_dist.min(d);
                        }
                    }
                }
            }
        }

        if min_dist.is_finite() && min_dist < best_score {
            best_score = min_dist;
            best_idx = Some(idx);
        }
    }

    best_idx
}

/// Picks the closest visible assembly instance under the cursor, testing against its transformed mesh triangles.
pub fn pick_assembly_instance(
    instances: &[(AssemblyInstance, &PartBody)],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
) -> Option<(u64, f64)> {
    let (ro_w, rd_w) = camera.screen_ray(cursor_px, viewport_size);
    let mut best: Option<(u64, f64)> = None;

    for (inst, part) in instances {
        if !inst.visible {
            continue;
        }
        let mat = crate::scene_builder::assembly_instance_matrix(inst);
        let inv_mat = mat.inverse();

        let ro_loc = inv_mat.transform_point3(ro_w.as_vec3()).as_dvec3();
        let rd_loc = inv_mat.transform_vector3(rd_w.as_vec3()).normalize().as_dvec3();

        if let Some(ref bounds) = part.mesh.bounds
            && !ray_aabb_intersect(ro_loc, rd_loc, bounds)
        {
            continue;
        }

        if let Some(hit) = pick_brep_face(&part.mesh, ro_loc, rd_loc) {
            let t_world = hit.distance_mm;
            if best.is_none_or(|(_, bt)| t_world < bt) {
                best = Some((inst.instance_id, t_world));
            }
        }
    }

    best
}

/// Picks the closest XYZ triad gizmo axis (0=X, 1=Y, 2=Z, 3=RotX, 4=RotY, 5=RotZ) within `pixel_tol` screen pixels.
pub fn pick_gizmo_axis(
    origin_mm: [f32; 3],
    arrow_len_mm: f32,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
    pixel_tol: f32,
) -> Option<u8> {
    let orig = DVec3::new(
        origin_mm[0] as f64,
        origin_mm[1] as f64,
        origin_mm[2] as f64,
    );
    let (s_orig, _) = camera.project_world_to_screen(orig, viewport_size)?;

    // Center pivot origin handle (Axis 6) has highest priority when clicked directly on center
    if (cursor_px - s_orig).length() <= pixel_tol * 1.1 {
        return Some(6);
    }

    let axes = [
        (0u8, DVec3::X),
        (1u8, DVec3::Y),
        (2u8, DVec3::Z),
    ];

    let mut best: Option<(u8, f32)> = None;

    for (axis_idx, axis_dir) in axes {
        let p_end = orig + axis_dir * arrow_len_mm as f64;
        let Some((s_end, _)) = camera.project_world_to_screen(p_end, viewport_size) else {
            continue;
        };

        let v = s_end - s_orig;
        let len_sq = v.length_squared();
        let t = if len_sq < 1e-6 {
            0.0
        } else {
            ((cursor_px - s_orig).dot(v) / len_sq).clamp(0.0, 1.0)
        };
        let proj = s_orig + v * t;
        let dist = (cursor_px - proj).length();

        if dist <= pixel_tol && best.is_none_or(|(_, bd)| dist < bd) {
            best = Some((axis_idx, dist));
        }
    }

    // Rotation arcs: 3=X (YZ plane), 4=Y (XZ plane), 5=Z (XY plane) at radius r = arrow_len_mm * 0.68
    let r_arc = arrow_len_mm as f64 * 0.68;
    let arc_segs = 16;
    let rot_axes = [
        (3u8, 0), // Rotate around X: in YZ plane from +Y to +Z
        (4u8, 1), // Rotate around Y: in XZ plane from +X to +Z
        (5u8, 2), // Rotate around Z: in XY plane from +X to +Y
    ];

    for (axis_idx, plane_type) in rot_axes {
        for i in 0..arc_segs {
            let th0 = (i as f64) * std::f64::consts::FRAC_PI_2 / (arc_segs as f64);
            let th1 = ((i + 1) as f64) * std::f64::consts::FRAC_PI_2 / (arc_segs as f64);
            let (p0, p1) = match plane_type {
                0 => (
                    orig + DVec3::new(0.0, r_arc * th0.cos(), r_arc * th0.sin()),
                    orig + DVec3::new(0.0, r_arc * th1.cos(), r_arc * th1.sin()),
                ),
                1 => (
                    orig + DVec3::new(r_arc * th0.cos(), 0.0, r_arc * th0.sin()),
                    orig + DVec3::new(r_arc * th1.cos(), 0.0, r_arc * th1.sin()),
                ),
                _ => (
                    orig + DVec3::new(r_arc * th0.cos(), r_arc * th0.sin(), 0.0),
                    orig + DVec3::new(r_arc * th1.cos(), r_arc * th1.sin(), 0.0),
                ),
            };

            let Some((s0, _)) = camera.project_world_to_screen(p0, viewport_size) else {
                continue;
            };
            let Some((s1, _)) = camera.project_world_to_screen(p1, viewport_size) else {
                continue;
            };

            let v = s1 - s0;
            let len_sq = v.length_squared();
            let t = if len_sq < 1e-6 {
                0.0
            } else {
                ((cursor_px - s0).dot(v) / len_sq).clamp(0.0, 1.0)
            };
            let proj = s0 + v * t;
            let dist = (cursor_px - proj).length();

            if dist <= pixel_tol && best.is_none_or(|(_, bd)| dist < bd) {
                best = Some((axis_idx, dist));
            }
        }
    }

    best.map(|(axis, _)| axis)
}

/// Picks the closest 3D B-Rep vertex or sketch point within `pixel_tol` screen pixels,
/// rejecting vertices occluded behind solid faces.
pub fn pick_brep_vertex(
    parts: &[PartBody],
    sketches: &[&SketchData],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
    pixel_tol: f32,
) -> Option<[f64; 3]> {
    let (ro, rd) = camera.screen_ray(cursor_px, viewport_size);
    let ro_f = Vec3::new(ro.x as f32, ro.y as f32, ro.z as f32);
    let rd_f = Vec3::new(rd.x as f32, rd.y as f32, rd.z as f32);
    let min_face_depth = pick_brep_face_from_parts(parts, ro_f, rd_f).map(|(_, _, t, _)| t as f64);
    let depth_tol = (camera.distance_mm as f64 * 0.0025).clamp(0.15, 0.75);

    let proj = ScreenProjector::new(camera, viewport_size);
    let mut near: Vec<Near<[f64; 3]>> = Vec::new();

    let mut check_candidate = |candidate: [f64; 3]| {
        let v_world = DVec3::new(candidate[0], candidate[1], candidate[2]);
        let v_depth = (v_world - ro).dot(rd);
        if min_face_depth.is_some_and(|fd| v_depth > fd + depth_tol) {
            return;
        }
        let Some((s_px, _)) = proj.project(v_world) else {
            return;
        };
        let dist = (cursor_px - s_px).length();
        if dist > pixel_tol {
            return;
        }
        near.push(Near { item: candidate, at: v_world, score: (dist as f64) + (v_depth * 1e-5) });
    };

    // 1. Part edges start & end vertices, and cylinder axes origins
    for part in parts {
        if !part.visible {
            continue;
        }
        for edge in &part.mesh.edges {
            if let Some(&p) = edge.points_mm.first() {
                check_candidate([p[0] as f64, p[1] as f64, p[2] as f64]);
            }
            if let Some(&p) = edge.points_mm.last() {
                check_candidate([p[0] as f64, p[1] as f64, p[2] as f64]);
            }
        }
        for face in &part.mesh.faces {
            if let FaceSurfaceKind::Cylinder { axis_origin, .. } = face.kind {
                check_candidate(axis_origin.to_array());
            }
        }
    }

    // 2. Visible sketch 3D points
    for sk in sketches {
        if !sk.visible {
            continue;
        }
        let frame = sk.plane.frame();
        for &uv in &sk.points {
            let p_world = frame.to_world(uv);
            check_candidate(p_world.to_array());
        }
    }

    nearest_visible(near, ro, depth_tol, |rd| parts_distance(parts, ro, rd))
}

pub fn collect_part_mate_references(part: &PartBody) -> Vec<MateFrame> {
    let mut candidates = Vec::new();

    // 1. Explicit mate references
    for mc in part.mate_references.iter().filter(|mc| mc.visible) {
        candidates.push(mc.resolved_frame());
    }

    // 2. Implicit edge connectors: one center per closed curve / arc, ends + midpoint of
    // open non-circular edges (see `classify_edge`).
    for edge in &part.mesh.edges {
        populate_edge_mate_references(&mut candidates, edge);
    }

    // Cylindrical face centers from FaceSurfaceKind::Cylinder
    for face in &part.mesh.faces {
        if let FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. } = face.kind {
            let mut z = axis_dir.normalize_or_zero();
            if z.length_squared() < 1e-6 {
                z = DVec3::Z;
            }
            let mut x = if z.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
            x = (x - z * z.dot(x)).normalize_or_zero();
            candidates.push(MateFrame::new(axis_origin.to_array(), z.to_array(), x.to_array()));
        }
    }

    // 4. Implicit planar face centroids (FaceSurfaceKind::Plane { origin, normal })
    for face in &part.mesh.faces {
        if let FaceSurfaceKind::Plane { origin, normal } = face.kind {
            let mut centroid = DVec3::ZERO;
            let mut count = 0usize;
            for (i, &fid) in part.mesh.vertex_face_ids.iter().enumerate() {
                if fid == face.face_id && i < part.mesh.positions_mm.len() {
                    let p = part.mesh.positions_mm[i];
                    centroid += DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64);
                    count += 1;
                }
            }
            let c = if count > 0 { centroid / (count as f64) } else { origin };
            let mut z_axis = normal.normalize_or_zero();
            if z_axis.length_squared() < 1e-6 {
                z_axis = DVec3::Z;
            }
            let mut x_axis = if z_axis.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
            x_axis = (x_axis - z_axis * z_axis.dot(x_axis)).normalize_or_zero();
            candidates.push(MateFrame::new(c.to_array(), z_axis.to_array(), x_axis.to_array()));
        }
    }

    candidates
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HoverEntity {
    Face(FaceId),
    Edge(EdgeId),
}

fn add_unique_mate_candidate(
    candidates: &mut Vec<MateFrame>,
    pt: DVec3,
    z_axis: DVec3,
    x_axis: DVec3,
    tol: f64,
) {
    let tol_sq = tol * tol;
    for c in candidates.iter() {
        let cp = DVec3::new(c.origin_local_mm[0], c.origin_local_mm[1], c.origin_local_mm[2]);
        if cp.distance_squared(pt) <= tol_sq {
            return;
        }
    }
    candidates.push(MateFrame::new(pt.to_array(), z_axis.to_array(), x_axis.to_array()));
}

/// A boundary edge lying in a planar face's plane, with its mate-relevant shape.
struct PlanarBoundaryEdge<'a> {
    pts: &'a [[f32; 3]],
    shape: EdgeShape,
    /// Circle through the edge (`center`, `radius`) for circles and arcs.
    circle: Option<(DVec3, f64)>,
}

impl PlanarBoundaryEdge<'_> {
    fn is_curved(&self) -> bool {
        matches!(self.shape, EdgeShape::Closed { .. } | EdgeShape::Arc { .. })
    }

    /// `true` when `p` lies on this edge (on its exact circle for circles / arcs, which the
    /// display polyline only approximates).
    fn contains(&self, p: DVec3) -> bool {
        if let Some((c, r)) = self.circle {
            return ((p - c).length() - r).abs() <= (0.02 * r).max(0.05);
        }
        dist_to_polyline_3d(p, self.pts) <= 0.05
    }
}

fn dist_to_polyline_3d(p: DVec3, pts: &[[f32; 3]]) -> f64 {
    if pts.len() == 1 {
        return p.distance(dv(pts[0]));
    }
    pts.windows(2)
        .map(|w| {
            let (a, b) = (dv(w[0]), dv(w[1]));
            let v = b - a;
            let l_sq = v.length_squared();
            let t = if l_sq > 1e-12 { ((p - a).dot(v) / l_sq).clamp(0.0, 1.0) } else { 0.0 };
            p.distance(a + v * t)
        })
        .fold(f64::INFINITY, f64::min)
}

fn populate_planar_face_mate_references(
    candidates: &mut Vec<MateFrame>,
    mesh: &BRepSceneMesh,
    face_verts: &[DVec3],
    plane_origin: DVec3,
    z_axis: DVec3,
    x_axis: DVec3,
    y_axis: DVec3,
) {
    if face_verts.is_empty() {
        candidates.push(MateFrame::new(plane_origin.to_array(), z_axis.to_array(), x_axis.to_array()));
        return;
    }

    // Edges lying in the face plane (the face boundary, plus coplanar neighbours).
    let boundary: Vec<PlanarBoundaryEdge<'_>> = mesh
        .edges
        .iter()
        .filter(|e| {
            e.points_mm.len() >= 2
                && [e.points_mm[0], e.points_mm[e.points_mm.len() - 1]]
                    .iter()
                    .all(|p| (dv(*p) - plane_origin).dot(z_axis).abs() <= 0.5)
        })
        .filter_map(|e| {
            let shape = classify_edge(&e.points_mm)?;
            let circle = match shape {
                EdgeShape::Closed { .. } | EdgeShape::Arc { .. } => {
                    fit_circle_3d_from_polyline(&e.points_mm).map(|(c, _, r)| (c, r))
                }
                _ => None,
            };
            Some(PlanarBoundaryEdge { pts: &e.points_mm, shape, circle })
        })
        .collect();
    // Circles and arcs only offer their centers: a point on them is never a mate target.
    let on_curved_only = |p: DVec3| {
        boundary.iter().any(|e| e.is_curved() && e.contains(p)) && !boundary.iter().any(|e| !e.is_curved() && e.contains(p))
    };
    let is_curve_center = |p: DVec3| boundary.iter().any(|e| e.circle.is_some_and(|(c, _)| c.distance(p) <= 0.05));
    // Disk / annulus / any face bounded only by circles and arcs: no bounding-box points.
    let fully_curved = face_verts.iter().all(|&p| on_curved_only(p) || is_curve_center(p));

    let mut u_min = f64::INFINITY;
    let mut u_max = f64::NEG_INFINITY;
    let mut v_min = f64::INFINITY;
    let mut v_max = f64::NEG_INFINITY;
    for &p in face_verts {
        let d = p - plane_origin;
        let u = d.dot(x_axis);
        let v = d.dot(y_axis);
        u_min = u_min.min(u);
        u_max = u_max.max(u);
        v_min = v_min.min(v);
        v_max = v_max.max(v);
    }

    let u_mid = 0.5 * (u_min + u_max);
    let v_mid = 0.5 * (v_min + v_max);
    let bbox_center = plane_origin + u_mid * x_axis + v_mid * y_axis;

    // 1. 2D bounding box center
    add_unique_mate_candidate(candidates, bbox_center, z_axis, x_axis, 0.4);

    if !fully_curved {
        // 2. 4 corners of 2D bounding box snapped to closest actual face boundary vertex in 3D
        let raw_corners = [
            plane_origin + u_min * x_axis + v_min * y_axis,
            plane_origin + u_max * x_axis + v_min * y_axis,
            plane_origin + u_max * x_axis + v_max * y_axis,
            plane_origin + u_min * x_axis + v_max * y_axis,
        ];
        for corner in raw_corners {
            let snapped = face_verts
                .iter()
                .filter(|v| v.distance_squared(corner) < 4.0)
                .min_by(|a, b| a.distance_squared(corner).total_cmp(&b.distance_squared(corner)))
                .copied()
                .unwrap_or(corner);
            if !on_curved_only(snapped) {
                add_unique_mate_candidate(candidates, snapped, z_axis, x_axis, 0.4);
            }
        }

        // 3. 4 midpoints of 2D bounding box edges snapped to closest point on the face boundary
        let raw_mids = [
            plane_origin + u_mid * x_axis + v_min * y_axis,
            plane_origin + u_max * x_axis + v_mid * y_axis,
            plane_origin + u_mid * x_axis + v_max * y_axis,
            plane_origin + u_min * x_axis + v_mid * y_axis,
        ];
        for mid in raw_mids {
            let mut best: Option<(DVec3, f64, bool)> = None;
            for e in &boundary {
                for win in e.pts.windows(2) {
                    let (p0, p1) = (dv(win[0]), dv(win[1]));
                    let v = p1 - p0;
                    let l_sq = v.length_squared();
                    if l_sq > 1e-8 {
                        let t = ((mid - p0).dot(v) / l_sq).clamp(0.0, 1.0);
                        let proj = p0 + v * t;
                        let d_sq = mid.distance_squared(proj);
                        if best.is_none_or(|(_, bd, _)| d_sq < bd) {
                            best = Some((proj, d_sq, e.is_curved()));
                        }
                    }
                }
            }
            match best {
                Some((_, d_sq, true)) if d_sq < 4.0 => {}
                Some((p, d_sq, false)) if d_sq < 4.0 => add_unique_mate_candidate(candidates, p, z_axis, x_axis, 0.4),
                _ if on_curved_only(mid) => {}
                _ => add_unique_mate_candidate(candidates, mid, z_axis, x_axis, 0.4),
            }
        }
    }

    // Boundary edges on this face: hole / arc centers, sharp corners and edge midpoints
    for e in &boundary {
        match e.shape {
            EdgeShape::Closed { center, .. } | EdgeShape::Arc { center, .. } => {
                add_unique_mate_candidate(candidates, center, z_axis, x_axis, 0.4);
            }
            EdgeShape::Open { ends, .. } => {
                for p in ends {
                    add_unique_mate_candidate(candidates, p, z_axis, x_axis, 0.4);
                }
            }
            EdgeShape::Point(_) => {}
        }
    }
}

pub fn fit_circle_3d_from_polyline(pts: &[[f32; 3]]) -> Option<(DVec3, DVec3, f64)> {
    let n = pts.len();
    if n < 3 {
        return None;
    }
    let is_closed = n >= 4 && {
        let d0 = pts[0][0] - pts[n - 1][0];
        let d1 = pts[0][1] - pts[n - 1][1];
        let d2 = pts[0][2] - pts[n - 1][2];
        (d0 * d0 + d1 * d1 + d2 * d2).sqrt() <= 0.5
    };
    let eff_n = if is_closed { n - 1 } else { n };
    if eff_n < 3 {
        return None;
    }

    let idx0 = 0;
    let idx1 = eff_n / 3;
    let idx2 = (2 * eff_n) / 3;

    let p0 = DVec3::new(pts[idx0][0] as f64, pts[idx0][1] as f64, pts[idx0][2] as f64);
    let p1 = DVec3::new(pts[idx1][0] as f64, pts[idx1][1] as f64, pts[idx1][2] as f64);
    let p2 = DVec3::new(pts[idx2][0] as f64, pts[idx2][1] as f64, pts[idx2][2] as f64);

    let v1 = p1 - p0;
    let v2 = p2 - p0;
    let norm = v1.cross(v2);
    let norm_len = norm.length();
    if norm_len < 1e-6 {
        return None;
    }
    let z_axis = norm / norm_len;

    let v1_sq = v1.length_squared();
    let v2_sq = v2.length_squared();
    let num = v1_sq * v2.cross(z_axis) + v2_sq * z_axis.cross(v1);
    let center = p0 + num / (2.0 * norm_len);
    let radius = (p0 - center).length();

    if radius < 1e-3 || radius > 1e6 {
        return None;
    }

    let tol = (radius * 0.15).clamp(0.05, 5.0);
    for p in pts {
        let pt = DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64);
        let d = (pt - center).length();
        if (d - radius).abs() > tol {
            return None;
        }
    }

    Some((center, z_axis, radius))
}

/// Distance (mm) under which the two ends of an edge polyline count as one point (closed edge).
const CLOSED_EDGE_TOL_MM: f64 = 0.1;

/// Mate-relevant shape of a B-rep edge polyline. The polyline is only a display sampling of
/// the exact curve (a circle may arrive as a hexagon), so the shape is classified from the
/// whole polyline, never from its sample count.
#[derive(Copy, Clone, Debug)]
enum EdgeShape {
    Point(DVec3),
    /// Closed curve (circle, ellipse, closed spline): only its center is a mate target.
    Closed { center: DVec3, z_axis: DVec3, x_axis: DVec3 },
    /// Open circular arc: only its center is a mate target (its ends are the neighbouring
    /// edges' corners).
    Arc { center: DVec3, z_axis: DVec3, x_axis: DVec3 },
    /// Open non-circular edge (line, spline): start, midpoint sample, end.
    Open { ends: [DVec3; 3], dir: DVec3 },
}

fn dv(p: [f32; 3]) -> DVec3 {
    DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64)
}

fn perpendicular_x(z_axis: DVec3, hint: DVec3) -> DVec3 {
    let mut x = hint.normalize_or_zero();
    if x.length_squared() < 1e-6 || x.dot(z_axis).abs() > 0.99 {
        x = if z_axis.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
    }
    (x - z_axis * z_axis.dot(x)).normalize_or_zero()
}

fn classify_edge(pts: &[[f32; 3]]) -> Option<EdgeShape> {
    let p0 = dv(*pts.first()?);
    if pts.len() == 1 {
        return Some(EdgeShape::Point(p0));
    }
    let p_last = dv(pts[pts.len() - 1]);
    let closed = pts.len() >= 4 && (p_last - p0).length() <= CLOSED_EDGE_TOL_MM;
    let fit = fit_circle_3d_from_polyline(pts);
    if closed {
        let (center, z_axis) = match fit {
            Some((c, z, _)) => (c, z),
            None => {
                let n = pts.len() - 1;
                let c = pts[..n].iter().map(|p| dv(*p)).sum::<DVec3>() / n as f64;
                let a = dv(pts[n / 3]) - p0;
                let b = dv(pts[(2 * n) / 3]) - p0;
                let z = a.cross(b).normalize_or_zero();
                (c, if z.length_squared() < 1e-6 { DVec3::Z } else { z })
            }
        };
        let x_axis = perpendicular_x(z_axis, p0 - center);
        return Some(EdgeShape::Closed { center, z_axis, x_axis });
    }
    if let Some((center, z_axis, _)) = fit {
        let x_axis = perpendicular_x(z_axis, p0 - center);
        return Some(EdgeShape::Arc { center, z_axis, x_axis });
    }
    let mid = dv(pts[pts.len() / 2]);
    let dir = (p_last - p0).normalize_or_zero();
    Some(EdgeShape::Open { ends: [p0, mid, p_last], dir: if dir.length_squared() < 1e-6 { DVec3::Z } else { dir } })
}

fn populate_edge_mate_references(candidates: &mut Vec<MateFrame>, edge: &EdgePolyline) {
    match classify_edge(&edge.points_mm) {
        None => {}
        Some(EdgeShape::Point(p)) => {
            candidates.push(MateFrame::new(p.to_array(), DVec3::Z.to_array(), DVec3::X.to_array()));
        }
        Some(EdgeShape::Closed { center, z_axis, x_axis }) | Some(EdgeShape::Arc { center, z_axis, x_axis }) => {
            // The pickers treat `candidates[0]` of a circular edge as its center.
            candidates.push(MateFrame::new(center.to_array(), z_axis.to_array(), x_axis.to_array()));
        }
        Some(EdgeShape::Open { ends, dir }) => {
            let x_axis = perpendicular_x(dir, DVec3::X);
            for p in ends {
                candidates.push(MateFrame::new(p.to_array(), dir.to_array(), x_axis.to_array()));
            }
        }
    }
}

pub fn collect_hover_mate_references_for_entity(
    mesh: &BRepSceneMesh,
    entity: HoverEntity,
) -> Vec<MateFrame> {
    let mut candidates = Vec::new();
    match entity {
        HoverEntity::Face(fid) => {
            let face_desc = mesh.faces.iter().find(|f| f.face_id == fid);
            let mut face_verts = Vec::new();
            let mut vert_normals = Vec::new();
            for (i, &v_fid) in mesh.vertex_face_ids.iter().enumerate() {
                if v_fid == fid && i < mesh.positions_mm.len() {
                    let p = mesh.positions_mm[i];
                    face_verts.push(DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64));
                    if let Some(&n) = mesh.normals.get(i) {
                        vert_normals.push(DVec3::new(n[0] as f64, n[1] as f64, n[2] as f64));
                    }
                }
            }

            match face_desc.map(|f| f.kind) {
                Some(FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. }) => {
                    let mut axis_norm = axis_dir.normalize_or_zero();
                    if axis_norm.length_squared() < 1e-6 {
                        axis_norm = DVec3::Z;
                    }
                    let mut x_axis = if axis_norm.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
                    x_axis = (x_axis - axis_norm * axis_norm.dot(x_axis)).normalize_or_zero();

                    let (t_min, t_max) = if !face_verts.is_empty() {
                        let mut t_min = f64::INFINITY;
                        let mut t_max = f64::NEG_INFINITY;
                        for &p in &face_verts {
                            let t = (p - axis_origin).dot(axis_norm);
                            t_min = t_min.min(t);
                            t_max = t_max.max(t);
                        }
                        (t_min, t_max)
                    } else {
                        (-10.0, 10.0)
                    };

                    let p_bot = axis_origin + t_min * axis_norm;
                    let p_mid = axis_origin + 0.5 * (t_min + t_max) * axis_norm;
                    let p_top = axis_origin + t_max * axis_norm;

                    candidates.push(MateFrame::new(p_bot.to_array(), axis_norm.to_array(), x_axis.to_array()));
                    candidates.push(MateFrame::new(p_mid.to_array(), axis_norm.to_array(), x_axis.to_array()));
                    candidates.push(MateFrame::new(p_top.to_array(), axis_norm.to_array(), x_axis.to_array()));
                }
                Some(FaceSurfaceKind::Plane { origin, normal }) => {
                    let mut z_axis = normal.normalize_or_zero();
                    if z_axis.length_squared() < 1e-6 {
                        z_axis = DVec3::Z;
                    }
                    let mut x_axis = if z_axis.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
                    x_axis = (x_axis - z_axis * z_axis.dot(x_axis)).normalize_or_zero();
                    let y_axis = z_axis.cross(x_axis).normalize_or_zero();

                    populate_planar_face_mate_references(
                        &mut candidates,
                        mesh,
                        &face_verts,
                        origin,
                        z_axis,
                        x_axis,
                        y_axis,
                    );
                }
                _ => {
                    let avg_norm = if !vert_normals.is_empty() {
                        let sum = vert_normals.iter().copied().sum::<DVec3>() / (vert_normals.len() as f64);
                        sum.normalize_or_zero()
                    } else {
                        DVec3::Z
                    };
                    let z_axis = if avg_norm.length_squared() < 1e-6 { DVec3::Z } else { avg_norm };
                    let mut x_axis = if z_axis.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
                    x_axis = (x_axis - z_axis * z_axis.dot(x_axis)).normalize_or_zero();
                    let y_axis = z_axis.cross(x_axis).normalize_or_zero();

                    let origin = if !face_verts.is_empty() {
                        face_verts.iter().copied().sum::<DVec3>() / (face_verts.len() as f64)
                    } else {
                        DVec3::ZERO
                    };

                    populate_planar_face_mate_references(
                        &mut candidates,
                        mesh,
                        &face_verts,
                        origin,
                        z_axis,
                        x_axis,
                        y_axis,
                    );
                }
            }
        }
        HoverEntity::Edge(eid) => {
            if let Some(edge) = mesh.edges.iter().find(|e| e.edge_id == eid) {
                populate_edge_mate_references(&mut candidates, edge);
            }
        }
    }
    candidates
}

/// Owner id of the assembly origin mate target (the server treats instance 0 as the world).
pub const ASSEMBLY_ORIGIN_OWNER: u64 = 0;

pub type MateCandidatePickResult =(Option<(u64, MateFrame)>, Vec<[f32; 3]>, Option<(u64, u32)>);

fn measure_edge_screen_distances(
    pts: &[[f32; 3]],
    mat: Mat4,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
) -> (f32, f32, f32, f32) {
    if pts.is_empty() {
        return (f32::INFINITY, f32::INFINITY, f32::INFINITY, f32::INFINITY);
    }
    let pts_world: Vec<DVec3> = pts
        .iter()
        .map(|p| mat.transform_point3(Vec3::from_array(*p)).as_dvec3())
        .collect();

    let dist_p0 = camera
        .project_world_to_screen(pts_world[0], viewport_size)
        .map(|(s, _)| (cursor_px - s).length())
        .unwrap_or(f32::INFINITY);

    let dist_plast = camera
        .project_world_to_screen(pts_world[pts_world.len() - 1], viewport_size)
        .map(|(s, _)| (cursor_px - s).length())
        .unwrap_or(f32::INFINITY);

    let mid_idx = pts_world.len() / 2;
    let dist_pmid = camera
        .project_world_to_screen(pts_world[mid_idx], viewport_size)
        .map(|(s, _)| (cursor_px - s).length())
        .unwrap_or(f32::INFINITY);

    let mut min_edge_dist = f32::INFINITY;
    for win in pts_world.windows(2) {
        if let (Some((s0, _)), Some((s1, _))) = (
            camera.project_world_to_screen(win[0], viewport_size),
            camera.project_world_to_screen(win[1], viewport_size),
        ) {
            let v = s1 - s0;
            let l_sq = v.length_squared();
            let t = if l_sq < 1e-6 {
                0.0
            } else {
                ((cursor_px - s0).dot(v) / l_sq).clamp(0.0, 1.0)
            };
            let proj = s0 + v * t;
            let d = (cursor_px - proj).length();
            if d < min_edge_dist {
                min_edge_dist = d;
            }
        }
    }

    (min_edge_dist, dist_p0, dist_plast, dist_pmid)
}

pub fn pick_mate_reference_with_candidates(
    parts: &[PartBody],
    instances: &[(AssemblyInstance, &PartBody)],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
    pixel_tol: f32,
    locked_face: Option<(u64, u32)>,
) -> MateCandidatePickResult {
    let mut candidate_world_points = Vec::new();
    let mut candidate_items: Vec<(u64, MateFrame, Vec3)> = Vec::new();
    let mut active_face: Option<(u64, u32)> = None;
    let mut auto_picked_center: Option<(u64, MateFrame)> = None;

    let is_assembly = !instances.is_empty();

    // 1. Shift-locked face has first priority
    if let Some((l_owner, l_face_id)) = locked_face {
        if is_assembly {
            if let Some((inst, part)) = instances.iter().find(|(i, _)| i.instance_id == l_owner) {
                let mat = crate::scene_builder::assembly_instance_matrix(inst);
                let cand_local = collect_hover_mate_references_for_entity(&part.mesh, HoverEntity::Face(l_face_id));
                for f in cand_local {
                    let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                    let w_v = mat.transform_point3(loc_v);
                    candidate_world_points.push(w_v.to_array());
                    candidate_items.push((inst.instance_id, f, w_v));
                }
                active_face = Some((l_owner, l_face_id));
            }
        } else if let Some(part) = parts.iter().find(|p| p.part_id as u64 == l_owner) {
            let cand_local = collect_hover_mate_references_for_entity(&part.mesh, HoverEntity::Face(l_face_id));
            for f in cand_local {
                let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                candidate_world_points.push(loc_v.to_array());
                candidate_items.push((part.part_id as u64, f, loc_v));
            }
            active_face = Some((l_owner, l_face_id));
        }
    } else {
        // 2. Check if hovering directly near an explicit mate reference
        let mut best_explicit: Option<((u64, MateFrame), f32)> = None;
        if is_assembly {
            // The assembly origin is a mate target: owner `ASSEMBLY_ORIGIN_OWNER` (instance 0),
            // identity frame at the world origin.
            if let Some((s_px, _)) = camera.project_world_to_screen(DVec3::ZERO, viewport_size) {
                let dist = (cursor_px - s_px).length();
                if dist <= pixel_tol {
                    best_explicit = Some(((ASSEMBLY_ORIGIN_OWNER, MateFrame::default()), dist));
                }
            }
            for (inst, part) in instances {
                if !inst.visible {
                    continue;
                }
                let mat = crate::scene_builder::assembly_instance_matrix(inst);
                for mc in part.mate_references.iter().filter(|mc| mc.visible) {
                    let mc_frame = mc.resolved_frame();
                    let loc_v = Vec3::new(mc_frame.origin_local_mm[0] as f32, mc_frame.origin_local_mm[1] as f32, mc_frame.origin_local_mm[2] as f32);
                    let w_v = mat.transform_point3(loc_v);
                    let w_dvec = DVec3::new(w_v.x as f64, w_v.y as f64, w_v.z as f64);
                    if let Some((s_px, _)) = camera.project_world_to_screen(w_dvec, viewport_size) {
                        let dist = (cursor_px - s_px).length();
                        if dist <= pixel_tol && best_explicit.as_ref().is_none_or(|(_, bd)| dist < *bd) {
                            best_explicit = Some(((inst.instance_id, mc_frame), dist));
                        }
                    }
                }
            }
        } else {
            for part in parts {
                if !part.visible {
                    continue;
                }
                for mc in part.mate_references.iter().filter(|mc| mc.visible) {
                    let mc_frame = mc.resolved_frame();
                    let loc_v = Vec3::new(mc_frame.origin_local_mm[0] as f32, mc_frame.origin_local_mm[1] as f32, mc_frame.origin_local_mm[2] as f32);
                    let w_dvec = DVec3::new(loc_v.x as f64, loc_v.y as f64, loc_v.z as f64);
                    if let Some((s_px, _)) = camera.project_world_to_screen(w_dvec, viewport_size) {
                        let dist = (cursor_px - s_px).length();
                        if dist <= pixel_tol && best_explicit.as_ref().is_none_or(|(_, bd)| dist < *bd) {
                            best_explicit = Some(((part.part_id as u64, mc_frame), dist));
                        }
                    }
                }
            }
        }

        if let Some((hit, _)) = best_explicit {
            return (Some(hit), Vec::new(), None);
        }

        // 3. Raycast to find the closest hovered face under cursor
        let (ro, rd) = camera.screen_ray(cursor_px, viewport_size);
        if is_assembly {
            let mut closest_face: Option<(u64, u32, &PartBody, Mat4, f64)> = None;
            for (inst, part) in instances {
                if !inst.visible {
                    continue;
                }
                let mat = crate::scene_builder::assembly_instance_matrix(inst);
                let inv_mat = mat.inverse();
                let ro_loc = inv_mat.transform_point3(ro.as_vec3());
                let rd_loc = inv_mat.transform_vector3(rd.as_vec3());
                let ro_d = DVec3::new(ro_loc.x as f64, ro_loc.y as f64, ro_loc.z as f64);
                let rd_d = DVec3::new(rd_loc.x as f64, rd_loc.y as f64, rd_loc.z as f64).normalize_or_zero();

                if let Some(hit) = pick_brep_face(&part.mesh, ro_d, rd_d) {
                    let hit_w = mat.transform_point3(Vec3::new(hit.hit_world_mm.x as f32, hit.hit_world_mm.y as f32, hit.hit_world_mm.z as f32));
                    let dist = (DVec3::new(hit_w.x as f64, hit_w.y as f64, hit_w.z as f64) - ro).dot(rd);
                    if dist > 0.0 && closest_face.as_ref().is_none_or(|(_, _, _, _, bd)| dist < *bd) {
                        closest_face = Some((inst.instance_id, hit.face_id, *part, mat, dist));
                    }
                }
            }

            if let Some((inst_id, fid, part, mat, _)) = closest_face {
                let cand_local = collect_hover_mate_references_for_entity(&part.mesh, HoverEntity::Face(fid));
                for f in cand_local {
                    let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                    let w_v = mat.transform_point3(loc_v);
                    candidate_world_points.push(w_v.to_array());
                    candidate_items.push((inst_id, f, w_v));
                }
                active_face = Some((inst_id, fid));

                // Also check if pick_assembly_edge hits an edge within 18.0 px!
                let edge_tol = 18.0_f32;
                if let Some((e_inst_id, edge_ref)) = pick_assembly_edge(instances, camera, cursor_px, viewport_size, edge_tol)
                    && let Some((e_inst, e_part)) = instances.iter().find(|(i, _)| i.instance_id == e_inst_id)
                {
                    let e_mat = crate::scene_builder::assembly_instance_matrix(e_inst);
                    let cand_edge = collect_hover_mate_references_for_entity(&e_part.mesh, HoverEntity::Edge(edge_ref.edge_id));
                    for f in &cand_edge {
                        let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                        let w_v = e_mat.transform_point3(loc_v);
                        if !candidate_items.iter().any(|(oid, _, wp)| *oid == e_inst_id && wp.distance(w_v) < 0.01) {
                            candidate_world_points.push(w_v.to_array());
                            candidate_items.push((e_inst_id, *f, w_v));
                        }
                    }
                    if let Some(edge) = e_part.mesh.edges.iter().find(|e| e.edge_id == edge_ref.edge_id)
                        && fit_circle_3d_from_polyline(&edge.points_mm).is_some()
                        && !cand_edge.is_empty()
                    {
                        let (min_edge_dist_px, dist_p0_px, dist_plast_px, _) =
                            measure_edge_screen_distances(&edge.points_mm, e_mat, camera, cursor_px, viewport_size);
                        let is_closed = edge.points_mm.first().zip(edge.points_mm.last())
                            .is_some_and(|(p0, p1)| (Vec3::from_array(*p0) - Vec3::from_array(*p1)).length() <= 0.1);
                        let closer_to_curve = is_closed || min_edge_dist_px < dist_p0_px.min(dist_plast_px);
                        if min_edge_dist_px <= 18.0 && closer_to_curve {
                            let center_loc = Vec3::new(cand_edge[0].origin_local_mm[0] as f32, cand_edge[0].origin_local_mm[1] as f32, cand_edge[0].origin_local_mm[2] as f32);
                            let center_w = e_mat.transform_point3(center_loc).as_dvec3();
                            let center_dist = camera.project_world_to_screen(center_w, viewport_size)
                                .map(|(s, _)| (cursor_px - s).length())
                                .unwrap_or(f32::INFINITY);
                            let any_closer = candidate_items.iter().any(|(_, f, wp)| {
                                let is_same = (f.origin_local_mm[0] - cand_edge[0].origin_local_mm[0]).abs() < 1e-3
                                    && (f.origin_local_mm[1] - cand_edge[0].origin_local_mm[1]).abs() < 1e-3
                                    && (f.origin_local_mm[2] - cand_edge[0].origin_local_mm[2]).abs() < 1e-3;
                                if is_same {
                                    return false;
                                }
                                let wp_d = DVec3::new(wp.x as f64, wp.y as f64, wp.z as f64);
                                camera.project_world_to_screen(wp_d, viewport_size).is_some_and(|(s, _)| {
                                    let d = (cursor_px - s).length();
                                    d < 14.0 && d < center_dist
                                })
                            });
                            if !any_closer {
                                auto_picked_center = Some((e_inst_id, cand_edge[0]));
                            }
                        }
                    }
                }
            } else {
                // If no face was hit, check if an edge is hovered!
                let edge_tol = pixel_tol.max(18.0);
                if let Some((inst_id, edge_ref)) = pick_assembly_edge(instances, camera, cursor_px, viewport_size, edge_tol)
                    && let Some((inst, part)) = instances.iter().find(|(i, _)| i.instance_id == inst_id)
                {
                    let mat = crate::scene_builder::assembly_instance_matrix(inst);
                    let cand_local = collect_hover_mate_references_for_entity(&part.mesh, HoverEntity::Edge(edge_ref.edge_id));
                    for f in &cand_local {
                        let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                        let w_v = mat.transform_point3(loc_v);
                        if !candidate_items.iter().any(|(oid, _, wp)| *oid == inst_id && wp.distance(w_v) < 0.01) {
                            candidate_world_points.push(w_v.to_array());
                            candidate_items.push((inst_id, *f, w_v));
                        }
                    }
                    if let Some(edge) = part.mesh.edges.iter().find(|e| e.edge_id == edge_ref.edge_id)
                        && fit_circle_3d_from_polyline(&edge.points_mm).is_some()
                        && !cand_local.is_empty()
                    {
                        let (min_edge_dist_px, dist_p0_px, dist_plast_px, _) =
                            measure_edge_screen_distances(&edge.points_mm, mat, camera, cursor_px, viewport_size);
                        let is_closed = edge.points_mm.first().zip(edge.points_mm.last())
                            .is_some_and(|(p0, p1)| (Vec3::from_array(*p0) - Vec3::from_array(*p1)).length() <= 0.1);
                        let closer_to_curve = is_closed || min_edge_dist_px < dist_p0_px.min(dist_plast_px);
                        if min_edge_dist_px <= 28.0 || closer_to_curve {
                            let center_loc = Vec3::new(cand_local[0].origin_local_mm[0] as f32, cand_local[0].origin_local_mm[1] as f32, cand_local[0].origin_local_mm[2] as f32);
                            let center_w = mat.transform_point3(center_loc).as_dvec3();
                            let center_dist = camera.project_world_to_screen(center_w, viewport_size)
                                .map(|(s, _)| (cursor_px - s).length())
                                .unwrap_or(f32::INFINITY);
                            let any_closer = candidate_items.iter().any(|(_, f, wp)| {
                                let is_same = (f.origin_local_mm[0] - cand_local[0].origin_local_mm[0]).abs() < 1e-3
                                    && (f.origin_local_mm[1] - cand_local[0].origin_local_mm[1]).abs() < 1e-3
                                    && (f.origin_local_mm[2] - cand_local[0].origin_local_mm[2]).abs() < 1e-3;
                                if is_same {
                                    return false;
                                }
                                let wp_d = DVec3::new(wp.x as f64, wp.y as f64, wp.z as f64);
                                camera.project_world_to_screen(wp_d, viewport_size).is_some_and(|(s, _)| {
                                    let d = (cursor_px - s).length();
                                    d < 14.0 && d < center_dist
                                })
                            });
                            if !any_closer {
                                auto_picked_center = Some((inst_id, cand_local[0]));
                            }
                        }
                    }
                }

                // Scan all visible instances for any candidate from collect_part_mate_references(part)
                let snap_tol = pixel_tol.max(18.0);
                let ro_f = Vec3::new(ro.x as f32, ro.y as f32, ro.z as f32);
                let depth_tol = (camera.distance_mm as f64 * 0.0025).clamp(0.15, 0.75);
                for (inst, part) in instances {
                    if !inst.visible {
                        continue;
                    }
                    let mat = crate::scene_builder::assembly_instance_matrix(inst);
                    let mcs = collect_part_mate_references(part);
                    for mc in mcs {
                        let loc_v = Vec3::new(mc.origin_local_mm[0] as f32, mc.origin_local_mm[1] as f32, mc.origin_local_mm[2] as f32);
                        let w_v = mat.transform_point3(loc_v);
                        let w_dvec = DVec3::new(w_v.x as f64, w_v.y as f64, w_v.z as f64);
                        if let Some((s_px, _)) = camera.project_world_to_screen(w_dvec, viewport_size) {
                            let dist = (cursor_px - s_px).length();
                            if dist <= snap_tol {
                                let dir_to_pt = (w_dvec - ro).normalize_or_zero();
                                let dist_to_pt = (w_dvec - ro).length();
                                let occluded = if let Some((_, _, _, t_face, _)) = pick_assembly_face(instances, ro_f, dir_to_pt.as_vec3()) {
                                    (t_face as f64) + depth_tol < dist_to_pt
                                } else {
                                    false
                                };
                                if !occluded && !candidate_items.iter().any(|(oid, _, wp)| *oid == inst.instance_id && wp.distance(w_v) < 0.01) {
                                    candidate_world_points.push(w_v.to_array());
                                    candidate_items.push((inst.instance_id, mc, w_v));
                                }
                            }
                        }
                    }
                }
            }
        } else {
            let mut closest_face: Option<(u64, u32, &PartBody, f64)> = None;
            for part in parts {
                if !part.visible {
                    continue;
                }
                if let Some(hit) = pick_brep_face(&part.mesh, ro, rd)
                    && hit.distance_mm > 0.0
                    && closest_face.as_ref().is_none_or(|(_, _, _, bd)| hit.distance_mm < *bd)
                {
                    closest_face = Some((part.part_id as u64, hit.face_id, part, hit.distance_mm));
                }
            }

            if let Some((p_id, fid, part, _)) = closest_face {
                let cand_local = collect_hover_mate_references_for_entity(&part.mesh, HoverEntity::Face(fid));
                for f in cand_local {
                    let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                    candidate_world_points.push(loc_v.to_array());
                    candidate_items.push((p_id, f, loc_v));
                }
                active_face = Some((p_id, fid));

                // Also check if pick_brep_edge hits an edge!
                let edge_tol = 18.0_f32;
                if let Some(edge_hit) = pick_brep_edge(parts, camera, cursor_px, viewport_size, edge_tol)
                    && let Some(e_part) = parts.iter().find(|p| p.part_id == edge_hit.edge_ref.part_id)
                {
                    let cand_edge = collect_hover_mate_references_for_entity(&e_part.mesh, HoverEntity::Edge(edge_hit.edge_ref.edge_id));
                    for f in &cand_edge {
                        let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                        if !candidate_items.iter().any(|(oid, _, wp)| *oid == e_part.part_id as u64 && wp.distance(loc_v) < 0.01) {
                            candidate_world_points.push(loc_v.to_array());
                            candidate_items.push((e_part.part_id as u64, *f, loc_v));
                        }
                    }
                    if let Some(edge) = e_part.mesh.edges.iter().find(|e| e.edge_id == edge_hit.edge_ref.edge_id)
                        && fit_circle_3d_from_polyline(&edge.points_mm).is_some()
                        && !cand_edge.is_empty()
                    {
                        let (min_edge_dist_px, dist_p0_px, dist_plast_px, _) =
                            measure_edge_screen_distances(&edge.points_mm, Mat4::IDENTITY, camera, cursor_px, viewport_size);
                        let is_closed = edge.points_mm.first().zip(edge.points_mm.last())
                            .is_some_and(|(p0, p1)| (Vec3::from_array(*p0) - Vec3::from_array(*p1)).length() <= 0.1);
                        let closer_to_curve = is_closed || min_edge_dist_px < dist_p0_px.min(dist_plast_px);
                        if min_edge_dist_px <= 18.0 && closer_to_curve {
                            let center_loc = Vec3::new(cand_edge[0].origin_local_mm[0] as f32, cand_edge[0].origin_local_mm[1] as f32, cand_edge[0].origin_local_mm[2] as f32);
                            let center_w = center_loc.as_dvec3();
                            let center_dist = camera.project_world_to_screen(center_w, viewport_size)
                                .map(|(s, _)| (cursor_px - s).length())
                                .unwrap_or(f32::INFINITY);
                            let any_closer = candidate_items.iter().any(|(_, f, wp)| {
                                let is_same = (f.origin_local_mm[0] - cand_edge[0].origin_local_mm[0]).abs() < 1e-3
                                    && (f.origin_local_mm[1] - cand_edge[0].origin_local_mm[1]).abs() < 1e-3
                                    && (f.origin_local_mm[2] - cand_edge[0].origin_local_mm[2]).abs() < 1e-3;
                                if is_same {
                                    return false;
                                }
                                let wp_d = DVec3::new(wp.x as f64, wp.y as f64, wp.z as f64);
                                camera.project_world_to_screen(wp_d, viewport_size).is_some_and(|(s, _)| {
                                    let d = (cursor_px - s).length();
                                    d < 14.0 && d < center_dist
                                })
                            });
                            if !any_closer {
                                auto_picked_center = Some((e_part.part_id as u64, cand_edge[0]));
                            }
                        }
                    }
                }
            } else {
                // If no face was hit, check if an edge is hovered!
                let edge_tol = pixel_tol.max(18.0);
                if let Some(edge_hit) = pick_brep_edge(parts, camera, cursor_px, viewport_size, edge_tol)
                    && let Some(part) = parts.iter().find(|p| p.part_id == edge_hit.edge_ref.part_id)
                {
                    let cand_local = collect_hover_mate_references_for_entity(&part.mesh, HoverEntity::Edge(edge_hit.edge_ref.edge_id));
                    for f in &cand_local {
                        let loc_v = Vec3::new(f.origin_local_mm[0] as f32, f.origin_local_mm[1] as f32, f.origin_local_mm[2] as f32);
                        if !candidate_items.iter().any(|(oid, _, wp)| *oid == part.part_id as u64 && wp.distance(loc_v) < 0.01) {
                            candidate_world_points.push(loc_v.to_array());
                            candidate_items.push((part.part_id as u64, *f, loc_v));
                        }
                    }
                    if let Some(edge) = part.mesh.edges.iter().find(|e| e.edge_id == edge_hit.edge_ref.edge_id)
                        && fit_circle_3d_from_polyline(&edge.points_mm).is_some()
                        && !cand_local.is_empty()
                    {
                        let (min_edge_dist_px, dist_p0_px, dist_plast_px, _) =
                            measure_edge_screen_distances(&edge.points_mm, Mat4::IDENTITY, camera, cursor_px, viewport_size);
                        let is_closed = edge.points_mm.first().zip(edge.points_mm.last())
                            .is_some_and(|(p0, p1)| (Vec3::from_array(*p0) - Vec3::from_array(*p1)).length() <= 0.1);
                        let closer_to_curve = is_closed || min_edge_dist_px < dist_p0_px.min(dist_plast_px);
                        if min_edge_dist_px <= 28.0 || closer_to_curve {
                            let center_loc = Vec3::new(cand_local[0].origin_local_mm[0] as f32, cand_local[0].origin_local_mm[1] as f32, cand_local[0].origin_local_mm[2] as f32);
                            let center_w = center_loc.as_dvec3();
                            let center_dist = camera.project_world_to_screen(center_w, viewport_size)
                                .map(|(s, _)| (cursor_px - s).length())
                                .unwrap_or(f32::INFINITY);
                            let any_closer = candidate_items.iter().any(|(_, f, wp)| {
                                let is_same = (f.origin_local_mm[0] - cand_local[0].origin_local_mm[0]).abs() < 1e-3
                                    && (f.origin_local_mm[1] - cand_local[0].origin_local_mm[1]).abs() < 1e-3
                                    && (f.origin_local_mm[2] - cand_local[0].origin_local_mm[2]).abs() < 1e-3;
                                if is_same {
                                    return false;
                                }
                                let wp_d = DVec3::new(wp.x as f64, wp.y as f64, wp.z as f64);
                                camera.project_world_to_screen(wp_d, viewport_size).is_some_and(|(s, _)| {
                                    let d = (cursor_px - s).length();
                                    d < 14.0 && d < center_dist
                                })
                            });
                            if !any_closer {
                                auto_picked_center = Some((part.part_id as u64, cand_local[0]));
                            }
                        }
                    }
                }

                // Scan all visible parts for any candidate from collect_part_mate_references(part)
                let snap_tol = pixel_tol.max(18.0);
                let depth_tol = (camera.distance_mm as f64 * 0.0025).clamp(0.15, 0.75);
                for part in parts {
                    if !part.visible {
                        continue;
                    }
                    let mcs = collect_part_mate_references(part);
                    for mc in mcs {
                        let loc_v = Vec3::new(mc.origin_local_mm[0] as f32, mc.origin_local_mm[1] as f32, mc.origin_local_mm[2] as f32);
                        let w_dvec = DVec3::new(loc_v.x as f64, loc_v.y as f64, loc_v.z as f64);
                        if let Some((s_px, _)) = camera.project_world_to_screen(w_dvec, viewport_size) {
                            let dist = (cursor_px - s_px).length();
                            if dist <= snap_tol {
                                let dir_to_pt = (w_dvec - ro).normalize_or_zero();
                                let dist_to_pt = (w_dvec - ro).length();
                                let occluded = parts.iter().any(|p| {
                                    p.visible && pick_brep_face(&p.mesh, ro, dir_to_pt).is_some_and(|hit| hit.distance_mm + depth_tol < dist_to_pt)
                                });
                                if !occluded && !candidate_items.iter().any(|(oid, _, wp)| *oid == part.part_id as u64 && wp.distance(loc_v) < 0.01) {
                                    candidate_world_points.push(loc_v.to_array());
                                    candidate_items.push((part.part_id as u64, mc, loc_v));
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Pick the closest candidate within tolerance
    let mut best: Option<((u64, MateFrame), f32)> = None;
    if let Some((center_owner, center_frame)) = auto_picked_center {
        let center_w = if is_assembly {
            if let Some((inst, _)) = instances.iter().find(|(i, _)| i.instance_id == center_owner) {
                let mat = crate::scene_builder::assembly_instance_matrix(inst);
                let loc_v = Vec3::new(center_frame.origin_local_mm[0] as f32, center_frame.origin_local_mm[1] as f32, center_frame.origin_local_mm[2] as f32);
                mat.transform_point3(loc_v).as_dvec3()
            } else {
                DVec3::from_array(center_frame.origin_local_mm)
            }
        } else {
            DVec3::from_array(center_frame.origin_local_mm)
        };
        let center_dist_px = camera.project_world_to_screen(center_w, viewport_size)
            .map(|(s, _)| (cursor_px - s).length())
            .unwrap_or(f32::INFINITY);

        let mut closer_candidate: Option<((u64, MateFrame), f32)> = None;
        for (owner_id, frame, world_pos) in &candidate_items {
            let loc_orig = frame.origin_local_mm;
            let is_same_as_center = (loc_orig[0] - center_frame.origin_local_mm[0]).abs() < 1e-3
                && (loc_orig[1] - center_frame.origin_local_mm[1]).abs() < 1e-3
                && (loc_orig[2] - center_frame.origin_local_mm[2]).abs() < 1e-3;
            if is_same_as_center {
                continue;
            }
            let w_dvec = DVec3::new(world_pos.x as f64, world_pos.y as f64, world_pos.z as f64);
            if let Some((s_px, _)) = camera.project_world_to_screen(w_dvec, viewport_size) {
                let dist = (cursor_px - s_px).length();
                if dist < 14.0 && dist < center_dist_px && closer_candidate.as_ref().is_none_or(|(_, bd)| dist < *bd) {
                    closer_candidate = Some(((*owner_id, *frame), dist));
                }
            }
        }

        if let Some((closer_hit, dist)) = closer_candidate {
            best = Some((closer_hit, dist));
        } else {
            best = Some(((center_owner, center_frame), center_dist_px));
        }
    } else {
        let max_snap_tol = if active_face.is_some() {
            500.0_f32
        } else {
            pixel_tol.max(18.0)
        };

        for (owner_id, frame, world_pos) in candidate_items {
            let w_dvec = DVec3::new(world_pos.x as f64, world_pos.y as f64, world_pos.z as f64);
            if let Some((s_px, _)) = camera.project_world_to_screen(w_dvec, viewport_size) {
                let dist = (cursor_px - s_px).length();
                if dist <= max_snap_tol && best.as_ref().is_none_or(|(_, bd)| dist < *bd) {
                    best = Some(((owner_id, frame), dist));
                }
            }
        }
    }

    (best.map(|(hit, _)| hit), candidate_world_points, active_face)
}

/// Picks the closest explicit or implicit mate reference within `pixel_tol` screen pixels.
/// Returns `(owner_id, local_mate_frame)` where `owner_id` is the assembly `instance_id` (when `instances` is non-empty)
/// or `part.part_id as u64` (in Part Studio), with `local_mate_frame` in part local coordinates.
pub fn pick_implicit_or_explicit_mate_reference(
    parts: &[PartBody],
    instances: &[(AssemblyInstance, &PartBody)],
    camera: &OrbitCamera,
    cursor_px: Vec2,
    viewport_size: Vec2,
    pixel_tol: f32,
) -> Option<(u64, MateFrame)> {
    let (best, _, _) = pick_mate_reference_with_candidates(
        parts,
        instances,
        camera,
        cursor_px,
        viewport_size,
        pixel_tol,
        None,
    );
    best
}

fn dist_to_segment_2d(p: DVec2, a: DVec2, b: DVec2) -> f64 {
    let ab = b - a;
    let len_sq = ab.length_squared();
    if len_sq < 1e-12 {
        return (p - a).length();
    }
    let t = ((p - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    let proj = a + ab * t;
    (p - proj).length()
}

fn dist_to_arc_2d(p: DVec2, p_int: DVec2, r_arc: f64, ang_a: f64, diff: f64) -> f64 {
    let v = p - p_int;
    let dist = v.length();
    if dist < 1e-6 {
        return r_arc;
    }
    let ang_p = v.y.atan2(v.x);
    let mut rel = ang_p - ang_a;
    let two_pi = 2.0 * std::f64::consts::PI;
    if diff >= 0.0 {
        while rel < 0.0 {
            rel += two_pi;
        }
        while rel >= two_pi {
            rel -= two_pi;
        }
        if rel <= diff {
            (dist - r_arc).abs()
        } else {
            let pt_start = p_int + DVec2::new(ang_a.cos(), ang_a.sin()) * r_arc;
            let pt_end = p_int + DVec2::new((ang_a + diff).cos(), (ang_a + diff).sin()) * r_arc;
            (p - pt_start).length().min((p - pt_end).length())
        }
    } else {
        while rel > 0.0 {
            rel -= two_pi;
        }
        while rel <= -two_pi {
            rel += two_pi;
        }
        if rel >= diff {
            (dist - r_arc).abs()
        } else {
            let pt_start = p_int + DVec2::new(ang_a.cos(), ang_a.sin()) * r_arc;
            let pt_end = p_int + DVec2::new((ang_a + diff).cos(), (ang_a + diff).sin()) * r_arc;
            (p - pt_start).length().min((p - pt_end).length())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::PlaneCreationMode;
    use inventia_math::{Aabb3, DVec2, SketchRegion, Vec3};
    use inventia_protocol::{EdgePolyline, SketchPlaneRef};

    #[test]
    fn test_ray_aabb_intersect() {
        let aabb = Aabb3 {
            min: Vec3::new(-10.0, -10.0, -10.0),
            max: Vec3::new(10.0, 10.0, 10.0),
        };
        assert!(ray_aabb_intersect(DVec3::new(0.0, 0.0, 50.0), DVec3::NEG_Z, &aabb));
        assert!(!ray_aabb_intersect(DVec3::new(50.0, 50.0, 50.0), DVec3::NEG_Z, &aabb));
    }

    #[test]
    fn test_pick_brep_edge_front_vs_occluded() {
        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 200.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));

        // Front edge on z = 10, back edge on z = -10
        // Solid face at z = 5 between them (blocking z = -10)
        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [-20.0, -20.0, 5.0],
                [20.0, -20.0, 5.0],
                [20.0, 20.0, 5.0],
                [-20.0, 20.0, 5.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![],
            edges: vec![
                EdgePolyline {
                    edge_id: 10,
                    part_id: 1,
                    local_edge_index: 0,
                    points_mm: vec![[-15.0, 0.0, 10.0], [15.0, 0.0, 10.0]],
                },
                EdgePolyline {
                    edge_id: 20,
                    part_id: 1,
                    local_edge_index: 1,
                    points_mm: vec![[-15.0, 0.0, -10.0], [15.0, 0.0, -10.0]],
                },
            ],
            bounds: Some(Aabb3 {
                min: Vec3::new(-20.0, -20.0, -10.0),
                max: Vec3::new(20.0, 20.0, 10.0),
            }),
            ..Default::default()
        };

        let part = PartBody {
            part_id: 1,
            name: "TestPart".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: Vec::new(),
            info: Default::default(),
        };

        let vp = Vec2::new(800.0, 600.0);
        let cursor_front = Vec2::new(400.0, 300.0);

        // Should pick edge 10 (front), not edge 20 (occluded behind z = 5 face)
        let hit = pick_brep_edge(&[part], &cam, cursor_front, vp, 10.0);
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().edge_ref.edge_id, 10);
    }

    #[test]
    fn test_pick_custom_plane() {
        let mut plane = PlaneData {
            id: 42,
            name: "Offset Plane".to_string(),
            mode: PlaneCreationMode::default(),
            base: SketchPlaneRef::Datum(DatumPlane::Top),
            offset_mm: 20.0,
            offset_expr: None,
            tilt_u_deg: 0.0,
            tilt_v_deg: 0.0,
            frame: PlaneFrame3::from_datum(DatumPlane::Top),
            visible: true,
            display_size_mm: None,
        };
        plane.recompute_frame();

        let ro = DVec3::new(5.0, 5.0, 100.0);
        let rd = DVec3::NEG_Z;

        let hit = pick_custom_plane(&[&plane], ro, rd);
        assert!(hit.is_some());
        let (id, t) = hit.unwrap();
        assert_eq!(id, 42);
        assert!((t - 80.0).abs() < 1e-5);

        // Ray out of extent bounds
        let ro_far = DVec3::new(100.0, 5.0, 100.0);
        assert!(pick_custom_plane(&[&plane], ro_far, rd).is_none());

        // Enlarged card (per-axis) covers the far ray along u only.
        plane.display_size_mm = Some([-110.0, -10.0, 110.0, 10.0]);

        assert!(pick_custom_plane(&[&plane], ro_far, rd).is_some());
        assert!(pick_custom_plane(&[&plane], DVec3::new(5.0, 15.0, 100.0), rd).is_none());

        // Invisible plane
        plane.visible = false;
        assert!(pick_custom_plane(&[&plane], ro, rd).is_none());
    }

    #[test]
    fn test_pick_sketch_region_3d() {
        let mut sketch = SketchData::new(
            101,
            "Test Sketch".to_string(),
            SketchPlaneRef::Datum(DatumPlane::Top),
        );
        sketch.regions = vec![SketchRegion {
            index: 0,
            outer_ccw: vec![
                DVec2::new(-10.0, -10.0),
                DVec2::new(10.0, -10.0),
                DVec2::new(10.0, 10.0),
                DVec2::new(-10.0, 10.0),
            ],
            holes_ccw: vec![],
            area_mm2: 400.0,
            centroid_uv: DVec2::ZERO,
        }];
        sketch.visible = true;

        let ro = DVec3::new(2.0, 3.0, 50.0);
        let rd = DVec3::NEG_Z;

        let hit = pick_sketch_region_3d(&[&sketch], ro, rd);
        assert!(hit.is_some());
        let (rref, t) = hit.unwrap();
        assert_eq!(rref.sketch_id, 101);
        assert_eq!(rref.region_index, 0);
        assert!((t - 50.0).abs() < 1e-5);

        // Ray outside region
        let ro_out = DVec3::new(25.0, 25.0, 50.0);
        assert!(pick_sketch_region_3d(&[&sketch], ro_out, rd).is_none());

        // Invisible sketch
        sketch.visible = false;
        assert!(pick_sketch_region_3d(&[&sketch], ro, rd).is_none());
    }

    #[test]
    fn test_pick_datum_plane_filtered() {
        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 200.0,
            ..Default::default()
        };
        // Looking straight down onto Top plane (XY plane at z=0)
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));

        let vp = Vec2::new(800.0, 600.0);
        // Project a point on Top plane (15.0, 15.0, 0.0) where x != 0 and y != 0
        // so it only intersects Top plane and not Front (y=0) or Right (x=0)
        let (cursor_top, _) = cam
            .project_world_to_screen(DVec3::new(15.0, 15.0, 0.0), vp)
            .expect("should project");

        use inventia_protocol::datum::apply_datum_display;
        let hide = |k: DatumKind| {
            let mut t = Vec::new();
            apply_datum_display(&mut t, k, None, Some(false), None);
            t
        };

        // When all datums are visible, ray hits Top plane
        let hit = pick_datum_plane_filtered(&cam, cursor_top, vp, &[]);
        assert_eq!(hit.map(|(d, _)| d), Some(DatumPlane::Top));

        // When Top plane is hidden, ray does NOT hit Top plane
        let hit_hidden = pick_datum_plane_filtered(&cam, cursor_top, vp, &hide(DatumKind::Top));
        assert_eq!(hit_hidden, None);

        // A Top card shrunk to 20 x 20 mm no longer covers (15, 15).
        let mut small = Vec::new();
        apply_datum_display(&mut small, DatumKind::Top, None, None, Some([20.0, 20.0]));
        assert_eq!(pick_datum_plane_filtered(&cam, cursor_top, vp, &small), None);
        apply_datum_display(&mut small, DatumKind::Top, None, None, Some([20.0, 40.0]));
        assert_eq!(pick_datum_plane_filtered(&cam, cursor_top, vp, &small), None, "u still outside");
        apply_datum_display(&mut small, DatumKind::Top, None, None, Some([40.0, 40.0]));
        assert_eq!(pick_datum_plane_filtered(&cam, cursor_top, vp, &small).map(|(d, _)| d), Some(DatumPlane::Top));

        // Camera looking at Front plane (XZ plane at y=0)
        cam.view_normal_to(PlaneFrame3::from_datum(DatumPlane::Front));
        let (cursor_front, _) = cam
            .project_world_to_screen(DVec3::new(15.0, 0.0, 15.0), vp)
            .expect("should project");

        let hit_front = pick_datum_plane_filtered(&cam, cursor_front, vp, &[]);
        assert_eq!(hit_front.map(|(d, _)| d), Some(DatumPlane::Front));

        // Hide Front plane
        let hit_front_hidden = pick_datum_plane_filtered(&cam, cursor_front, vp, &hide(DatumKind::Front));
        assert_eq!(hit_front_hidden, None);
    }

    #[test]
    fn test_pick_sketch_dimension_2d() {
        let mut sketch = SketchData::new(
            201,
            "DimSketch".to_string(),
            SketchPlaneRef::Datum(DatumPlane::Top),
        );
        sketch.points = vec![
            DVec2::new(0.0, 0.0),    // 0
            DVec2::new(50.0, 0.0),   // 1
            DVec2::new(0.0, 30.0),   // 2
            DVec2::new(50.0, 30.0),  // 3
            DVec2::new(0.0, 40.0),   // 4
        ];
        sketch.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
            SketchCurve::Line { id: 3, start_idx: 0, end_idx: 4 },
        ];

        // Constraint 0: Horizontal dimension on points 0 and 1, label at (25.0, -15.0)
        sketch.constraints.push(SketchConstraint::Dimension {
            id: 1,
            kind: DimensionKind::Horizontal { p0: 0, p1: 1 },
            value_mm: 50.0,
            label_pos_uv: DVec2::new(25.0, -15.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        // Constraint 1: LineLineDistance between line 1 and line 2, label at (35.0, 15.0)
        sketch.constraints.push(SketchConstraint::Dimension {
            id: 2,
            kind: DimensionKind::LineLineDistance { line_a: 1, line_b: 2 },
            value_mm: 30.0,
            label_pos_uv: DVec2::new(35.0, 15.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        // Constraint 2: Angle between line 1 (along +X) and line 3 (along +Y), label at (15.0, 15.0)
        sketch.constraints.push(SketchConstraint::Dimension {
            id: 3,
            kind: DimensionKind::Angle { line_a: 1, line_b: 3 },
            value_mm: 90.0,
            label_pos_uv: DVec2::new(15.0, 15.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        // Test 1: Hit label badge of Constraint 0
        let hit_label = pick_sketch_dimension_2d(&sketch, DVec2::new(25.0, -15.5), 2.0);
        assert_eq!(hit_label, Some(0));

        // Test 2: Hit witness line of Constraint 0 (at x=0, y=-10)
        let hit_witness = pick_sketch_dimension_2d(&sketch, DVec2::new(0.0, -10.0), 1.0);
        assert_eq!(hit_witness, Some(0));

        // Test 3: Hit label of LineLineDistance (at 35.0, 15.0)
        let hit_ll = pick_sketch_dimension_2d(&sketch, DVec2::new(35.0, 15.2), 1.5);
        assert_eq!(hit_ll, Some(1));

        // Test 4: Hit Angle arc of Constraint 2 (r_arc = (15^2 + 15^2)^0.5 ≈ 21.21; arc passes through (21.21, 0) to (0, 21.21))
        // Point at 45 deg on arc is (15.0, 15.0)
        let hit_angle = pick_sketch_dimension_2d(&sketch, DVec2::new(15.0, 15.0), 2.0);
        assert_eq!(hit_angle, Some(2));

        // Test 5: Far away misses all dimensions
        let hit_none = pick_sketch_dimension_2d(&sketch, DVec2::new(150.0, 150.0), 2.0);
        assert_eq!(hit_none, None);
    }

    #[test]
    fn test_pick_assembly_instance() {
        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [-10.0, -10.0, 0.0],
                [10.0, -10.0, 0.0],
                [10.0, 10.0, 0.0],
                [-10.0, 10.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            bounds: Some(Aabb3 {
                min: Vec3::new(-10.0, -10.0, -0.1),
                max: Vec3::new(10.0, 10.0, 0.1),
            }),
            ..Default::default()
        };

        let part = PartBody {
            part_id: 1,
            name: "PartA".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: Vec::new(),
            info: Default::default(),
        };

        // Instance 1 at (50, 0, 0)
        let inst1 = AssemblyInstance {
            instance_id: 1001,
            name: "Inst1".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [50.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };

        // Instance 2 at (-50, 0, 0)
        let inst2 = AssemblyInstance {
            instance_id: 1002,
            name: "Inst2".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [-50.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };

        let instances = vec![(inst1, &part), (inst2, &part)];

        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 200.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // Project world position (50, 0, 0) to screen
        let (screen_inst1, _) = cam
            .project_world_to_screen(DVec3::new(50.0, 0.0, 0.0), vp)
            .expect("should project");

        let hit = pick_assembly_instance(&instances, &cam, screen_inst1, vp);
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().0, 1001);

        // Project (-50, 0, 0)
        let (screen_inst2, _) = cam
            .project_world_to_screen(DVec3::new(-50.0, 0.0, 0.0), vp)
            .expect("should project");
        let hit2 = pick_assembly_instance(&instances, &cam, screen_inst2, vp);
        assert!(hit2.is_some());
        assert_eq!(hit2.unwrap().0, 1002);

        // Pick at origin (0, 0, 0) where no instance lives
        let (screen_origin, _) = cam
            .project_world_to_screen(DVec3::ZERO, vp)
            .expect("should project");
        assert_eq!(pick_assembly_instance(&instances, &cam, screen_origin, vp), None);
    }

    #[test]
    fn test_pick_gizmo_axis() {
        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 150.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        let origin_mm = [0.0, 0.0, 0.0];
        let arrow_len_mm = 30.0_f32;

        // X arrow endpoint is at (30.0, 0.0, 0.0)
        let (screen_x, _) = cam
            .project_world_to_screen(DVec3::new(20.0, 0.0, 0.0), vp)
            .expect("should project");
        let hit_x = pick_gizmo_axis(origin_mm, arrow_len_mm, &cam, screen_x, vp, 10.0);
        assert_eq!(hit_x, Some(0));

        // Y arrow endpoint is at (0.0, 30.0, 0.0)
        let (screen_y, _) = cam
            .project_world_to_screen(DVec3::new(0.0, 20.0, 0.0), vp)
            .expect("should project");
        let hit_y = pick_gizmo_axis(origin_mm, arrow_len_mm, &cam, screen_y, vp, 10.0);
        assert_eq!(hit_y, Some(1));

        // Test Rotation Arcs 3, 4, 5 with isometric camera
        let mut iso_cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 150.0,
            ..Default::default()
        };
        iso_cam.set_isometric();
        let r_arc = arrow_len_mm as f64 * 0.68;
        let th = std::f64::consts::FRAC_PI_4; // 45 deg mid-arc

        // Arc 3 (Rotate around X, YZ plane from +Y to +Z)
        let p_arc3 = DVec3::new(0.0, r_arc * th.cos(), r_arc * th.sin());
        let (s_arc3, _) = iso_cam.project_world_to_screen(p_arc3, vp).unwrap();
        let hit_arc3 = pick_gizmo_axis(origin_mm, arrow_len_mm, &iso_cam, s_arc3, vp, 10.0);
        assert_eq!(hit_arc3, Some(3));

        // Arc 4 (Rotate around Y, XZ plane from +X to +Z)
        let p_arc4 = DVec3::new(r_arc * th.cos(), 0.0, r_arc * th.sin());
        let (s_arc4, _) = iso_cam.project_world_to_screen(p_arc4, vp).unwrap();
        let hit_arc4 = pick_gizmo_axis(origin_mm, arrow_len_mm, &iso_cam, s_arc4, vp, 10.0);
        assert_eq!(hit_arc4, Some(4));

        // Arc 5 (Rotate around Z, XY plane from +X to +Y)
        let p_arc5 = DVec3::new(r_arc * th.cos(), r_arc * th.sin(), 0.0);
        let (s_arc5, _) = iso_cam.project_world_to_screen(p_arc5, vp).unwrap();
        let hit_arc5 = pick_gizmo_axis(origin_mm, arrow_len_mm, &iso_cam, s_arc5, vp, 10.0);
        assert_eq!(hit_arc5, Some(5));

        // Far away cursor
        let hit_miss = pick_gizmo_axis(origin_mm, arrow_len_mm, &cam, Vec2::new(10.0, 10.0), vp, 5.0);
        assert_eq!(hit_miss, None);
    }

    #[test]
    fn test_pick_brep_vertex() {
        let edge = inventia_protocol::EdgePolyline {
            edge_id: 10,
            part_id: 1,
            local_edge_index: 0,
            points_mm: vec![[0.0, 0.0, 0.0], [50.0, 0.0, 0.0]],
        };
        let cyl_face = inventia_protocol::FaceDescriptor {
            face_id: 20,
            kind: FaceSurfaceKind::Cylinder {
                axis_origin: DVec3::new(25.0, 25.0, 0.0),
                axis_dir: DVec3::Z,
                radius_mm: 5.0,
            },
            area_mm2: 100.0,
        };
        let mesh = BRepSceneMesh {
            edges: vec![edge],
            faces: vec![cyl_face],
            ..Default::default()
        };
        let part = PartBody {
            part_id: 1,
            name: "PartV".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: Vec::new(),
            info: Default::default(),
        };

        let mut sketch = SketchData::new(5, "Sk".to_string(), inventia_protocol::SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(10.0, 20.0)];

        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 200.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // 1. Pick edge start (0, 0, 0)
        let (s0, _) = cam.project_world_to_screen(DVec3::new(0.0, 0.0, 0.0), vp).unwrap();
        let hit0 = pick_brep_vertex(std::slice::from_ref(&part), &[&sketch], &cam, s0, vp, 12.0);
        assert_eq!(hit0, Some([0.0, 0.0, 0.0]));

        // 2. Pick edge end (50, 0, 0)
        let (s1, _) = cam.project_world_to_screen(DVec3::new(50.0, 0.0, 0.0), vp).unwrap();
        let hit1 = pick_brep_vertex(std::slice::from_ref(&part), &[&sketch], &cam, s1, vp, 12.0);
        assert_eq!(hit1, Some([50.0, 0.0, 0.0]));

        // 3. Pick cylinder center (25, 25, 0)
        let (scyl, _) = cam.project_world_to_screen(DVec3::new(25.0, 25.0, 0.0), vp).unwrap();
        let hit_cyl = pick_brep_vertex(std::slice::from_ref(&part), &[&sketch], &cam, scyl, vp, 12.0);
        assert_eq!(hit_cyl, Some([25.0, 25.0, 0.0]));

        // 4. Pick sketch point (10, 20, 0)
        let (ssk, _) = cam.project_world_to_screen(DVec3::new(10.0, 20.0, 0.0), vp).unwrap();
        let hit_sk = pick_brep_vertex(std::slice::from_ref(&part), &[&sketch], &cam, ssk, vp, 12.0);
        assert_eq!(hit_sk, Some([10.0, 20.0, 0.0]));

        // 5. Far miss
        let hit_miss = pick_brep_vertex(&[part], &[&sketch], &cam, Vec2::new(10.0, 10.0), vp, 5.0);
        assert_eq!(hit_miss, None);
    }

    #[test]
    fn test_pick_implicit_or_explicit_mate_reference() {
        let explicit_mc = inventia_protocol::MateReferenceDef {
            id: 1,
            name: "MC1".to_string(),
            part_id: 1,
            frame: MateFrame::new([10.0, 20.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            anchor: None,
            visible: true,
            offset_mm: [0.0; 3],
            rotation_deg: [0.0; 3],
            flip_z: false,
        };

        // Closed circular loop for implicit circular center
        let mut circle_pts = Vec::new();
        for i in 0..16 {
            let angle = (i as f64) * std::f64::consts::TAU / 16.0;
            circle_pts.push([
                (30.0 + 5.0 * angle.cos()) as f32,
                (40.0 + 5.0 * angle.sin()) as f32,
                0.0,
            ]);
        }
        circle_pts.push(circle_pts[0]); // closed

        let edge_circle = inventia_protocol::EdgePolyline {
            edge_id: 2,
            part_id: 1,
            local_edge_index: 0,
            points_mm: circle_pts,
        };

        let part = PartBody {
            info: Default::default(),
            part_id: 1,
            name: "PartMC".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: BRepSceneMesh {
                edges: vec![edge_circle],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![explicit_mc],
        };

        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 200.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // 1. In Part Studio: pick explicit MC at (10, 20, 0)
        let (s_mc, _) = cam.project_world_to_screen(DVec3::new(10.0, 20.0, 0.0), vp).unwrap();
        let hit_mc = pick_implicit_or_explicit_mate_reference(std::slice::from_ref(&part), &[], &cam, s_mc, vp, 12.0);
        assert!(hit_mc.is_some());
        let (owner, frame) = hit_mc.unwrap();
        assert_eq!(owner, 1);
        assert_eq!(frame.origin_local_mm, [10.0, 20.0, 0.0]);

        // 2. In Part Studio: pick implicit circle center at (30, 40, 0)
        let (s_circ, _) = cam.project_world_to_screen(DVec3::new(30.0, 40.0, 0.0), vp).unwrap();
        let hit_circ = pick_implicit_or_explicit_mate_reference(std::slice::from_ref(&part), &[], &cam, s_circ, vp, 12.0);
        assert!(hit_circ.is_some());
        let (owner_c, frame_c) = hit_circ.unwrap();
        assert_eq!(owner_c, 1);
        assert!((frame_c.origin_local_mm[0] - 30.0).abs() < 1e-3);
        assert!((frame_c.origin_local_mm[1] - 40.0).abs() < 1e-3);

        // 3. In Assembly: instance translated by (100, 0, 0)
        let inst = AssemblyInstance {
            instance_id: 2001,
            name: "Inst1".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [100.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        let instances = vec![(inst, &part)];
        let (s_inst_mc, _) = cam.project_world_to_screen(DVec3::new(110.0, 20.0, 0.0), vp).unwrap();
        let hit_inst = pick_implicit_or_explicit_mate_reference(std::slice::from_ref(&part), &instances, &cam, s_inst_mc, vp, 12.0);
        assert!(hit_inst.is_some());
        let (owner_inst, frame_inst) = hit_inst.unwrap();
        assert_eq!(owner_inst, 2001);
        // Local coordinates should be preserved as [10.0, 20.0, 0.0]
        assert_eq!(frame_inst.origin_local_mm, [10.0, 20.0, 0.0]);
    }

    #[test]
    fn test_pick_sketch_dimension_circle_variants() {
        let mut sketch = SketchData::new(99, "SkDim".to_string(), inventia_protocol::SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![
            DVec2::new(0.0, 0.0),   // 0: center circle 1
            DVec2::new(50.0, 0.0),  // 1: line start
            DVec2::new(50.0, 30.0), // 2: line end
            DVec2::new(80.0, 0.0),  // 3: center circle 2
            DVec2::new(20.0, 40.0), // 4: point
        ];
        sketch.curves = vec![
            SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 },
            SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
            SketchCurve::Circle { id: 3, center_idx: 3, radius_mm: 5.0 },
        ];

        // Constraint 0: CircleLineDistance (circle 1 to line 2, OD anchor 2)
        sketch.constraints.push(SketchConstraint::Dimension {
            id: 101,
            kind: DimensionKind::CircleLineDistance { circle_id: 1, line_id: 2, circle_anchor: 2 },
            value_mm: 40.0,
            label_pos_uv: DVec2::new(30.0, 15.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        // Constraint 1: CirclePointDistance (circle 1 to point 4, anchor 1)
        sketch.constraints.push(SketchConstraint::Dimension {
            id: 102,
            kind: DimensionKind::CirclePointDistance { circle_id: 1, pt_idx: 4, circle_anchor: 1 },
            value_mm: 35.0,
            label_pos_uv: DVec2::new(15.0, 25.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        // Constraint 2: CircleCircleDistance (circle 1 to circle 3, anchor 0, 0)
        sketch.constraints.push(SketchConstraint::Dimension {
            id: 103,
            kind: DimensionKind::CircleCircleDistance { circle_a: 1, circle_b: 3, anchor_a: 0, anchor_b: 0 },
            value_mm: 80.0,
            label_pos_uv: DVec2::new(40.0, -10.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        // Pick near each dimension's label
        let hit0 = pick_sketch_dimension_2d(&sketch, DVec2::new(30.0, 15.0), 3.0);
        assert_eq!(hit0, Some(0));

        let hit1 = pick_sketch_dimension_2d(&sketch, DVec2::new(15.0, 25.0), 3.0);
        assert_eq!(hit1, Some(1));

        let hit2 = pick_sketch_dimension_2d(&sketch, DVec2::new(40.0, -10.0), 3.0);
        assert_eq!(hit2, Some(2));
    }

    #[test]
    fn test_pick_gizmo_axis_center_pivot() {
        let origin_mm = [20.0, -10.0, 50.0];
        let arrow_len_mm = 30.0;
        let mut cam = OrbitCamera {
            target: Vec3::new(20.0, -10.0, 50.0),
            distance_mm: 150.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(20.0, -10.0, 50.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);
        let (s_orig, _) = cam.project_world_to_screen(DVec3::new(20.0, -10.0, 50.0), vp).unwrap();

        // Exact origin click must pick Axis 6 (triad pivot origin handle)
        let hit_pivot = pick_gizmo_axis(origin_mm, arrow_len_mm, &cam, s_orig, vp, 10.0);
        assert_eq!(hit_pivot, Some(6));

        // Click slightly offset within 1.1 * pixel_tol
        let hit_pivot_offset = pick_gizmo_axis(origin_mm, arrow_len_mm, &cam, s_orig + Vec2::new(5.0, 5.0), vp, 10.0);
        assert_eq!(hit_pivot_offset, Some(6));
    }

    #[test]
    fn test_pick_brep_face_from_parts_and_assembly() {
        // Construct a planar quad face at z = 10
        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [-10.0, -10.0, 10.0],
                [10.0, -10.0, 10.0],
                [10.0, 10.0, 10.0],
                [-10.0, 10.0, 10.0],
            ],
            normals: vec![
                [0.0, 0.0, 1.0],
                [0.0, 0.0, 1.0],
                [0.0, 0.0, 1.0],
                [0.0, 0.0, 1.0],
            ],
            vertex_face_ids: vec![1, 1, 1, 1],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::new(0.0, 0.0, 10.0), normal: DVec3::Z },
                area_mm2: 400.0,
            }],
            edges: vec![],
            bounds: None,
            ..Default::default()
        };

        let part = PartBody {
            part_id: 10,
            name: "Plate".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
            info: Default::default(),
        };

        // 1. Raycast against parts
        let ro = Vec3::new(2.0, 3.0, 50.0);
        let rd = Vec3::new(0.0, 0.0, -1.0);
        let hit = pick_brep_face_from_parts(std::slice::from_ref(&part), ro, rd);
        assert!(hit.is_some());
        let (p_id, f_id, t_hit, hit_pos) = hit.unwrap();
        assert_eq!(p_id, 10);
        assert_eq!(f_id, 1);
        assert!((t_hit - 40.0).abs() < 1e-3);
        assert!((hit_pos - Vec3::new(2.0, 3.0, 10.0)).length() < 1e-3);

        // 2. Raycast against assembly instance translated by (50, 0, 0)
        let inst = AssemblyInstance {
            instance_id: 501,
            name: "PlateInst".to_string(),
            source_tab_id: 1,
            source_part_id: 10,
            translation_mm: [50.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        let ro_inst = Vec3::new(52.0, 3.0, 50.0);
        let hit_inst = pick_assembly_face(&[(inst, &part)], ro_inst, rd);
        assert!(hit_inst.is_some());
        let (inst_id, src_part, f_id2, t_inst, pos_inst) = hit_inst.unwrap();
        assert_eq!(inst_id, 501);
        assert_eq!(src_part, 10);
        assert_eq!(f_id2, 1);
        assert!((t_inst - 40.0).abs() < 1e-3);
        assert!((pos_inst - Vec3::new(52.0, 3.0, 10.0)).length() < 1e-3);
    }

    #[test]
    fn test_collect_hover_mate_references_planar_and_cylinder() {
        // Planar rectangular face with hole
        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [-20.0, -10.0, 0.0],
                [20.0, -10.0, 0.0],
                [20.0, 10.0, 0.0],
                [-20.0, 10.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1, 1, 1, 1],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::ZERO, normal: DVec3::Z },
                area_mm2: 800.0,
            }],
            edges: vec![
                EdgePolyline {
                    edge_id: 11,
                    part_id: 1,
                    local_edge_index: 0,
                    points_mm: vec![[-20.0, -10.0, 0.0], [20.0, -10.0, 0.0]],
                },
            ],
            bounds: None,
            ..Default::default()
        };

        let mcs = collect_hover_mate_references_for_entity(&mesh, HoverEntity::Face(1));
        // Must contain at least 9 mate references: centroid (1) + 4 corners + 4 mids
        assert!(mcs.len() >= 9, "Expected at least 9 mate references on planar face, got {}", mcs.len());
        for mc in &mcs {
            // Outward normal must be +Z
            assert!((mc.z_axis_local[2] - 1.0).abs() < 1e-3);
        }

        // Cylindrical face
        let cyl_mesh = BRepSceneMesh {
            positions_mm: vec![
                [5.0, 0.0, 0.0],
                [0.0, 5.0, 0.0],
                [-5.0, 0.0, 0.0],
                [0.0, -5.0, 0.0],
                [5.0, 0.0, 30.0],
                [0.0, 5.0, 30.0],
                [-5.0, 0.0, 30.0],
                [0.0, -5.0, 30.0],
            ],
            normals: vec![[1.0, 0.0, 0.0]; 8],
            vertex_face_ids: vec![2; 8],
            indices: vec![],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 2,
                kind: FaceSurfaceKind::Cylinder {
                    axis_origin: DVec3::ZERO,
                    axis_dir: DVec3::Z,
                    radius_mm: 5.0,
                },
                area_mm2: 942.0,
            }],
            edges: vec![],
            bounds: None,
            ..Default::default()
        };

        let cyl_mcs = collect_hover_mate_references_for_entity(&cyl_mesh, HoverEntity::Face(2));
        assert_eq!(cyl_mcs.len(), 3, "Expected 3 mate references along cylinder axis");
        // Bottom (z=0), Mid (z=15), Top (z=30)
        assert!((cyl_mcs[0].origin_local_mm[2] - 0.0).abs() < 1e-3);
        assert!((cyl_mcs[1].origin_local_mm[2] - 15.0).abs() < 1e-3);
        assert!((cyl_mcs[2].origin_local_mm[2] - 30.0).abs() < 1e-3);
    }

    #[test]
    fn test_pick_mate_reference_with_candidates_locked_face() {
        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [0.0, 0.0, 0.0],
                [20.0, 0.0, 0.0],
                [20.0, 20.0, 0.0],
                [0.0, 20.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1, 1, 1, 1],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::ZERO, normal: DVec3::Z },
                area_mm2: 400.0,
            }],
            edges: vec![],
            bounds: None,
            ..Default::default()
        };

        let part = PartBody {
            part_id: 1,
            name: "Plate".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
            info: Default::default(),
        };

        let mut cam = OrbitCamera {
            target: Vec3::new(10.0, 10.0, 0.0),
            distance_mm: 100.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(10.0, 10.0, 0.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // Lock face 1 on part 1
        let (s_center, _) = cam.project_world_to_screen(DVec3::new(10.0, 10.0, 0.0), vp).unwrap();
        let (hit, cands, active_f) = pick_mate_reference_with_candidates(
            &[part],
            &[],
            &cam,
            s_center,
            vp,
            10.0,
            Some((1, 1)),
        );

        assert_eq!(active_f, Some((1, 1)));
        assert!(cands.len() >= 9);
        assert!(hit.is_some());
        let (owner, frame) = hit.unwrap();
        assert_eq!(owner, 1);
        assert!((frame.origin_local_mm[0] - 10.0).abs() < 1e-2);
        assert!((frame.origin_local_mm[1] - 10.0).abs() < 1e-2);
    }

    #[test]
    fn test_pick_assembly_edge_and_vertex() {
        let edge = inventia_protocol::EdgePolyline {
            edge_id: 10,
            part_id: 1,
            local_edge_index: 0,
            points_mm: vec![[0.0, 0.0, 0.0], [20.0, 0.0, 0.0]],
        };
        let part = PartBody {
            info: Default::default(),
            part_id: 1,
            name: "PartAssy".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: BRepSceneMesh {
                edges: vec![edge],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
        };

        let inst = AssemblyInstance {
            instance_id: 777,
            name: "Inst777".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [50.0, 10.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };

        let mut cam = OrbitCamera {
            target: Vec3::new(60.0, 10.0, 0.0),
            distance_mm: 150.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(60.0, 10.0, 0.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // 1. Pick edge midpoint in world: (60, 10, 0)
        let (s_mid, _) = cam.project_world_to_screen(DVec3::new(60.0, 10.0, 0.0), vp).unwrap();
        let hit_edge = pick_assembly_edge(&[(inst.clone(), &part)], &cam, s_mid, vp, 10.0);
        assert!(hit_edge.is_some());
        let (inst_id, edge_ref) = hit_edge.unwrap();
        assert_eq!(inst_id, 777);
        assert_eq!(edge_ref.edge_id, 10);
        assert!((edge_ref.midpoint_mm[0] - 60.0).abs() < 1e-3);
        assert!((edge_ref.midpoint_mm[1] - 10.0).abs() < 1e-3);

        // 2. Pick vertex at start in world: (50, 10, 0)
        let (s_v0, _) = cam.project_world_to_screen(DVec3::new(50.0, 10.0, 0.0), vp).unwrap();
        let hit_vert = pick_assembly_vertex(&[(inst, &part)], &cam, s_v0, vp, 10.0);
        assert!(hit_vert.is_some());
        let (inst_id_v, pt_v) = hit_vert.unwrap();
        assert_eq!(inst_id_v, 777);
        assert!((pt_v[0] - 50.0).abs() < 1e-3);
        assert!((pt_v[1] - 10.0).abs() < 1e-3);
    }

    #[test]
    fn test_pick_sketch_curve_3d() {
        let mut sketch = SketchData::new(88, "Sk3D".to_string(), SketchPlaneRef::Datum(DatumPlane::Top));
        sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(30.0, 0.0)];
        sketch.curves = vec![SketchCurve::Line { id: 5, start_idx: 0, end_idx: 1 }];
        sketch.visible = true;

        let frame = sketch.plane.frame();
        let mut cam = OrbitCamera {
            target: Vec3::new(15.0, 0.0, 0.0),
            distance_mm: 120.0,
            ..Default::default()
        };
        cam.view_normal_to(frame);
        let vp = Vec2::new(800.0, 600.0);

        let (s_cur, _) = cam.project_world_to_screen(DVec3::new(15.0, 0.0, 0.0), vp).unwrap();
        let hit = pick_sketch_curve_3d(&[(frame, &sketch)], &cam, s_cur, vp, 10.0);
        assert!(hit.is_some());
        let (feat_id, cv_id, p0, p1) = hit.unwrap();
        assert_eq!(feat_id, 88);
        assert_eq!(cv_id, 5);
        assert!((p0.x - 0.0).abs() < 1e-3);
        assert!((p1.x - 30.0).abs() < 1e-3);

        // Far miss
        let hit_miss = pick_sketch_curve_3d(&[(frame, &sketch)], &cam, Vec2::new(10.0, 10.0), vp, 5.0);
        assert!(hit_miss.is_none());
    }

    #[test]
    fn test_fit_circle_3d_and_circular_edge_mate_reference() {
        let segs = 16;
        let mut pts = Vec::new();
        for i in 0..=segs {
            let th = (i as f64) * std::f64::consts::TAU / (segs as f64);
            pts.push([
                (10.0 + 15.0 * th.cos()) as f32,
                (20.0 + 15.0 * th.sin()) as f32,
                5.0,
            ]);
        }

        let fit = fit_circle_3d_from_polyline(&pts);
        assert!(fit.is_some(), "fit_circle_3d_from_polyline should fit 16-point circle");
        let (center, norm, radius) = fit.unwrap();
        assert!((center.x - 10.0).abs() < 1e-2);
        assert!((center.y - 20.0).abs() < 1e-2);
        assert!((center.z - 5.0).abs() < 1e-2);
        assert!((radius - 15.0).abs() < 1e-2);
        assert!((norm.z.abs() - 1.0).abs() < 1e-2);

        let edge = EdgePolyline {
            edge_id: 42,
            part_id: 1,
            local_edge_index: 0,
            points_mm: pts.clone(),
        };
        let part = PartBody {
            info: Default::default(),
            part_id: 1,
            name: "CylinderRing".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: BRepSceneMesh {
                edges: vec![edge],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
        };

        let mut cam = OrbitCamera {
            target: Vec3::new(10.0, 20.0, 5.0),
            distance_mm: 100.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(10.0, 20.0, 5.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // Hover near circular edge at (25, 20, 5) (which is on the rim at th=0)
        let (s_rim, _) = cam.project_world_to_screen(DVec3::new(25.0, 20.0, 5.0), vp).unwrap();
        let (hit, cands, _) = pick_mate_reference_with_candidates(
            &[part],
            &[],
            &cam,
            s_rim,
            vp,
            10.0,
            None,
        );

        assert!(hit.is_some(), "Hovering circular edge must auto-select mate reference");
        let (owner, frame) = hit.unwrap();
        assert_eq!(owner, 1);
        // Center connector origin must be at (10, 20, 5)
        assert!((frame.origin_local_mm[0] - 10.0).abs() < 1e-2, "Auto-selected connector must be the center of the circle");
        assert!((frame.origin_local_mm[1] - 20.0).abs() < 1e-2);
        assert!((frame.origin_local_mm[2] - 5.0).abs() < 1e-2);
        // All candidates must still be returned
        assert!(!cands.is_empty());
    }

    #[test]
    fn test_pick_brep_edge_point_ray_occlusion() {
        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 200.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));

        // Solid face at z = 5 blocking z = -10
        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [-20.0, -20.0, 5.0],
                [20.0, -20.0, 5.0],
                [20.0, 20.0, 5.0],
                [-20.0, 20.0, 5.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::new(0.0, 0.0, 5.0), normal: DVec3::Z },
                area_mm2: 1600.0,
            }],
            edges: vec![
                EdgePolyline {
                    edge_id: 20,
                    part_id: 1,
                    local_edge_index: 0,
                    points_mm: vec![[-15.0, 0.0, -10.0], [15.0, 0.0, -10.0]],
                },
            ],
            bounds: Some(Aabb3 {
                min: Vec3::new(-20.0, -20.0, -10.0),
                max: Vec3::new(20.0, 20.0, 10.0),
            }),
            ..Default::default()
        };

        let part = PartBody {
            part_id: 1,
            name: "OccludedTestPart".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: Vec::new(),
            info: Default::default(),
        };

        let vp = Vec2::new(800.0, 600.0);
        let cursor_front = Vec2::new(400.0, 300.0);

        // Edge 20 is occluded behind z = 5 face, so it must NOT be picked
        let hit = pick_brep_edge(&[part], &cam, cursor_front, vp, 10.0);
        assert!(hit.is_none(), "Occluded edge behind solid face must return None");
    }

    #[test]
    fn test_pick_assembly_edge_and_vertex_occlusion() {
        let mut cam = OrbitCamera {
            target: Vec3::ZERO,
            distance_mm: 200.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // Part 1: Front blocking plate at z = 5
        let front_mesh = BRepSceneMesh {
            positions_mm: vec![
                [-20.0, -20.0, 5.0],
                [20.0, -20.0, 5.0],
                [20.0, 20.0, 5.0],
                [-20.0, 20.0, 5.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::new(0.0, 0.0, 5.0), normal: DVec3::Z },
                area_mm2: 1600.0,
            }],
            edges: vec![],
            bounds: None,
            ..Default::default()
        };
        let front_part = PartBody {
            part_id: 1,
            name: "FrontPart".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: (front_mesh).into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: Vec::new(),
            info: Default::default(),
        };

        // Part 2: Back part with edge and vertex at z = -10
        let back_mesh = BRepSceneMesh {
            positions_mm: vec![],
            normals: vec![],
            vertex_face_ids: vec![],
            indices: vec![],
            faces: vec![],
            edges: vec![
                EdgePolyline {
                    edge_id: 99,
                    part_id: 2,
                    local_edge_index: 0,
                    points_mm: vec![[-10.0, 0.0, -10.0], [10.0, 0.0, -10.0]],
                },
            ],
            bounds: None,
            ..Default::default()
        };
        let back_part = PartBody {
            part_id: 2,
            name: "BackPart".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: (back_mesh).into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: Vec::new(),
            info: Default::default(),
        };

        let inst_front = AssemblyInstance {
            instance_id: 101,
            name: "InstFront".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [0.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };

        let inst_back = AssemblyInstance {
            instance_id: 102,
            name: "InstBack".to_string(),
            source_tab_id: 1,
            source_part_id: 2,
            translation_mm: [0.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };

        let instances = [(inst_front, &front_part), (inst_back, &back_part)];
        let cursor_center = Vec2::new(400.0, 300.0);

        // Edge on back part is occluded behind front part
        let edge_hit = pick_assembly_edge(&instances, &cam, cursor_center, vp, 15.0);
        assert!(edge_hit.is_none(), "Assembly edge behind front part face must be occluded");

        // Vertex on back part is occluded behind front part
        let vert_hit = pick_assembly_vertex(&instances, &cam, cursor_center, vp, 15.0);
        assert!(vert_hit.is_none(), "Assembly vertex behind front part face must be occluded");
    }

    #[test]
    fn test_pick_mate_reference_assembly_with_empty_parts() {
        let segs = 16;
        let mut pts = Vec::new();
        for i in 0..=segs {
            let th = (i as f64) * std::f64::consts::TAU / (segs as f64);
            pts.push([
                (10.0 + 15.0 * th.cos()) as f32,
                (20.0 + 15.0 * th.sin()) as f32,
                0.0,
            ]);
        }

        let edge = EdgePolyline {
            edge_id: 42,
            part_id: 1,
            local_edge_index: 0,
            points_mm: pts,
        };
        let part = PartBody {
            info: Default::default(),
            part_id: 1,
            name: "AssyPart".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: BRepSceneMesh {
                edges: vec![edge],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
        };

        let inst = AssemblyInstance {
            instance_id: 901,
            name: "Inst901".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [50.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };

        let instances = vec![(inst, &part)];
        let mut cam = OrbitCamera {
            target: Vec3::new(60.0, 20.0, 0.0),
            distance_mm: 100.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(60.0, 20.0, 0.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // In assembly tab, ui_state.snapshot.parts is EMPTY!
        // We pass empty parts: &[]
        let (s_rim, _) = cam.project_world_to_screen(DVec3::new(75.0, 20.0, 0.0), vp).unwrap();
        let (hit, cands, _) = pick_mate_reference_with_candidates(
            &[],
            &instances,
            &cam,
            s_rim,
            vp,
            12.0,
            None,
        );

        assert!(hit.is_some(), "Hovering assembly circular edge with empty parts must auto-select center MC");
        let (owner, frame) = hit.unwrap();
        assert_eq!(owner, 901);
        // Center in part local coordinates is (10, 20, 0)
        assert!((frame.origin_local_mm[0] - 10.0).abs() < 1e-2);
        assert!((frame.origin_local_mm[1] - 20.0).abs() < 1e-2);
        assert!(!cands.is_empty());
    }

    #[test]
    fn test_pick_mate_reference_circular_edge_with_face_behind() {
        // A circular rim on top of a solid face
        let segs = 16;
        let mut pts = Vec::new();
        for i in 0..=segs {
            let th = (i as f64) * std::f64::consts::TAU / (segs as f64);
            pts.push([
                (20.0 + 8.0 * th.cos()) as f32,
                (20.0 + 8.0 * th.sin()) as f32,
                0.0,
            ]);
        }

        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [0.0, 0.0, 0.0],
                [50.0, 0.0, 0.0],
                [50.0, 50.0, 0.0],
                [0.0, 50.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::ZERO, normal: DVec3::Z },
                area_mm2: 2500.0,
            }],
            edges: vec![
                EdgePolyline {
                    edge_id: 33,
                    part_id: 1,
                    local_edge_index: 0,
                    points_mm: pts,
                },
            ],
            bounds: None,
            ..Default::default()
        };

        let part = PartBody {
            part_id: 1,
            name: "PlateWithHole".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
            info: Default::default(),
        };

        let mut cam = OrbitCamera {
            target: Vec3::new(20.0, 20.0, 0.0),
            distance_mm: 100.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(20.0, 20.0, 0.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // Hover directly on the rim at (28, 20, 0) - closest_face is Some(Face 1) because face is directly behind/under it!
        let (s_rim, _) = cam.project_world_to_screen(DVec3::new(28.0, 20.0, 0.0), vp).unwrap();
        let (hit, _, active_face) = pick_mate_reference_with_candidates(
            &[part],
            &[],
            &cam,
            s_rim,
            vp,
            10.0,
            None,
        );

        assert!(hit.is_some(), "Hovering circular rim with solid face behind must select circular center");
        assert_eq!(active_face, Some((1, 1)));
        let (owner, frame) = hit.unwrap();
        assert_eq!(owner, 1);
        assert!((frame.origin_local_mm[0] - 20.0).abs() < 1e-2);
        assert!((frame.origin_local_mm[1] - 20.0).abs() < 1e-2);
    }

    #[test]
    fn test_pick_mate_reference_face_corner_overrides_circular_center() {
        // Plate with face and a circular hole at (25, 25)
        let segs = 16;
        let mut pts = Vec::new();
        for i in 0..=segs {
            let th = (i as f64) * std::f64::consts::TAU / (segs as f64);
            pts.push([
                (25.0 + 8.0 * th.cos()) as f32,
                (25.0 + 8.0 * th.sin()) as f32,
                0.0,
            ]);
        }

        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [0.0, 0.0, 0.0],
                [50.0, 0.0, 0.0],
                [50.0, 50.0, 0.0],
                [0.0, 50.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::ZERO, normal: DVec3::Z },
                area_mm2: 2500.0,
            }],
            edges: vec![
                EdgePolyline {
                    edge_id: 33,
                    part_id: 1,
                    local_edge_index: 0,
                    points_mm: pts,
                },
            ],
            bounds: None,
            ..Default::default()
        };

        let part = PartBody {
            part_id: 1,
            name: "PlateWithHole".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
            info: Default::default(),
        };

        let mut cam = OrbitCamera {
            target: Vec3::new(25.0, 25.0, 0.0),
            distance_mm: 100.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(25.0, 25.0, 0.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // Hover slightly inside the corner candidate at (50, 50, 0)
        let (s_corner, _) = cam.project_world_to_screen(DVec3::new(49.0, 49.0, 0.0), vp).unwrap();
        let (hit, _, _) = pick_mate_reference_with_candidates(
            &[part],
            &[],
            &cam,
            s_corner,
            vp,
            10.0,
            None,
        );

        assert!(hit.is_some());
        let (_, frame) = hit.unwrap();
        // Corner candidate at (50, 50, 0) must win because cursor is directly over it (< 14 px)
        assert!((frame.origin_local_mm[0] - 50.0).abs() < 1e-2);
        assert!((frame.origin_local_mm[1] - 50.0).abs() < 1e-2);
    }

    #[test]
    fn test_pick_mate_reference_outside_face_candidate_picked() {
        // Planar face with corner at (20, 20, 0)
        let mesh = BRepSceneMesh {
            positions_mm: vec![
                [0.0, 0.0, 0.0],
                [20.0, 0.0, 0.0],
                [20.0, 20.0, 0.0],
                [0.0, 20.0, 0.0],
            ],
            normals: vec![[0.0, 0.0, 1.0]; 4],
            vertex_face_ids: vec![1; 4],
            indices: vec![0, 1, 2, 0, 2, 3],
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::ZERO, normal: DVec3::Z },
                area_mm2: 400.0,
            }],
            edges: vec![
                EdgePolyline {
                    edge_id: 1,
                    part_id: 1,
                    local_edge_index: 0,
                    points_mm: vec![[0.0, 20.0, 0.0], [20.0, 20.0, 0.0]],
                },
                EdgePolyline {
                    edge_id: 2,
                    part_id: 1,
                    local_edge_index: 1,
                    points_mm: vec![[20.0, 0.0, 0.0], [20.0, 20.0, 0.0]],
                },
            ],
            bounds: None,
            ..Default::default()
        };

        let part = PartBody {
            part_id: 1,
            name: "Plate".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
            info: Default::default(),
        };

        let mut cam = OrbitCamera {
            target: Vec3::new(10.0, 10.0, 0.0),
            distance_mm: 100.0,
            ..Default::default()
        };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(10.0, 10.0, 0.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);

        // Project corner (20, 20, 0) to screen and offset by 4 pixels outside the face
        let (s_corner, _) = cam.project_world_to_screen(DVec3::new(20.0, 20.0, 0.0), vp).unwrap();
        let s_outside = s_corner + Vec2::new(4.0, 4.0);

        let (hit, _, active_face) = pick_mate_reference_with_candidates(
            &[part],
            &[],
            &cam,
            s_outside,
            vp,
            10.0,
            None,
        );

        assert!(hit.is_some(), "Hovering slightly outside face corner must still snap to candidate");
        assert_eq!(active_face, None, "Face is not directly under cursor, so active_face is None");
        let (_, frame) = hit.unwrap();
        assert!((frame.origin_local_mm[0] - 20.0).abs() < 1e-2);
        assert!((frame.origin_local_mm[1] - 20.0).abs() < 1e-2);
    }

    /// In an assembly the world origin is a mate target (instance 0, identity frame).
    #[test]
    fn test_assembly_origin_is_mate_target() {
        let part = PartBody {
            part_id: 1,
            name: "Far".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: BRepSceneMesh::default().into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
            info: Default::default(),
        };
        let inst = AssemblyInstance {
            instance_id: 7,
            name: "Inst7".to_string(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [60.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        let instances = vec![(inst, &part)];
        let mut cam = OrbitCamera { target: Vec3::ZERO, distance_mm: 200.0, ..Default::default() };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::ZERO, DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);
        let (s_origin, _) = cam.project_world_to_screen(DVec3::ZERO, vp).unwrap();

        let near = s_origin + Vec2::new(3.0, -2.0);
        let (hit, _, _) = pick_mate_reference_with_candidates(&[], &instances, &cam, near, vp, 14.0, None);
        assert_eq!(hit, Some((0, MateFrame::default())), "hovering the origin picks the origin mate target");

        // Far from the origin nothing is picked.
        let far = s_origin + Vec2::new(0.0, 200.0);
        let (hit, _, _) = pick_mate_reference_with_candidates(&[], &instances, &cam, far, vp, 14.0, None);
        assert_eq!(hit, None);

        // A Part Studio has no origin mate target.
        let (hit, _, _) = pick_mate_reference_with_candidates(std::slice::from_ref(&part), &[], &cam, near, vp, 14.0, None);
        assert_ne!(hit, Some((0, MateFrame::default())));
    }

    /// A circle that reaches the client as a coarse hexagon is still one circle with
    /// exactly one mate reference at its center (display sampling never changes mates).
    #[test]
    fn test_hexagon_sampled_circle_has_one_center_mate_reference() {
        let center = DVec3::new(5.0, -3.0, 2.0);
        let mut pts: Vec<[f32; 3]> = (0..6)
            .map(|i| {
                let th = i as f64 * std::f64::consts::TAU / 6.0;
                [(center.x + 10.0 * th.cos()) as f32, (center.y + 10.0 * th.sin()) as f32, center.z as f32]
            })
            .collect();
        pts.push(pts[0]);
        let edge = EdgePolyline { edge_id: 9, part_id: 1, local_edge_index: 0, points_mm: pts };
        let mesh = BRepSceneMesh { edges: vec![edge], ..Default::default() };

        let hover = collect_hover_mate_references_for_entity(&mesh, HoverEntity::Edge(9));
        assert_eq!(hover.len(), 1, "hovered hexagon circle: {hover:?}");
        assert!(DVec3::from_array(hover[0].origin_local_mm).distance(center) < 1e-3);
        assert!((DVec3::from_array(hover[0].z_axis_local).z.abs() - 1.0).abs() < 1e-6, "axis along the circle normal");

        let part = PartBody {
            part_id: 1,
            name: "Hex".to_string(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: inventia_protocol::PartMassProps::default(),
            mate_references: vec![],
            info: Default::default(),
        };
        let all = collect_part_mate_references(&part);
        assert_eq!(all.len(), 1, "part connectors of a hexagon circle: {all:?}");
        assert!(DVec3::from_array(all[0].origin_local_mm).distance(center) < 1e-3);
    }

    fn circle_pts(c: DVec3, r: f64, segs: usize, a0: f64, a1: f64) -> Vec<[f32; 3]> {
        (0..=segs)
            .map(|i| {
                let th = a0 + (a1 - a0) * i as f64 / segs as f64;
                [(c.x + r * th.cos()) as f32, (c.y + r * th.sin()) as f32, c.z as f32]
            })
            .collect()
    }

    /// Planar face mesh (+Z normal, face id 1) whose tessellation vertices are `verts`.
    fn planar_face_mesh(verts: Vec<[f32; 3]>, edges: Vec<EdgePolyline>) -> BRepSceneMesh {
        let n = verts.len();
        BRepSceneMesh {
            normals: vec![[0.0, 0.0, 1.0]; n],
            vertex_face_ids: vec![1; n],
            indices: (1..n.saturating_sub(1) as u32).flat_map(|i| [0, i, i + 1]).collect(),
            positions_mm: verts,
            faces: vec![inventia_protocol::FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Plane { origin: DVec3::ZERO, normal: DVec3::Z },
                area_mm2: 1.0,
            }],
            edges,
            bounds: None,
            ..Default::default()
        }
    }

    fn assert_only_center(mcs: &[MateFrame], center: DVec3, what: &str) {
        assert!(!mcs.is_empty(), "{what}: no connectors");
        for mc in mcs {
            let p = DVec3::from_array(mc.origin_local_mm);
            assert!(p.distance(center) < 1e-3, "{what}: extra mate candidate at {p:?} (only the center {center:?} is allowed)");
        }
    }

    /// Circles and arcs only offer their center; no bounding-box corner / midpoint or
    /// arc end / midpoint candidates land on them.
    #[test]
    fn test_no_extra_mate_candidates_on_circles_and_arcs() {
        let c = DVec3::new(4.0, -2.0, 0.0);
        let tau = std::f64::consts::TAU;

        // Disk: 32-segment rim, tessellated as a fan from a rim vertex.
        let rim = circle_pts(c, 10.0, 32, 0.0, tau);
        let disk = planar_face_mesh(
            rim[..32].to_vec(),
            vec![EdgePolyline { edge_id: 1, part_id: 1, local_edge_index: 0, points_mm: rim.clone() }],
        );
        assert_only_center(&collect_hover_mate_references_for_entity(&disk, HoverEntity::Face(1)), c, "disk");

        // Annulus: outer r = 20, inner r = 8 (tessellation vertices on both circles).
        let outer = circle_pts(c, 20.0, 48, 0.0, tau);
        let inner = circle_pts(c, 8.0, 24, 0.0, tau);
        let mut verts = outer[..48].to_vec();
        verts.extend_from_slice(&inner[..24]);
        let annulus = planar_face_mesh(
            verts,
            vec![
                EdgePolyline { edge_id: 1, part_id: 1, local_edge_index: 0, points_mm: outer },
                EdgePolyline { edge_id: 2, part_id: 1, local_edge_index: 1, points_mm: inner },
            ],
        );
        assert_only_center(&collect_hover_mate_references_for_entity(&annulus, HoverEntity::Face(1)), c, "annulus");

        // Arc edge (quarter circle): only its center.
        let arc = EdgePolyline { edge_id: 3, part_id: 1, local_edge_index: 2, points_mm: circle_pts(c, 15.0, 12, 0.0, 0.5 * std::f64::consts::PI) };
        let arc_mesh = BRepSceneMesh { edges: vec![arc], ..Default::default() };
        let arc_mcs = collect_hover_mate_references_for_entity(&arc_mesh, HoverEntity::Edge(3));
        assert_eq!(arc_mcs.len(), 1, "arc: {arc_mcs:?}");
        assert_only_center(&arc_mcs, c, "arc");

        // A rectangle keeps its corners and side midpoints next to a hole center.
        let hole = circle_pts(DVec3::new(10.0, 10.0, 0.0), 3.0, 24, 0.0, tau);
        let rect_edges = vec![
            EdgePolyline { edge_id: 10, part_id: 1, local_edge_index: 0, points_mm: vec![[0.0, 0.0, 0.0], [20.0, 0.0, 0.0]] },
            EdgePolyline { edge_id: 11, part_id: 1, local_edge_index: 1, points_mm: vec![[20.0, 0.0, 0.0], [20.0, 20.0, 0.0]] },
            EdgePolyline { edge_id: 12, part_id: 1, local_edge_index: 2, points_mm: vec![[20.0, 20.0, 0.0], [0.0, 20.0, 0.0]] },
            EdgePolyline { edge_id: 13, part_id: 1, local_edge_index: 3, points_mm: vec![[0.0, 20.0, 0.0], [0.0, 0.0, 0.0]] },
            EdgePolyline { edge_id: 14, part_id: 1, local_edge_index: 4, points_mm: hole.clone() },
        ];
        let mut rect_verts = vec![[0.0, 0.0, 0.0], [20.0, 0.0, 0.0], [20.0, 20.0, 0.0], [0.0, 20.0, 0.0]];
        rect_verts.extend_from_slice(&hole[..24]);
        let rect = planar_face_mesh(rect_verts, rect_edges);
        let mcs = collect_hover_mate_references_for_entity(&rect, HoverEntity::Face(1));
        let has = |x: f64, y: f64| mcs.iter().any(|m| DVec3::from_array(m.origin_local_mm).distance(DVec3::new(x, y, 0.0)) < 1e-3);
        for (x, y) in [(0.0, 0.0), (20.0, 20.0), (10.0, 0.0), (0.0, 10.0), (10.0, 10.0)] {
            assert!(has(x, y), "rectangle with hole misses ({x}, {y}): {mcs:?}");
        }
        for mc in &mcs {
            let d = DVec3::from_array(mc.origin_local_mm).distance(DVec3::new(10.0, 10.0, 0.0));
            assert!((d - 3.0).abs() > 0.1, "candidate on the hole rim: {mc:?}");
        }
    }

    /// Far out a whole machine lies under the cursor: each picker still answers at once.
    #[test]
    fn a_dense_far_model_is_picked_quickly() {
        let n = 150;
        let at = |i: usize| [(i % n) as f32, (i / n) as f32, 0.0];
        let cell = |i: usize| [i, i + 1, i + n + 1, i, i + n + 1, i + n].map(|k| k as u32);
        let cells = (0..n * (n - 1)).filter(|i| i % n + 1 < n);
        let mut mesh = planar_face_mesh((0..n * n).map(at).collect(), Vec::new());
        mesh.indices = cells.clone().flat_map(cell).collect();
        mesh.edges = cells.enumerate().map(|(k, i)| EdgePolyline { part_id: 1, edge_id: k as u32 + 1, local_edge_index: k as u32, points_mm: vec![at(i), at(i + 1)] }).collect();
        let part = PartBody {
            part_id: 1,
            name: "Grid".into(),
            color_rgba: [1.0; 4],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mass_props: Default::default(),
            mate_references: Vec::new(),
            info: Default::default(),
        };
        let inst = AssemblyInstance {
            instance_id: 7,
            name: "Grid <1>".into(),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [0.0; 3],
            rotation_deg: [0.0; 3],
            visible: true,
            config_overrides: Vec::new(),
            external_doc_path: None,
            grounded: false,
            source_version_tag: None,
            sub: None,
        };
        let mut cam = OrbitCamera { target: Vec3::new(75.0, 75.0, 0.0), distance_mm: 40_000.0, ..Default::default() };
        cam.view_normal_to(PlaneFrame3::from_origin_normal(DVec3::new(75.0, 75.0, 0.0), DVec3::Z));
        let vp = Vec2::new(800.0, 600.0);
        let (px, _) = cam.project_world_to_screen(DVec3::new(75.0, 75.0, 0.0), vp).unwrap();
        let t0 = std::time::Instant::now();
        let placed = [(inst, &part)];
        assert!(pick_brep_edge(std::slice::from_ref(&part), &cam, px, vp, 8.0).is_some());
        assert!(pick_brep_vertex(std::slice::from_ref(&part), &[], &cam, px, vp, 8.0).is_some());
        assert!(pick_assembly_edge(&placed, &cam, px, vp, 8.0).is_some());
        assert!(pick_assembly_vertex(&placed, &cam, px, vp, 8.0).is_some());
        assert!(t0.elapsed() < std::time::Duration::from_secs(2), "{:?}", t0.elapsed());
    }
}
