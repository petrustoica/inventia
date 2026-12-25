//! Keeps the references of features on their geometry.
//!
//! A new reference names an edge, face or sketch region by its number. Numbers change when
//! something upstream does, so the first rebuild records what the reference really stands for (its
//! pin, see `inventia_protocol::modelling`) and every later one looks that up again and writes the
//! current number back. What cannot be found is reported; nothing else is taken in its place.

use std::collections::HashMap;

use inventia_math::{DVec2, DVec3, PlaneFrame3, SketchCurve};
use inventia_protocol::{BodyOp, 
    CurveSet, CutTool, EdgeRef, FaceRef, FeatureId, FeatureNode, HolePlacement, LoftSection, PartId, RegionPin, RegionRef, SheetMetalOp,
    SketchData, SketchPlaneRef, SurfaceOp,
};

use crate::KernelError;
use crate::sketch_loops::{self, SegmentCurve};
use crate::solid_ops::Body;

/// Everything built before the feature being refreshed.
pub(crate) struct Upstream<'a> {
    pub bodies: &'a [Body],
    pub sketches: &'a HashMap<FeatureId, SketchData>,
    pub planes: &'a HashMap<FeatureId, PlaneFrame3>,
    /// Sketches as the last rebuild left them.
    pub before: &'a HashMap<FeatureId, SketchData>,
}

/// Region identities by sketch, for sketches that did not change since they were computed.
#[derive(Default)]
pub(crate) struct RegionKeys(HashMap<FeatureId, (Vec<DVec2>, Vec<SketchCurve>, Vec<u64>)>);

pub(crate) struct EdgeHits {
    pub edges: Vec<EdgeRef>,
    /// References that stand for nothing any more.
    pub gone: usize,
}

/// Finds the edges `refs` stand for and brings the references up to date.
pub(crate) fn resolve_edges(bodies: &[Body], refs: &mut [EdgeRef]) -> Result<EdgeHits, KernelError> {
    let mut found: Vec<Vec<EdgeRef>> = vec![Vec::new(); refs.len()];
    let look = |found: &mut Vec<Vec<EdgeRef>>, part: PartId, shape: &crate::occt_ffi::OcctShape, want: &dyn Fn(usize) -> bool, only_key: bool| -> Result<(), KernelError> {
        let idx: Vec<usize> = (0..refs.len()).filter(|&i| found[i].is_empty() && want(i)).collect();
        if idx.is_empty() {
            return Ok(());
        }
        let list: Vec<EdgeRef> = idx.iter().map(|&i| refs[i]).collect();
        for (k, e) in shape.find_edges(part, &list, only_key)? {
            found[idx[k]].push(e);
        }
        Ok(())
    };
    let pinned: Vec<bool> = refs.iter().map(|r| r.pin.key != 0).collect();
    let own: Vec<PartId> = refs.iter().map(|r| r.part_id).collect();
    for b in bodies.iter().filter(|b| own.contains(&b.0)) {
        look(&mut found, b.0, &b.3, &|i| own[i] == b.0 && pinned[i], true)?;
    }
    // The edge may have moved to another part: bodies that were joined, or cut apart.
    for b in bodies {
        look(&mut found, b.0, &b.3, &|i| own[i] != b.0 && pinned[i], true)?;
    }
    for b in bodies.iter().filter(|b| own.contains(&b.0)) {
        look(&mut found, b.0, &b.3, &|i| own[i] == b.0, false)?;
    }

    let mut hits = EdgeHits { edges: Vec::new(), gone: 0 };
    for (r, now) in refs.iter_mut().zip(found) {
        let Some(first) = now.first() else {
            hits.gone += 1;
            continue;
        };
        // Rewritten only when it is another number or name: an edge that merely moved leaves the
        // stored feature as it is.
        if r.pin.key != first.pin.key || r.edge_id != first.edge_id || (r.pin.siblings != 1 && r.pin.siblings != first.pin.siblings) {
            // It stood for a whole edge: it goes on standing for all the pieces of it.
            let whole = r.pin.key != 0 && r.pin.siblings == 1;
            *r = *first;
            if whole {
                r.pin.siblings = 1;
            }
        }
        for e in now {
            if !hits.edges.iter().any(|h| h.edge_id == e.edge_id) {
                hits.edges.push(e);
            }
        }
    }
    Ok(hits)
}

