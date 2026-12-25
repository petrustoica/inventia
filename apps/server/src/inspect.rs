#![forbid(unsafe_code)]
//! `ClientRequest::InspectBodies`: overlaps and distances between the bodies of a tab, from the
//! exact shapes. Where those cannot answer, the display meshes decide, and the answer says that
//! it is uncertain.

use std::sync::atomic::{AtomicUsize, Ordering};

use inventia_kernel::KernelError;
use inventia_kernel::work::Work;
use inventia_kernel::occt_ffi::OcctShape;
use inventia_math::DVec3;
use inventia_protocol::{BRepSceneMesh, BodyPair, BooleanOp, ServerResponse, SharedMesh, StudioTabId};

use crate::ServerEngine;
use crate::drawing::{instance_placement, instance_rotation_rad};

/// A common volume below this (mm3) is contact, not an overlap.
const MIN_OVERLAP_MM3: f64 = 1e-3;
/// Meshes lie up to a tenth of a millimetre beside curved shapes: less than this deep into
/// each other they may only touch.
const MESH_DOUBT_MM: f64 = 0.15;
/// Suspicious points asked of the exact shape.
const POINTS_CHECKED: usize = 12;
/// Points of a mesh looked at.
const SAMPLES: usize = 400;

struct Body {
    id: u64,
    shape: OcctShape,
    min: DVec3,
    max: DVec3,
    /// Triangles where the body stands.
    triangles: Vec<[DVec3; 3]>,
}

impl Body {
    fn new(id: u64, shape: OcctShape, mesh: &BRepSceneMesh, placed: glam::DAffine3) -> Option<Self> {
        let (min, max) = shape.bounds()?;
        let p: Vec<DVec3> = mesh.positions_mm.iter().map(|p| placed.transform_point3(DVec3::from_array(p.map(f64::from)))).collect();
        let triangles = mesh.indices.chunks_exact(3).map(|t| [p[t[0] as usize], p[t[1] as usize], p[t[2] as usize]]).collect();
        Some(Self { id, shape, min, max, triangles })
    }

    /// Distance between the boxes: the bodies are at least this far apart.
    fn gap(&self, o: &Self) -> f64 {
        (o.min - self.max).max(self.min - o.max).max(DVec3::ZERO).length()
    }

    /// False = certainly nothing in common: the boxes meet, but nothing of either body is there.
    fn may_meet(&self, o: &Self) -> bool {
        // Meshes lie a little beside the shapes.
        let (lo, hi) = (self.min.max(o.min) - 0.5, self.max.min(o.max) + 0.5);
        if lo.cmpgt(hi).any() || self.gap(o) > 0.0 {
            return false;
        }
        let there = |b: &Self| {
            b.triangles.iter().any(|t| t[0].min(t[1]).min(t[2]).cmple(hi).all() && t[0].max(t[1]).max(t[2]).cmpge(lo).all())
        };
        let corner = |b: &Self| b.triangles.first().map_or(b.min, |t| t[0]);
        match (there(self), there(o)) {
            (true, true) => true,
            // One may be wholly inside the other.
            (true, false) => o.depth_of(corner(self)) > 0.0,
            (false, true) => self.depth_of(corner(o)) > 0.0,
            (false, false) => false,
        }
    }

    /// Volume both boxes share.
    fn shared_box_mm3(&self, o: &Self) -> f64 {
        (self.max.min(o.max) - self.min.max(o.min)).max(DVec3::ZERO).element_product()
    }

    /// How deep `p` is inside the mesh; 0 outside.
    fn depth_of(&self, p: DVec3) -> f64 {
        // A direction no model face or edge is likely to have.
        let dir = DVec3::new(0.5377, 0.2718, 0.7981).normalize();
        let (mut crossings, mut nearest) = (0, f64::INFINITY);
        for t in &self.triangles {
            nearest = nearest.min(distance_to_triangle(p, t));
            crossings += usize::from(ray_hits(p, dir, t));
        }
        if crossings % 2 == 1 { nearest } else { 0.0 }
    }

    /// How deep points of the mesh of `o` are inside this one, the deepest first.
    fn mesh_depths(&self, o: &Self) -> Vec<(f64, DVec3)> {
        let inside = |p: &DVec3| p.cmpge(self.min).all() && p.cmple(self.max).all();
        let points: Vec<DVec3> = o.triangles.iter().flat_map(|t| [t[0], (t[0] + t[1] + t[2]) / 3.0, (t[1] + t[2]) / 2.0]).filter(inside).collect();
        let step = points.len().div_ceil(SAMPLES).max(1);
        let mut deep: Vec<(f64, DVec3)> = points.iter().step_by(step).map(|p| (self.depth_of(*p), *p)).filter(|d| d.0 > MESH_DOUBT_MM).collect();
        deep.sort_by(|a, b| b.0.total_cmp(&a.0));
        deep
    }
}

