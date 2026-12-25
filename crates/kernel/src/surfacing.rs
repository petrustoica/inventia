//! Lofts and surfaces.

use std::collections::HashMap;

use inventia_math::{DVec3, PlaneFrame3, SketchCurve};
use inventia_protocol::{CurveSet, FeatureId, LoftData, LoftSection, PartId, RegionRef, SketchData, SurfaceOp};

use crate::KernelError;
use crate::occt_ffi::{Curve3, OcctShape};
use crate::sketch_loops::{build_exact_wire_for_regions, curve_tag, profile_segment_tags};
use crate::solid_ops::{Body, extract_path_segments_from_sketch, resolve_revolve_axis};

fn err<T>(msg: impl Into<String>) -> Result<T, KernelError> {
    Err(KernelError::Occt(msg.into()))
}

fn body(bodies: &[Body], id: PartId) -> Result<&Body, KernelError> {
    bodies.iter().find(|b| b.0 == id).ok_or_else(|| KernelError::Occt(format!("part {id} it works on no longer exists")))
}

/// Chosen curves of a sketch: every curve that is not construction or projected when none are named.
pub(crate) fn sketch_curve_ids(sketch: &SketchData, wanted: &[u32]) -> Result<Vec<u32>, KernelError> {
    if let Some(id) = wanted.iter().find(|&&id| !sketch.curves.iter().any(|c| c.id() == id)) {
        return err(format!("sketch '{}' has no curve {id} (any more); edit the feature and pick its curves again", sketch.name));
    }
    let left_out = sketch.profile_excluded_curves();
    let ids: Vec<u32> = sketch.curves.iter().map(SketchCurve::id).filter(|id| if wanted.is_empty() { !left_out.contains(id) } else { wanted.contains(id) }).collect();
    if ids.is_empty() {
        return err(format!("sketch '{}' has no curves", sketch.name));
    }
    Ok(ids)
}

/// The curves of `set`, joined end to end.
pub(crate) fn curves(set: &CurveSet, sketches: &HashMap<FeatureId, SketchData>, bodies: &[Body]) -> Result<OcctShape, KernelError> {
    let mut sets = Vec::new();
    if set.sketch_id != 0 {
        let sk = sketches.get(&set.sketch_id).ok_or(KernelError::MissingSketch(set.sketch_id))?;
        let ids = sketch_curve_ids(sk, &set.curve_ids)?;
        let frame = sk.plane.frame();
        let list: Vec<Curve3> = ids.iter().flat_map(|&id| extract_path_segments_from_sketch(sk, &[id]).into_iter().map(move |s| (id, s))).map(|(id, s)| Curve3::from_seg(&frame, &s, curve_tag(sk, id))).collect();
        sets.push(OcctShape::curves(&list)?);
    }
    let mut parts: Vec<PartId> = set.edges.iter().map(|e| e.part_id).collect();
    parts.dedup();
    parts.sort_unstable();
    parts.dedup();
    for p in parts {
        let mut refs: Vec<_> = set.edges.iter().filter(|e| e.part_id == p).copied().collect();
        let hits = crate::refs::resolve_edges(bodies, &mut refs)?;
        let ids: Vec<u32> = hits.edges.iter().map(|e| e.local_edge_index).collect();
        sets.push(body(bodies, p)?.3.edge_curves(&ids)?);
    }
    match sets.len() {
        0 => err("it has no curves; pick a sketch or edges"),
        1 => Ok(sets.remove(0)),
        _ => OcctShape::join_curves(&sets.iter().collect::<Vec<_>>()),
    }
}

/// Outer border first, then holes.
fn section(s: &LoftSection, surface: bool, sketches: &HashMap<FeatureId, SketchData>, bodies: &[Body]) -> Result<Vec<OcctShape>, KernelError> {
    match s {
        LoftSection::Sketch { sketch_id, region } => {
            let sk = sketches.get(sketch_id).ok_or(KernelError::MissingSketch(*sketch_id))?;
            let picked: Vec<RegionRef> = region.iter().copied().collect();
            let wire = build_exact_wire_for_regions(sk, &picked);
            if wire.is_empty() {
                if surface {
                    return Ok(vec![curves(&CurveSet { sketch_id: *sketch_id, ..Default::default() }, sketches, bodies)?]);
                }
                return Err(KernelError::NoClosedLoops(sk.name.clone()));
            }
            if wire.parent_loop.iter().filter(|&&p| p < 0).count() > 1 {
                return err(format!("sketch '{}' has several outlines; pick the region to use", sk.name));
            }
            let (frame, tags) = (sk.plane.frame(), profile_segment_tags(sk, &wire));
            let mut order: Vec<usize> = (0..wire.num_loops()).collect();
            order.sort_by_key(|&i| wire.parent_loop[i] >= 0);
            order
                .into_iter()
                .map(|i| {
                    let range = wire.wire_seg_offsets[i] as usize..wire.wire_seg_offsets[i + 1] as usize;
                    let list: Vec<Curve3> = range.map(|k| Curve3::from_seg(&frame, &wire.segs[k], tags[k])).collect();
                    OcctShape::curves(&list)
                })
                .collect()
        }
        LoftSection::Face(f) => body(bodies, f.part_id)?.3.face_borders(f.face_id % 10_000),
        LoftSection::Edges(edges) => Ok(vec![curves(&CurveSet { edges: edges.clone(), ..Default::default() }, sketches, bodies)?]),
        LoftSection::Point { sketch_id, pt_idx } => {
            let sk = sketches.get(sketch_id).ok_or(KernelError::MissingSketch(*sketch_id))?;
            let p = sk.points.get(*pt_idx).ok_or_else(|| KernelError::Occt(format!("sketch '{}' has no point {pt_idx} (any more)", sk.name)))?;
            Ok(vec![OcctShape::point(sk.plane.frame().to_world(*p))?])
        }
    }
}