fn find_face<'a>(bodies: &'a [Body], r: &FaceRef, loose: bool) -> Option<(&'a Body, FaceRef, bool)> {
    let own = bodies.iter().find(|b| b.0 == r.part_id);
    let hit = |b: &'a Body, only_key: bool| b.3.find_face(b.0, r, only_key).map(|(f, flat)| (b, f, flat));
    if r.pin.key != 0
        && let Some(h) = own.and_then(|b| hit(b, true)).or_else(|| bodies.iter().filter(|b| b.0 != r.part_id).find_map(|b| hit(b, true)))
    {
        return Some(h);
    }
    own.and_then(|b| hit(b, !loose))
}

/// Brings `r` up to date; the body it is on now.
pub(crate) fn resolve_face<'a>(bodies: &'a [Body], r: &mut FaceRef) -> Result<&'a Body, KernelError> {
    let (body, now, _) = find_face(bodies, r, true).ok_or_else(|| KernelError::Occt("a face it uses no longer exists; edit the feature and pick it again".into()))?;
    if r.pin.key != now.pin.key || r.face_id != now.face_id {
        *r = now;
    }
    Ok(body)
}

/// Moves `frame` onto the plane through `at` with the given normal, turning it as little as possible.
fn follow(frame: &mut PlaneFrame3, at: DVec3, normal: DVec3) {
    if normal.dot(frame.normal) < 1.0 - 1e-12 {
        let q = glam::DQuat::from_rotation_arc(frame.normal.normalize(), normal);
        frame.u_axis = (q * frame.u_axis).normalize();
        frame.normal = normal;
        frame.v_axis = normal.cross(frame.u_axis).normalize();
    }
    frame.origin += normal * (at - frame.origin).dot(normal);
}

/// Brings a sketch plane up to date. `Ok(Some(..))`: it could not be, and stays where it was.
pub(crate) fn resolve_plane(plane: &mut SketchPlaneRef, bodies: &[Body], planes: &HashMap<FeatureId, PlaneFrame3>) -> Option<KernelError> {
    match plane {
        SketchPlaneRef::Datum(_) => None,
        SketchPlaneRef::CustomPlane { plane_id, frame } => {
            if let Some(f) = planes.get(plane_id) {
                *frame = *f;
            }
            None
        }
        SketchPlaneRef::PlanarFace { source_face_id, frame, pin } => {
            let r = FaceRef { part_id: *source_face_id / 10_000, face_id: *source_face_id, centroid_mm: [0.0; 3], normal: [0.0; 3], pin: *pin };
            if let Some((_, now, true)) = find_face(bodies, &r, false) {
                (*source_face_id, *pin) = (now.face_id, now.pin);
                follow(frame, DVec3::from_array(now.centroid_mm), DVec3::from_array(now.normal));
                None
            } else if pin.key != 0 {
                Some(KernelError::Occt("the face it sits on no longer exists, so it stays where it was; put it on another face or plane".into()))
            } else {
                nearest_plane(frame, bodies);
                None
            }
        }
    }
}

/// A face that was never identified: the parallel one straight above or below counts.
fn nearest_plane(frame: &mut PlaneFrame3, bodies: &[Body]) {
    let mut best: Option<(f64, f64)> = None;
    for (_, _, _, shape) in bodies {
        let Ok(mesh) = shape.tessellate_shared(0.2, 0.5) else { continue };
        for f in &mesh.faces {
            let inventia_protocol::FaceSurfaceKind::Plane { origin, normal } = f.kind else { continue };
            if normal.dot(frame.normal) <= 0.99 {
                continue;
            }
            let diff = origin - frame.origin;
            let along = diff.dot(frame.normal);
            let aside = (diff - frame.normal * along).length();
            if best.is_none_or(|b| aside < b.0) {
                best = Some((aside, along));
            }
        }
    }
    if let Some((_, along)) = best {
        frame.origin += frame.normal * along;
    }
}

fn mix(a: u64, b: u64) -> u64 {
    sketch_loops::splitmix64(a ^ sketch_loops::splitmix64(b))
}