fn ray_hits(p: DVec3, dir: DVec3, t: &[DVec3; 3]) -> bool {
    let (e1, e2) = (t[1] - t[0], t[2] - t[0]);
    let h = dir.cross(e2);
    let det = e1.dot(h);
    if det.abs() < 1e-14 {
        return false;
    }
    let s = (p - t[0]) / det;
    let u = s.dot(h);
    let q = s.cross(e1);
    let v = dir.dot(q);
    u >= 0.0 && v >= 0.0 && u + v <= 1.0 && e2.dot(q) > 0.0
}

fn distance_to_triangle(p: DVec3, t: &[DVec3; 3]) -> f64 {
    let n = (t[1] - t[0]).cross(t[2] - t[0]);
    let over = (0..3).all(|i| n.dot((t[(i + 1) % 3] - t[i]).cross(p - t[i])) >= 0.0);
    if over && n.length_squared() > 0.0 {
        return (p - t[0]).dot(n.normalize()).abs();
    }
    (0..3)
        .map(|i| {
            let (a, d) = (t[i], t[(i + 1) % 3] - t[i]);
            (a + d * ((p - a).dot(d) / d.length_squared().max(1e-18)).clamp(0.0, 1.0) - p).length()
        })
        .fold(f64::INFINITY, f64::min)
}

impl ServerEngine {
    /// The bodies an `InspectBodies` is about. Comparing them needs the engine no more: they are
    /// copies, one of each part, kept for the next time.
    pub(crate) fn inspection(&mut self, tab_id: StudioTabId, ids: &[u64], clearance_mm: f64) -> Inspection {
        let mut copies = std::mem::take(&mut self.inspected);
        let bodies = copies.during(|| self.bodies_to_compare(tab_id, ids));
        self.inspected = copies;
        Inspection { bodies, clearance_mm }
    }

    fn bodies_to_compare(&self, tab_id: StudioTabId, ids: &[u64]) -> Vec<Candidate> {
        let tab = &self.tabs[self.tab_index(tab_id)];
        let wanted = |id: u64, visible: bool| if ids.is_empty() { visible } else { ids.contains(&id) };
        let copy = |s: &OcctShape| s.transform(DVec3::ZERO, DVec3::ZERO).ok();
        if tab.is_assembly {
            let shown = tab.assembly_instances.iter().filter(|i| wanted(i.instance_id, i.visible));
            shown
                .map(|i| {
                    let parts = self.evaluate_source_parts_cached(i.external_doc_path.as_deref(), i.source_tab_id, &i.config_overrides);
                    let mesh = parts.iter().find(|p| p.part_id == i.source_part_id).map(|p| p.mesh.clone());
                    Candidate {
                        id: i.instance_id,
                        name: i.name.clone(),
                        body: self.source_shape(i).and_then(copy).zip(mesh),
                        at: Some((DVec3::from_array(i.translation_mm), instance_rotation_rad(i.rotation_deg))),
                        placed: instance_placement(i),
                    }
                })
                .collect()
        } else {
            let shown = tab.parts.iter().filter(|p| wanted(u64::from(p.part_id), p.visible));
            shown
                .map(|p| {
                    let shape = tab.kernel.cached_bodies.iter().find(|b| b.0 == p.part_id).and_then(|b| copy(&b.3));
                    Candidate { id: u64::from(p.part_id), name: p.name.clone(), body: shape.map(|s| (s, p.mesh.clone())), at: None, placed: glam::DAffine3::IDENTITY }
                })
                .collect()
        }
    }
}

/// A body to compare, still in its own coordinates.
struct Candidate {
    id: u64,
    name: String,
    body: Option<(OcctShape, SharedMesh)>,
    /// Where an instance stands: translation and rotation (rad).
    at: Option<(DVec3, DVec3)>,
    /// The same for the mesh.
    placed: glam::DAffine3,
}

pub(crate) struct Inspection {
    bodies: Vec<Candidate>,
    clearance_mm: f64,
}

impl Inspection {
    pub(crate) fn run(self) -> ServerResponse {
        let (mut bodies, mut skipped) = (Vec::new(), Vec::new());
        for c in self.bodies {
            let body = c.body.and_then(|(shape, mesh)| {
                let shape = if let Some((t, r)) = c.at { shape.located(t, r).ok()? } else { shape };
                Body::new(c.id, shape, &mesh, c.placed)
            });
            match body {
                Some(b) => bodies.push(b),
                None => skipped.push(c.name),
            }
        }
        let near: Vec<(&Body, &Body)> = bodies
            .iter()
            .enumerate()
            .flat_map(|(i, a)| bodies[i + 1..].iter().map(move |b| (a, b)))
            .filter(|(a, b)| a.gap(b) <= self.clearance_mm.max(0.0))
            .collect();
        match compare(&near, self.clearance_mm) {
            Ok(pairs) => ServerResponse::BodiesInspected { pairs, skipped },
            Err(e) => ServerResponse::Error { message: e.to_string() },
        }
    }
}

