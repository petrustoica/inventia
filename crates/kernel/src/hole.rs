//! Drilled holes: one revolved tool per position, cut from the parts it meets.

use std::collections::HashMap;

use inventia_math::{DVec2, DVec3, PlaneFrame3, SketchCurve};
use inventia_protocol::{FeatureId, HoleData, HoleDepth, HolePlacement, HoleStyle, SketchData};

use crate::KernelError;
use crate::occt_ffi::{OcctShape, OcctWireSegC, ProfileNaming};
use crate::sketch_loops::{ExactClassifiedWire, splitmix64};
use crate::solid_ops::{Body, plane_frame};

fn err<T>(msg: impl Into<String>) -> Result<T, KernelError> {
    Err(KernelError::Occt(msg.into()))
}

/// Points a hole feature without an explicit list drills at: free points, else circle centres.
pub fn hole_points(sketch: &SketchData) -> Vec<usize> {
    let used = |i: usize| {
        sketch.curves.iter().any(|c| match *c {
            SketchCurve::Line { start_idx, end_idx, .. } => i == start_idx || i == end_idx,
            SketchCurve::Circle { center_idx, .. } => i == center_idx,
            SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => i == center_idx || i == start_idx || i == end_idx,
        })
    };
    let mut out: Vec<usize> = (0..sketch.points.len()).filter(|&i| !used(i) && !sketch.is_reference_point(i)).collect();
    for c in &sketch.curves {
        if let SketchCurve::Circle { id, center_idx, .. } = *c
            && !sketch.is_reference_curve(id)
            && !out.contains(&center_idx)
        {
            out.push(center_idx);
        }
    }
    out
}

/// Plane of the holes and their centres on it, each with a number that stays with its point.
fn positions(hole: &HoleData, sketches: &HashMap<FeatureId, SketchData>, planes: &HashMap<FeatureId, PlaneFrame3>) -> Result<(PlaneFrame3, Vec<(DVec2, u64)>), KernelError> {
    let (frame, at): (_, Vec<(DVec2, u64)>) = match &hole.placement {
        HolePlacement::Sketch { sketch_id, points } => {
            let sk = sketches.get(sketch_id).ok_or(KernelError::MissingSketch(*sketch_id))?;
            let idx = if points.is_empty() { hole_points(sk) } else { points.clone() };
            if idx.is_empty() {
                return err(format!("sketch '{}' has no points to drill at", sk.name));
            }
            if let Some(i) = idx.iter().find(|&&i| i >= sk.points.len()) {
                return err(format!("sketch '{}' has no point {i}", sk.name));
            }
            (sk.plane.frame(), idx.iter().map(|&i| (sk.points[i], i as u64)).collect())
        }
        HolePlacement::Plane { plane, at_mm } => {
            if at_mm.is_empty() {
                return err("no hole positions are given");
            }
            (plane_frame(plane, planes), at_mm.iter().enumerate().map(|(i, p)| (DVec2::from_array(*p), i as u64)).collect())
        }
    };
    let mut distinct: Vec<(DVec2, u64)> = Vec::new();
    for p in at {
        if !distinct.iter().any(|d| d.0.distance(p.0) < 1e-6) {
            distinct.push(p);
        }
    }
    Ok((frame, distinct))
}