/// Identity of every region of `sketch`: the curves of its outline and, for each, the side the
/// region is on. Independent of sizes, of the order of regions and of holes inside them.
fn region_keys(sketch: &SketchData) -> Vec<u64> {
    let own = |id: u32| !sketch.construction_curves.contains(&id);
    sketch
        .regions
        .iter()
        .map(|r| {
            let outline = inventia_math::ClassifiedLoops { loops_ccw: vec![r.outer_ccw.clone()], parent_loop: vec![-1] };
            let wire = sketch_loops::build_exact_classified_wire(sketch, &outline);
            let mut parts: Vec<u64> = sketch_loops::segment_curves(sketch, &wire)
                .into_iter()
                .zip(&wire.segs)
                .map(|(c, s)| match c {
                    SegmentCurve::Curve(id) if own(id) => {
                        let (p0, p1) = (DVec2::from_array(s.p0), DVec2::from_array(s.p1));
                        let left = match (s.kind, sketch.curves.iter().find(|c| c.id() == id)) {
                            (0, Some(SketchCurve::Line { start_idx, end_idx, .. })) => (p1 - p0).dot(sketch.points[*end_idx] - sketch.points[*start_idx]) > 0.0,
                            // Outlines run counter-clockwise: an arc that does too has the region inside.
                            (1, _) => (DVec2::from_array(s.pmid) - p0).perp_dot(p1 - p0) > 0.0,
                            _ => true,
                        };
                        mix(u64::from(id), u64::from(left))
                    }
                    // Borders of the face below have no lasting number.
                    _ => 1,
                })
                .collect();
            parts.sort_unstable();
            parts.dedup();
            parts.into_iter().fold(sketch.id | 1, mix).max(1)
        })
        .collect()
}

fn inside(r: &inventia_math::SketchRegion, p: DVec2) -> bool {
    inventia_math::point_in_polygon(p, &r.outer_ccw) && !r.holes_ccw.iter().any(|h| inventia_math::point_in_polygon(p, h))
}

/// A point well inside a region (its centroid may lie in a hole).
fn point_inside(r: &inventia_math::SketchRegion) -> DVec2 {
    if inside(r, r.centroid_uv) {
        return r.centroid_uv;
    }
    let tris = inventia_math::triangulate_ccw_polygon(&r.outer_ccw);
    let n = r.outer_ccw.len();
    let mids = (0..n).map(|i| {
        let (a, b) = (r.outer_ccw[i], r.outer_ccw[(i + 1) % n]);
        (a + b) * 0.5 + (b - a).perp().normalize_or_zero() * (r.area_mm2.sqrt() * 1e-3).min((b - a).length() * 0.05)
    });
    tris.iter()
        .map(|t| (t[0] + t[1] + t[2]) / 3.0)
        .chain(mids)
        .find(|&p| inside(r, p))
        .unwrap_or(r.centroid_uv)
}

fn resolve_regions(keys: &mut RegionKeys, up: &Upstream, refs: &mut Vec<RegionRef>) -> Result<(), KernelError> {
    let mut out: Vec<RegionRef> = Vec::with_capacity(refs.len());
    for r in refs.iter() {
        let sketch = up.sketches.get(&r.sketch_id).ok_or(KernelError::MissingSketch(r.sketch_id))?;
        let known = keys.0.get(&sketch.id).is_some_and(|(p, c, k)| *p == sketch.points && *c == sketch.curves && k.len() == sketch.regions.len());
        if !known {
            keys.0.insert(sketch.id, (sketch.points.clone(), sketch.curves.clone(), region_keys(sketch)));
        }
        let now = &keys.0[&sketch.id].2;
        let pinned = |i: usize| {
            let reg = &sketch.regions[i];
            RegionRef { sketch_id: sketch.id, region_index: reg.index, pin: RegionPin { key: now[i], at: point_inside(reg).to_array() } }
        };
        let mut hits: Vec<RegionRef> = Vec::new();
        if r.pin.key == 0 {
            // A number that never existed is reported by the feature itself.
            hits.push(sketch.regions.iter().position(|x| x.index == r.region_index).map_or(*r, pinned));
        } else {
            let at = DVec2::from_array(r.pin.at);
            let same = (0..now.len()).filter(|&i| now[i] == r.pin.key);
            if let Some(i) = same.min_by(|&a, &b| sketch.regions[a].centroid_uv.distance(at).total_cmp(&sketch.regions[b].centroid_uv.distance(at))) {
                hits.push(RegionRef { region_index: sketch.regions[i].index, ..*r });
            } else {
                // Its outline changed: what now covers the same area takes its place.
                let old = up.before.get(&sketch.id).and_then(|s| s.regions.iter().find(|x| x.index == r.region_index));
                let within = |i: &usize| old.is_some_and(|o| inside(o, point_inside(&sketch.regions[*i])));
                hits.extend((0..now.len()).filter(within).map(pinned));
                if hits.is_empty() {
                    hits.extend((0..now.len()).find(|&i| inside(&sketch.regions[i], at)).map(pinned));
                }
                if hits.is_empty() {
                    return Err(KernelError::Occt(format!("a region of sketch '{}' it uses no longer exists; edit the feature and pick it again", sketch.name)));
                }
            }
        }
        for h in hits {
            if !out.contains(&h) {
                out.push(h);
            }
        }
    }
    *refs = out;
    Ok(())
}