/// `pair` of each, several at a time, in the order given.
fn compare(near: &[(&Body, &Body)], clearance_mm: f64) -> Result<Vec<BodyPair>, KernelError> {
    let work = Work::current().unwrap_or_default();
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 8)).min(near.len().max(1));
    let run = || {
        work.run(|| {
            let mut out = Vec::new();
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some((a, b)) = near.get(i) else { return Ok(out) };
                if let Some(p) = pair(a, b, clearance_mm)? {
                    out.push((i, p));
                }
                if work.is_cancelled() {
                    return Err(KernelError::Cancelled);
                }
            }
        })
    };
    let results: Vec<Result<Vec<(usize, BodyPair)>, KernelError>> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads).map(|_| s.spawn(run)).collect();
        let broken = || Err(KernelError::Occt("the comparison stopped unexpectedly".into()));
        workers.into_iter().map(|w| w.join().unwrap_or_else(|_| broken())).collect()
    });
    let mut all = results.into_iter().collect::<Result<Vec<_>, _>>()?.concat();
    all.sort_by_key(|(i, _)| *i);
    Ok(all.into_iter().map(|(_, p)| p).collect())
}

fn pair(a: &Body, b: &Body, clearance_mm: f64) -> Result<Option<BodyPair>, KernelError> {
    let found = |depth_mm, at: DVec3, overlap_mm3, uncertain| {
        let at = at.to_array();
        Some(BodyPair { a: a.id, b: b.id, distance_mm: 0.0, at_mm: [at, at], overlap_mm3, depth_mm, uncertain })
    };
    if a.may_meet(b) {
        let common = match a.shape.combine_op(&b.shape, BooleanOp::Intersect) {
            Err(KernelError::Cancelled) => return Err(KernelError::Cancelled),
            r => r.and_then(|c| c.compute_mass_props()).ok(),
        };
        if let Some(m) = &common
            && m.volume_mm3 > MIN_OVERLAP_MM3
            && m.volume_mm3 <= a.shared_box_mm3(b) * 1.001
        {
            // Of a thin common body: volume by half its surface.
            let depth = 2.0 * m.volume_mm3 / m.surface_area_mm2.max(1e-9);
            return Ok(found(depth, DVec3::from_array(m.center_of_mass_mm), m.volume_mm3, false));
        }
        // Nothing in common, or an answer that cannot be right: the meshes have a say.
        // A point counts when the exact shape has it inside too.
        let deepest = |a: &Body, b: &Body| a.mesh_depths(b).into_iter().take(POINTS_CHECKED).find(|(_, p)| a.shape.contains(*p, MESH_DOUBT_MM / 2.0));
        if let Some((depth, at)) = [deepest(a, b), deepest(b, a)].into_iter().flatten().max_by(|x, y| x.0.total_cmp(&y.0)) {
            return Ok(found(depth, at, 0.0, true));
        }
    }
    if clearance_mm < 0.0 {
        return Ok(None);
    }
    let (distance_mm, p, q) = a.shape.distance(&b.shape)?;
    let at_mm = [p.to_array(), q.to_array()];
    Ok((distance_mm <= clearance_mm).then_some(BodyPair { a: a.id, b: b.id, distance_mm, at_mm, overlap_mm3: 0.0, depth_mm: 0.0, uncertain: false }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cube(at: DVec3, size: f64) -> Body {
        let shape = OcctShape::make_compound(&[]).expect("shape");
        let c = |i: usize| at + DVec3::new((i & 1) as f64, (i >> 1 & 1) as f64, (i >> 2 & 1) as f64) * size;
        let quads = [[0, 2, 3, 1], [4, 5, 7, 6], [0, 1, 5, 4], [2, 6, 7, 3], [0, 4, 6, 2], [1, 3, 7, 5]];
        let triangles = quads.iter().flat_map(|q| [[c(q[0]), c(q[1]), c(q[2])], [c(q[0]), c(q[2]), c(q[3])]]).collect();
        Body { id: 1, shape, min: at, max: at + size, triangles }
    }

    #[test]
    fn meshes_show_how_deep_a_body_reaches_into_another() {
        let a = cube(DVec3::ZERO, 10.0);
        let inside = cube(DVec3::new(4.0, 4.0, 7.0), 2.0);
        assert!((a.mesh_depths(&inside)[0].0 - 3.0).abs() < 1e-9);
        assert!(a.may_meet(&inside));
        let beside = cube(DVec3::new(10.0, 0.0, 0.0), 5.0);
        assert!(a.mesh_depths(&beside).is_empty(), "side by side");
        // The boxes meet, the bodies are elsewhere.
        let mut hollow = cube(DVec3::ZERO, 10.0);
        hollow.triangles.truncate(2);
        assert!(!hollow.may_meet(&cube(DVec3::new(4.0, 4.0, 7.0), 2.0)));
    }
}