/// Outline of half the hole: `(radius, depth)`, from the axis at the surface to the axis at the bottom.
fn outline(hole: &HoleData, through_mm: f64) -> Result<Vec<DVec2>, KernelError> {
    let r = hole.diameter_mm * 0.5;
    if r <= 0.0 {
        return err("the hole needs a diameter above 0");
    }
    let mut pts = vec![DVec2::ZERO];
    let top = match hole.style {
        HoleStyle::Plain => {
            pts.push(DVec2::new(r, 0.0));
            0.0
        }
        HoleStyle::Counterbore { diameter_mm, depth_mm } => {
            if diameter_mm <= hole.diameter_mm || depth_mm <= 0.0 {
                return err("the counterbore must be wider than the hole and have a depth");
            }
            pts.extend([DVec2::new(diameter_mm * 0.5, 0.0), DVec2::new(diameter_mm * 0.5, depth_mm), DVec2::new(r, depth_mm)]);
            depth_mm
        }
        HoleStyle::Countersink { diameter_mm, angle_deg } => {
            if diameter_mm <= hole.diameter_mm || !(1.0..180.0).contains(&angle_deg) {
                return err("the countersink must be wider than the hole, with an angle between 1 and 180 degrees");
            }
            let depth = (diameter_mm * 0.5 - r) / (angle_deg * 0.5).to_radians().tan();
            pts.extend([DVec2::new(diameter_mm * 0.5, 0.0), DVec2::new(r, depth)]);
            depth
        }
    };
    let (depth, tip) = match hole.depth {
        HoleDepth::Through => (through_mm.max(top + 1.0), 0.0),
        HoleDepth::Blind { depth_mm, tip_angle_deg } => {
            if depth_mm <= top {
                return err("the hole must be deeper than its counterbore or countersink");
            }
            let tip = if (1.0..180.0).contains(&tip_angle_deg) { r / (tip_angle_deg * 0.5).to_radians().tan() } else { 0.0 };
            (depth_mm, tip)
        }
    };
    pts.push(DVec2::new(r, depth));
    pts.push(DVec2::new(0.0, depth + tip));
    Ok(pts)
}

/// The tools of a hole feature, for the parts in `targets`.
pub(crate) fn tools(hole: &HoleData, sketches: &HashMap<FeatureId, SketchData>, planes: &HashMap<FeatureId, PlaneFrame3>, targets: &[&Body]) -> Result<Vec<OcctShape>, KernelError> {
    let (frame, at) = positions(hole, sketches, planes)?;
    let down = if hole.flip { frame.normal } else { -frame.normal };
    // Past the far side of every target.
    let through = targets
        .iter()
        .filter_map(|b| b.3.bounds())
        .flat_map(|(lo, hi)| (0..8).map(move |i| DVec3::new([lo.x, hi.x][i & 1], [lo.y, hi.y][i >> 1 & 1], [lo.z, hi.z][i >> 2])))
        .map(|c| (c - frame.origin).dot(down))
        .fold(0.0_f64, f64::max)
        + 1.0;
    let pts = outline(hole, through)?;
    let segs: Vec<OcctWireSegC> = (0..pts.len()).map(|i| OcctWireSegC { kind: 0, p0: pts[i].to_array(), pmid: [0.0; 2], p1: pts[(i + 1) % pts.len()].to_array() }).collect();
    let wire = ExactClassifiedWire { wire_seg_offsets: vec![0, segs.len() as u32], parent_loop: vec![-1], segs };
    at.iter()
        .map(|&(p, number)| {
            let origin = frame.to_world(p);
            let half = PlaneFrame3 { origin, u_axis: frame.u_axis, v_axis: down, normal: frame.u_axis.cross(down) };
            let tags: Vec<u64> = (0..pts.len() as u64).map(|role| splitmix64(splitmix64(number + 1) ^ role)).collect();
            OcctShape::revolve_wire_named(half, &wire, origin, down, std::f64::consts::TAU, false, ProfileNaming { feature_id: hole.id, seg_tags: &tags })
        })
        .collect()
}

/// Joins tools that do not touch into one, so all holes are cut in one go.
pub(crate) fn batch(hole: &HoleData, tools: Vec<OcctShape>) -> Result<Vec<OcctShape>, KernelError> {
    let r = match hole.style {
        HoleStyle::Plain => hole.diameter_mm,
        HoleStyle::Counterbore { diameter_mm, .. } | HoleStyle::Countersink { diameter_mm, .. } => diameter_mm,
    };
    let centres: Vec<DVec3> = tools.iter().filter_map(|t| t.bounds()).map(|(a, b)| (a + b) * 0.5).collect();
    let apart = centres.iter().enumerate().all(|(i, a)| centres[..i].iter().all(|b| a.distance(*b) > r + 1e-3));
    if tools.len() > 1 && apart && centres.len() == tools.len() {
        return Ok(vec![OcctShape::make_compound(&tools.iter().collect::<Vec<_>>())?]);
    }
    Ok(tools)
}
