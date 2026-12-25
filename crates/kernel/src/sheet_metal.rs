//! Sheet metal: plates, folded strips and walls folded from edges. All sizes in mm; unfolding is
//! done on the finished solid (`csrc/occt_sheet.cpp`), so holes and cuts made later are included.

use std::collections::HashMap;

use inventia_math::{DVec2, DVec3, PlaneFrame3, SketchCurve};
use inventia_protocol::{FeatureId, SheetParams, SketchData};

use crate::KernelError;
use crate::occt_ffi::{OcctShape, OcctWireSegC, ProfileNaming, SheetEdge};
use crate::sketch_loops::{ExactClassifiedWire, curve_tag, splitmix64};

fn err<T>(msg: impl Into<String>) -> Result<T, KernelError> {
    Err(KernelError::Occt(msg.into()))
}

pub(crate) fn check(p: &SheetParams) -> Result<(), KernelError> {
    if p.thickness_mm <= 0.0 || p.radius_mm < 0.0 {
        return err("the sheet needs a thickness above 0 and a bend radius of at least 0");
    }
    if !(0.0..=1.0).contains(&p.k_factor) {
        return err("the K-factor must be between 0 and 1");
    }
    Ok(())
}

fn line(a: DVec2, b: DVec2) -> OcctWireSegC {
    OcctWireSegC { kind: 0, p0: a.to_array(), pmid: [0.0; 2], p1: b.to_array(), c2: [0.0; 2] }
}

fn arc(a: DVec2, mid: DVec2, b: DVec2) -> OcctWireSegC {
    OcctWireSegC { kind: 1, p0: a.to_array(), pmid: mid.to_array(), p1: b.to_array(), c2: [0.0; 2] }
}

fn prism(frame: PlaneFrame3, segs: Vec<(OcctWireSegC, u64)>, depth: f64, symmetric: bool, feature_id: u64) -> Result<OcctShape, KernelError> {
    let (segs, tags): (Vec<_>, Vec<_>) = segs.into_iter().filter(|(s, _)| DVec2::from_array(s.p0).distance(DVec2::from_array(s.p1)) > 1e-9).unzip();
    let wire = ExactClassifiedWire { wire_seg_offsets: vec![0, segs.len() as u32], parent_loop: vec![-1], segs };
    OcctShape::extrude_wire_named(frame, &wire, depth, symmetric, ProfileNaming { feature_id, seg_tags: &tags })
}

/// Points of an open chain of lines, in order, with the curve id of each line.
fn open_chain(sketch: &SketchData, ids: &[u32]) -> Result<(Vec<DVec2>, Vec<u32>), KernelError> {
    let mut left: Vec<(u32, DVec2, DVec2)> = Vec::new();
    for c in sketch.curves.iter().filter(|c| ids.contains(&c.id())) {
        let SketchCurve::Line { id, start_idx, end_idx } = *c else {
            return err("a contour flange follows straight lines only; its corners are rounded for you");
        };
        left.push((id, sketch.points[start_idx], sketch.points[end_idx]));
    }
    let near = |a: DVec2, b: DVec2| a.distance(b) < 1e-3;
    let ends = |p: DVec2| left.iter().filter(|l| near(l.1, p) || near(l.2, p)).count();
    let start = left.iter().position(|l| ends(l.1) == 1).map(|i| (i, false)).or_else(|| left.iter().position(|l| ends(l.2) == 1).map(|i| (i, true)));
    let Some((first, back)) = start else { return err("the lines form a closed loop; leave a gap where the sheet ends meet") };
    let (id, a, b) = left.remove(first);
    let (mut pts, mut order) = (if back { vec![b, a] } else { vec![a, b] }, vec![id]);
    while let Some(i) = left.iter().position(|l| near(l.1, pts[pts.len() - 1]) || near(l.2, pts[pts.len() - 1])) {
        let (id, a, b) = left.remove(i);
        pts.push(if near(a, pts[pts.len() - 1]) { b } else { a });
        order.push(id);
    }
    if !left.is_empty() {
        return err("the lines must form one open chain");
    }
    Ok((pts, order))
}