pub(crate) fn loft(l: &LoftData, sketches: &HashMap<FeatureId, SketchData>, bodies: &[Body]) -> Result<OcctShape, KernelError> {
    let is_point = |s: &LoftSection| matches!(s, LoftSection::Point { .. });
    let n = l.sections.len();
    if n < 2 {
        return err("a loft needs at least two sections");
    }
    if l.sections[1..n - 1].iter().any(is_point) || l.sections.iter().all(is_point) {
        return err("a point can only be the first or the last section, with an outline at the other end");
    }
    let loops: Vec<Vec<OcctShape>> = l.sections.iter().map(|s| section(s, l.surface, sketches, bodies)).collect::<Result<_, _>>()?;
    let holes: Vec<usize> = l.sections.iter().zip(&loops).filter(|(s, _)| !is_point(s)).map(|(_, l)| l.len() - 1).collect();
    if !l.surface && holes.iter().any(|&h| h != holes[0]) {
        return err("the sections have different numbers of holes");
    }
    let through = |k: usize| {
        let list: Vec<&OcctShape> = loops.iter().map(|l| &l[k.min(l.len() - 1)]).collect();
        OcctShape::loft(&list, !l.surface, l.ruled, l.id)
    };
    let mut out = through(0)?;
    if !l.surface {
        for k in 1..=holes[0] {
            out = out.combine(&through(k)?, inventia_protocol::ExtrudeMode::Remove)?;
        }
    }
    Ok(out)
}

/// The surface an operation makes from curves or faces (not cuts, thickening or sewing).
pub(crate) fn surface(op: &SurfaceOp, id: FeatureId, sketches: &HashMap<FeatureId, SketchData>, bodies: &[Body]) -> Result<Option<OcctShape>, KernelError> {
    let get = |c: &CurveSet| curves(c, sketches, bodies);
    Ok(Some(match op {
        SurfaceOp::Extrude { curves: c, depth_mm, symmetric } => {
            if depth_mm.abs() < 1e-6 {
                return err("the depth must not be 0");
            }
            let along = direction(c, sketches, bodies)? * *depth_mm;
            get(c)?.curves_extrude(if *symmetric { along * -0.5 } else { DVec3::ZERO }, along, id)?
        }
        SurfaceOp::Revolve { curves: c, axis, angle_deg, symmetric } => {
            if angle_deg.abs() < 1e-4 {
                return err("the angle must not be 0");
            }
            let frame = sketches.get(&c.sketch_id).map(|s| s.plane.frame()).unwrap_or(PlaneFrame3::from_datum(inventia_math::DatumPlane::Top));
            let (origin, dir) = resolve_revolve_axis(axis, &frame, sketches)?;
            get(c)?.curves_revolve(origin, dir, angle_deg.to_radians(), *symmetric, id)?
        }
        SurfaceOp::Sweep { curves: c, path } => get(c)?.curves_sweep(&get(path)?, id)?,
        SurfaceOp::Fill { curves: c } => get(c)?.curves_fill(id)?,
        SurfaceOp::Offset { faces, distance_mm } => {
            let Some(first) = faces.first() else { return err("pick at least one face") };
            if faces.iter().any(|f| f.part_id != first.part_id) {
                return err("the faces must belong to one part");
            }
            let ids: Vec<u32> = faces.iter().map(|f| f.face_id % 10_000).collect();
            body(bodies, first.part_id)?.3.offset_faces(&ids, *distance_mm, id)?
        }
        SurfaceOp::Cut { .. } | SurfaceOp::Thicken { .. } | SurfaceOp::Sew { .. } => return Ok(None),
    }))
}

/// Across the plane of the sketch, or of the edges when they lie in one.
fn direction(c: &CurveSet, sketches: &HashMap<FeatureId, SketchData>, bodies: &[Body]) -> Result<DVec3, KernelError> {
    if let Some(s) = sketches.get(&c.sketch_id) {
        return Ok(s.plane.frame().normal);
    }
    let patch = curves(c, sketches, bodies)?.curves_fill(0).and_then(|f| f.tessellate(0.2, 0.5));
    match patch.ok().and_then(|m| m.faces.first().map(|f| f.kind)) {
        Some(inventia_protocol::FaceSurfaceKind::Plane { normal, .. }) => Ok(normal),
        _ => err("these edges do not lie in one plane, so there is no direction to extrude in"),
    }
}
