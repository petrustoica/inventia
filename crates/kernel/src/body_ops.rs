//! Whole parts: hollowing, moving, copying, deleting, and patterns of parts and features.

use std::collections::HashMap;

use inventia_math::{DVec3, DatumPlane, PlaneFrame3};
use inventia_protocol::{BodyData, BodyOp, ExtrudeMode, FeatureId, MAX_PATTERN, PartId, PartInfo, RevolveAxis, SketchData};

use crate::KernelError;
use crate::memo::PartIds;
use crate::occt_ffi::OcctShape;
use crate::script_ops::euler_xyz;
use crate::solid_ops::{Body, apply_tools, position, resolve_revolve_axis};

/// The bodies a feature added or cut, and into what: what a pattern repeats.
#[derive(Clone)]
pub struct Tools {
    pub shapes: Vec<OcctShape>,
    pub mode: ExtrudeMode,
    pub targets: Vec<PartId>,
    pub merge_all: bool,
}

pub type ToolsOf = HashMap<FeatureId, Tools>;

/// A turn about a line, then a shift: `(translation, rotation)` as [`OcctShape::transform`] takes them.
#[derive(Clone, Copy)]
struct Place(DVec3, DVec3);

impl Place {
    fn new((origin, dir): (DVec3, DVec3), angle_rad: f64, by: DVec3) -> Self {
        let (s, c) = angle_rad.sin_cos();
        let (x, y, z, k) = (dir.x, dir.y, dir.z, 1.0 - c);
        let r = [[c + x * x * k, x * y * k - z * s, x * z * k + y * s], [y * x * k + z * s, c + y * y * k, y * z * k - x * s], [z * x * k - y * s, z * y * k + x * s, c + z * z * k]];
        let turned = DVec3::from_array(r.map(|row| DVec3::from_array(row).dot(origin)));
        Self(origin - turned + by, if angle_rad == 0.0 { DVec3::ZERO } else { euler_xyz(&r) })
    }
}

fn err<T>(msg: impl Into<String>) -> Result<T, KernelError> {
    Err(KernelError::Occt(msg.into()))
}

fn some_parts(parts: &[PartId], what: &str) -> Result<(), KernelError> {
    if parts.is_empty() { err(format!("pick the parts to {what}")) } else { Ok(()) }
}

/// Every place but the original's own.
fn places(op: &BodyOp, sketches: &HashMap<FeatureId, SketchData>) -> Result<Vec<Place>, KernelError> {
    let line = |a: &RevolveAxis| resolve_revolve_axis(a, &PlaneFrame3::from_datum(DatumPlane::Top), sketches);
    let still = (DVec3::ZERO, DVec3::Z);
    match op {
        BodyOp::Linear { axis, spacing_mm, count, axis2, spacing2_mm, count2, .. } => {
            let second = axis2.as_ref().map(|a| Ok::<_, KernelError>((line(a)?.1 * *spacing2_mm, *count2))).transpose()?;
            let (step2, count2) = second.unwrap_or((DVec3::ZERO, 1));
            check_count(count.saturating_mul(count2))?;
            if (*count > 1 && spacing_mm.abs() < 1e-6) || (count2 > 1 && step2.length() < 1e-6) {
                return err("the spacing must not be 0");
            }
            let step = line(axis)?.1 * *spacing_mm;
            Ok((0..count2).flat_map(|j| (0..*count).map(move |i| (i, j))).skip(1).map(|(i, j)| Place::new(still, 0.0, step * f64::from(i) + step2 * f64::from(j))).collect())
        }
        BodyOp::Circular { axis, angle_deg, count, .. } => {
            check_count(*count)?;
            if angle_deg.abs() < 1e-6 {
                return err("the angle must not be 0");
            }
            let full = angle_deg.abs() >= 360.0 - 1e-6;
            let step = if full { 360f64.copysign(*angle_deg) / f64::from(*count) } else { angle_deg / f64::from(*count - 1) };
            let axis = line(axis)?;
            Ok((1..*count).map(|i| Place::new(axis, (step * f64::from(i)).to_radians(), DVec3::ZERO)).collect())
        }
        _ => Ok(Vec::new()),
    }
}

fn check_count(n: u32) -> Result<(), KernelError> {
    match n {
        0 | 1 => err("a pattern needs a count of 2 or more"),
        n if n > MAX_PATTERN => err(format!("a pattern makes at most {MAX_PATTERN} copies")),
        _ => Ok(()),
    }
}

/// What a feature changes besides the bodies.
pub(crate) struct Notes<'a> {
    pub info: &'a mut HashMap<PartId, PartInfo>,
    /// New part -> the part it was copied from.
    pub copies: &'a mut HashMap<PartId, PartId>,
    pub part_ids: &'a mut PartIds,
}