/// A strip `width` wide that follows open sketch lines, the thickness on the left of them.
pub(crate) fn contour(sketch: &SketchData, ids: &[u32], width: f64, symmetric: bool, flip: bool, p: &SheetParams, feature_id: u64) -> Result<OcctShape, KernelError> {
    check(p)?;
    if width.abs() < 1e-6 {
        return err("the width must not be 0");
    }
    let (mut pts, mut order) = open_chain(sketch, ids)?;
    if flip {
        pts.reverse();
        order.reverse();
    }
    let t = p.thickness_mm;
    let dirs: Vec<DVec2> = pts.windows(2).map(|w| (w[1] - w[0]).normalize_or_zero()).collect();
    // Both sides of the sheet: the lines themselves, and `t` to their left.
    let (mut right, mut left): (Vec<(OcctWireSegC, u64)>, Vec<(OcctWireSegC, u64)>) = (Vec::new(), Vec::new());
    let mut at = pts[0];
    let mut used = 0.0;
    for i in 0..dirs.len() {
        let (d, side) = (dirs[i], dirs[i].perp() * t);
        let tag = curve_tag(sketch, order[i]);
        let length = pts[i].distance(pts[i + 1]);
        let turn = if i + 1 < dirs.len() { d.perp_dot(dirs[i + 1]).atan2(d.dot(dirs[i + 1])) } else { 0.0 };
        if turn.abs() > std::f64::consts::PI - 1e-3 {
            return err("two lines fold straight back onto each other");
        }
        // Radius on the drawn side: the inner one when the sheet turns away from its thickness.
        let r = if turn > 0.0 { p.radius_mm + t } else { p.radius_mm };
        let setback = if turn.abs() < 1e-6 { 0.0 } else { r * (turn.abs() * 0.5).tan() };
        if used + setback > length + 1e-9 {
            return err(format!("a line of {length:.2} mm is too short for its bends; use a smaller radius"));
        }
        let end = pts[i + 1] - d * setback;
        right.push((line(at, end), tag));
        left.push((line(end + side, at + side), splitmix64(tag)));
        used = setback;
        at = end;
        if turn.abs() >= 1e-6 {
            let toward = d.perp() * turn.signum();
            let centre = end + toward * r;
            let on = |radius: f64, a: f64| centre + (d * a.sin() - toward * a.cos()) * radius;
            let (a, bend) = (turn.abs(), splitmix64(tag ^ curve_tag(sketch, order[i + 1])));
            let far = r - t * turn.signum();
            right.push((arc(on(r, 0.0), on(r, a * 0.5), on(r, a)), bend));
            if far > 1e-9 {
                left.push((arc(on(far, a), on(far, a * 0.5), on(far, 0.0)), splitmix64(bend)));
            }
            at = on(r, a);
        }
    }
    let end_side = dirs[dirs.len() - 1].perp() * t;
    let mut segs = right;
    segs.push((line(at, at + end_side), 1));
    segs.extend(left.into_iter().rev());
    segs.push((line(pts[0] + dirs[0].perp() * t, pts[0]), 2));
    prism(sketch.plane.frame(), segs, width, symmetric, feature_id)
}

pub(crate) struct Wall<'a> {
    pub length_mm: f64,
    pub angle_deg: f64,
    pub radius_mm: f64,
    pub gaps_mm: [f64; 2],
    pub inside: bool,
    pub flip: bool,
    pub id: FeatureId,
    /// Edge names, so walls keep their identity whatever order they are picked in.
    pub tags: &'a [u64],
}