fn refresh_curves(bodies: &[Body], set: &mut CurveSet) -> Result<(), KernelError> {
    all_edges(bodies, &mut set.edges)
}

/// Edges a feature cannot do without.
fn all_edges(bodies: &[Body], edges: &mut [EdgeRef]) -> Result<(), KernelError> {
    match resolve_edges(bodies, edges)?.gone {
        0 => Ok(()),
        n => Err(KernelError::Occt(format!("{n} of its {} edges no longer exist; edit the feature and pick them again", edges.len()))),
    }
}

/// Brings every reference of `node` up to date. `Ok(Some(..))`: the feature can be built, but
/// something about it needs attention.
pub(crate) fn refresh(node: &mut FeatureNode, up: &Upstream, keys: &mut RegionKeys) -> Result<Option<KernelError>, KernelError> {
    let mut regions = |r: &mut Vec<RegionRef>| resolve_regions(keys, up, r);
    let plane = |p: &mut SketchPlaneRef| resolve_plane(p, up.bodies, up.planes);
    let bodies = up.bodies;
    match node {
        FeatureNode::Plane(p) => return Ok(plane(&mut p.base)),
        FeatureNode::Sketch(s) => return Ok(plane(&mut s.plane)),
        FeatureNode::Mirror(m) => return Ok(plane(&mut m.mirror_plane)),
        FeatureNode::CustomScript(s) => return Ok(plane(&mut s.plane)),
        FeatureNode::Extrude(e) => {
            regions(&mut e.selected_regions)?;
            for f in &mut e.selected_faces {
                resolve_face(bodies, f)?;
            }
        }
        FeatureNode::Revolve(r) => regions(&mut r.selected_regions)?,
        FeatureNode::Sweep(s) => {
            regions(&mut s.selected_regions)?;
            all_edges(bodies, &mut s.path_edges)?;
        }
        // Built on the edges that are left, with a note.
        FeatureNode::Fillet(f) => drop(resolve_edges(bodies, &mut f.edges)?),
        FeatureNode::Chamfer(c) => drop(resolve_edges(bodies, &mut c.edges)?),
        FeatureNode::Hole(h) => {
            if let HolePlacement::Plane { plane: p, .. } = &mut h.placement {
                return Ok(plane(p));
            }
        }
        FeatureNode::Loft(l) => {
            for s in &mut l.sections {
                match s {
                    LoftSection::Sketch { region: Some(r), .. } => {
                        let mut one = vec![*r];
                        regions(&mut one)?;
                        *r = one[0];
                    }
                    LoftSection::Face(f) => drop(resolve_face(bodies, f)?),
                    LoftSection::Edges(e) => all_edges(bodies, e)?,
                    LoftSection::Sketch { .. } | LoftSection::Point { .. } => {}
                }
            }
        }
        FeatureNode::Surface(s) => match &mut s.op {
            SurfaceOp::Extrude { curves, .. } | SurfaceOp::Revolve { curves, .. } | SurfaceOp::Fill { curves } => refresh_curves(bodies, curves)?,
            SurfaceOp::Sweep { curves, path } => {
                refresh_curves(bodies, curves)?;
                refresh_curves(bodies, path)?;
            }
            SurfaceOp::Offset { faces, .. } => {
                for f in faces {
                    resolve_face(bodies, f)?;
                }
            }
            SurfaceOp::Cut { tool: CutTool::Plane(p), .. } => return Ok(plane(p)),
            SurfaceOp::Cut { .. } | SurfaceOp::Thicken { .. } | SurfaceOp::Sew { .. } => {}
        },
        FeatureNode::SheetMetal(s) => match &mut s.op {
            SheetMetalOp::Base { selected_regions, .. } => regions(selected_regions)?,
            SheetMetalOp::Flange { edges, .. } => all_edges(bodies, edges)?,
            SheetMetalOp::FlatPattern { face: Some(f), .. } => drop(resolve_face(bodies, f)?),
            SheetMetalOp::FlatPattern { .. } | SheetMetalOp::Contour { .. } => {}
        },
        FeatureNode::Frame(f) => {
            for p in &mut f.paths {
                refresh_curves(bodies, p)?;
            }
        }
        FeatureNode::Body(b) => {
            if let BodyOp::Shell { faces, .. } = &mut b.op {
                for f in faces {
                    resolve_face(bodies, f)?;
                }
            }
        }
        FeatureNode::Boolean(_) | FeatureNode::ImportStep(_) | FeatureNode::Derived(_) | FeatureNode::AssemblySketch(_) => {}
    }
    Ok(None)
}