/// Copies of features as `(tools, what to do with them)`, one entry a feature.
pub(crate) fn repeated(op: &BodyOp, id: FeatureId, sketches: &HashMap<FeatureId, SketchData>, tools: &ToolsOf) -> Result<Vec<Tools>, KernelError> {
    let places = places(op, sketches)?;
    op.features()
        .iter()
        .map(|f| {
            let t = tools.get(f).ok_or_else(|| {
                KernelError::Occt(format!("feature {f} cannot be repeated: only earlier features that add or cut material can (Extrude, Revolve, Sweep, Loft, Hole, Script)"))
            })?;
            let mut shapes = Vec::with_capacity(places.len() * t.shapes.len());
            for (i, p) in places.iter().enumerate() {
                for s in &t.shapes {
                    shapes.push(s.copied(p.0, p.1, mark(id, i))?);
                }
            }
            Ok(Tools { shapes, ..t.clone() })
        })
        .collect()
}

fn mark(id: FeatureId, i: usize) -> u64 {
    id.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(i as u64)
}

pub(crate) fn apply(bodies: &mut Vec<Body>, b: &BodyData, sketches: &HashMap<FeatureId, SketchData>, tools: &ToolsOf, hidden: &dyn Fn(PartId) -> bool, notes: Notes) -> Result<(), KernelError> {
    let mut copy = |bodies: &mut Vec<Body>, from: usize, shape: OcctShape| {
        let (id, color) = (notes.part_ids.next(), bodies[from].2);
        // "Leg (2)", "Leg (3)" ... also for a copy of a copy.
        let of = &bodies[from].1;
        let stem = of.rsplit_once(" (").filter(|(_, n)| n.strip_suffix(')').is_some_and(|n| n.parse::<u32>().is_ok())).map_or(of.as_str(), |(s, _)| s);
        let n = (2..).find(|n| !bodies.iter().any(|b| b.1 == format!("{stem} ({n})"))).unwrap_or(2);
        if let Some(i) = notes.info.get(&bodies[from].0).cloned() {
            notes.info.insert(id, i);
        }
        notes.copies.insert(id, bodies[from].0);
        bodies.push((id, format!("{stem} ({n})"), color, shape));
    };
    match &b.op {
        BodyOp::Shell { part_id, faces, thickness_mm, outside } => {
            let i = position(bodies, *part_id)?;
            if !(*thickness_mm > 1e-3) {
                return err("the wall must be thicker than 0");
            }
            if faces.iter().any(|f| f.part_id != *part_id) {
                return err("the open faces must belong to the part");
            }
            if !bodies[i].3.has_solid() {
                return err("only a solid can be hollowed out; give a surface its thickness with Thicken");
            }
            let open: Vec<u32> = faces.iter().map(|f| f.face_id % 10_000).collect();
            bodies[i].3 = bodies[i].3.shell(&open, *thickness_mm, *outside, b.id)?;
        }
        BodyOp::Move { parts, by_mm, axis, angle_deg, copy: keep } => {
            some_parts(parts, if *keep { "copy" } else { "move" })?;
            let axis = resolve_revolve_axis(axis, &PlaneFrame3::from_datum(DatumPlane::Top), sketches)?;
            let p = Place::new(axis, angle_deg.to_radians(), DVec3::from_array(*by_mm));
            for &id in parts {
                let i = position(bodies, id)?;
                if *keep {
                    let shape = bodies[i].3.copied(p.0, p.1, mark(b.id, 0))?;
                    copy(bodies, i, shape);
                } else {
                    bodies[i].3 = bodies[i].3.transform(p.0, p.1)?;
                }
            }
        }
        BodyOp::Delete { parts } => {
            some_parts(parts, "delete")?;
            for &id in parts {
                position(bodies, id)?;
            }
            bodies.retain(|b| !parts.contains(&b.0));
        }
        BodyOp::Linear { parts, features, join, .. } | BodyOp::Circular { parts, features, join, .. } => {
            if parts.is_empty() && features.is_empty() {
                return err("pick the parts or features to repeat");
            }
            for &id in parts {
                let i = position(bodies, id)?;
                let mut made = Vec::new();
                for (k, p) in places(&b.op, sketches)?.iter().enumerate() {
                    made.push(bodies[i].3.copied(p.0, p.1, mark(b.id, k))?);
                }
                if !*join {
                    made.into_iter().for_each(|s| copy(bodies, i, s));
                    continue;
                }
                // Copies that touch nothing stay parts of their own.
                let mut pieces = bodies[i].3.join_all(&made.iter().collect::<Vec<_>>())?.explode_bodies()?;
                if !pieces.is_empty() {
                    bodies[i].3 = pieces.remove(0);
                }
                pieces.into_iter().for_each(|s| copy(bodies, i, s));
            }
            for t in repeated(&b.op, b.id, sketches, tools)? {
                apply_tools(bodies, t.shapes, (t.mode, &t.targets, t.merge_all), hidden, notes.part_ids)?;
            }
        }
    }
    Ok(())
}