/// Walls folded from `edges`: what to cut from the plate first, then what to add.
pub(crate) fn walls(edges: &[SheetEdge], w: &Wall) -> Result<(Vec<OcctShape>, Vec<OcctShape>), KernelError> {
    let angle = w.angle_deg.to_radians();
    if !(1.0..=180.0).contains(&w.angle_deg) {
        return err("the bend angle must be between 1 and 180 degrees");
    }
    if w.radius_mm < 0.0 || w.gaps_mm.iter().any(|g| *g < 0.0) {
        return err("the radius and the gaps must not be negative");
    }
    // Setback from the virtual corner of the outer faces to the start of the bend.
    let setback = |t: f64| (w.radius_mm + t) * (angle.min(std::f64::consts::FRAC_PI_2) * 0.5).tan();
    let (mut cuts, mut adds) = (Vec::new(), Vec::new());
    for (i, e) in edges.iter().enumerate() {
        let (t, r) = (e.thickness_mm, w.radius_mm);
        let flat = w.length_mm - setback(t);
        if flat <= 1e-6 {
            return err(format!("the wall must be longer than its bend, {:.2} mm", setback(t)));
        }
        let back = if w.inside { setback(t) } else { 0.0 };
        // Walls that share a corner and eat into the plate would run into each other there.
        let mut gaps = w.gaps_mm;
        let mut corner = [false; 2];
        if w.inside {
            for (k, end) in [e.p0, e.p1].into_iter().enumerate() {
                let meets = edges.iter().enumerate().any(|(j, o)| j != i && (o.p0.distance(end) < 1e-3 || o.p1.distance(end) < 1e-3));
                if meets {
                    gaps[k] = gaps[k].max(back + 0.1);
                    corner[k] = true;
                }
            }
        }
        let along = (e.p1 - e.p0).normalize();
        let width = e.p0.distance(e.p1) - gaps[0] - gaps[1];
        if width <= 1e-6 {
            return err("the gaps leave no wall");
        }
        let (n, base) = if w.flip { (-e.normal, e.p0 - e.normal * t) } else { (e.normal, e.p0) };
        // Section plane: x away from the plate, y towards the side the wall folds to.
        let section = |from: f64| {
            let z = e.outward.cross(n);
            (PlaneFrame3 { origin: base + along * from, u_axis: e.outward, v_axis: n, normal: z }, z.dot(along).signum())
        };
        let (frame, dir) = section(gaps[0]);
        let on = |radius: f64, a: f64| DVec2::new(radius * a.sin() - back, r - radius * a.cos());
        let out = DVec2::new(angle.cos(), angle.sin()) * flat;
        let tag = |role: u64| splitmix64(w.tags.get(i).copied().unwrap_or(i as u64) ^ splitmix64(role));
        let (ri, ro) = (r, r + t);
        let mut segs = vec![(line(on(ro, 0.0), on(ri, 0.0)), tag(1))];
        if ri > 1e-9 {
            segs.push((arc(on(ri, 0.0), on(ri, angle * 0.5), on(ri, angle)), tag(2)));
        }
        segs.push((line(on(ri, angle), on(ri, angle) + out), tag(3)));
        segs.push((line(on(ri, angle) + out, on(ro, angle) + out), tag(4)));
        segs.push((line(on(ro, angle) + out, on(ro, angle)), tag(5)));
        segs.push((arc(on(ro, angle), on(ro, angle * 0.5), on(ro, 0.0)), tag(6)));
        adds.push(prism(frame, segs, width * dir, false, w.id)?);

        let mut cut = |from: f64, len: f64, depth: f64, role: u64| -> Result<(), KernelError> {
            let (f, dir) = section(from);
            let c = [DVec2::new(-depth, 0.0), DVec2::new(1.0, 0.0), DVec2::new(1.0, -t), DVec2::new(-depth, -t)];
            cuts.push(prism(f, (0..4).map(|k| (line(c[k], c[(k + 1) % 4]), tag(role + k as u64))).collect(), len * dir, false, w.id)?);
            Ok(())
        };
        if back > 0.0 {
            // At a shared corner the whole corner goes, whichever wall reaches it.
            let (from, to) = (if corner[0] { 0.0 } else { gaps[0] }, if corner[1] { 0.0 } else { gaps[1] });
            cut(from, e.p0.distance(e.p1) - from - to, back, 10)?;
        }
        // Relief slots beside a wall narrower than its edge, so the plate does not tear.
        for k in 0..2 {
            let slot = t.min(gaps[k]);
            if w.gaps_mm[k] > 1e-6 && !corner[k] {
                let from = if k == 0 { gaps[0] - slot } else { gaps[0] + width };
                cut(from, slot, back + t, 20 + 10 * k as u64)?;
            }
        }
    }
    Ok((cuts, adds))
}

/// Curves of a sketch a contour follows.
pub(crate) fn sketch<'a>(sketches: &'a HashMap<FeatureId, SketchData>, id: FeatureId) -> Result<&'a SketchData, KernelError> {
    sketches.get(&id).ok_or(KernelError::MissingSketch(id))
}

/// Where a flat pattern is laid out: beside the folded part, level with its lowest point.
pub(crate) fn beside(folded: &OcctShape, flat: &OcctShape) -> DVec3 {
    match (folded.bounds(), flat.bounds()) {
        (Some((lo, hi)), Some((flo, fhi))) => DVec3::new(hi.x + 20.0 - flo.x, (lo.y + hi.y - flo.y - fhi.y) * 0.5, lo.z - flo.z),
        _ => DVec3::ZERO,
    }
}
