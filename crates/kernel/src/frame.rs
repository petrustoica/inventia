//! Frames: one member per straight line, trimmed where members meet.

use std::collections::HashMap;

use inventia_math::{DVec2, DVec3, PlaneFrame3, SketchCurve};
use inventia_protocol::{BeamInfo, ExtrudeMode, FeatureId, FrameCorner, FrameData, FrameProfile, PartInfo, SketchData};

use crate::KernelError;
use crate::memo::PartIds;
use crate::occt_ffi::{OcctShape, OcctWireSegC, ProfileNaming};
use crate::sketch_loops::{ExactClassifiedWire, curve_tag, splitmix64};
use crate::solid_ops::{Body, PART_COLORS};

const TOUCH_MM: f64 = 1e-3;

fn err<T>(msg: impl Into<String>) -> Result<T, KernelError> {
    Err(KernelError::Occt(msg.into()))
}

struct Member {
    a: DVec3,
    b: DVec3,
    /// Number that stays with the line the member runs along.
    slot: u32,
}

impl Member {
    fn dir(&self) -> DVec3 {
        (self.b - self.a).normalize()
    }
    fn end(&self, e: usize) -> DVec3 {
        [self.a, self.b][e]
    }
    /// From end `e` into the member.
    fn inward(&self, e: usize) -> DVec3 {
        if e == 0 { self.dir() } else { -self.dir() }
    }
}

/// What happens to one end of a member.
#[derive(Clone, Copy, Default)]
struct End {
    /// Extra length before trimming.
    extend: f64,
    /// Normal of the cut through the end point, towards the part that stays.
    miter: Option<DVec3>,
    angle_deg: f64,
}

fn members(f: &FrameData, sketches: &HashMap<FeatureId, SketchData>, bodies: &[Body]) -> Result<Vec<Member>, KernelError> {
    let mut out: Vec<Member> = Vec::new();
    let slot = |key: u64| (splitmix64(key) as u32) | 0x8000_0000;
    let mut add = |a: DVec3, b: DVec3, slot: u32| {
        let same = |m: &Member| (m.a.distance(a) < TOUCH_MM && m.b.distance(b) < TOUCH_MM) || (m.a.distance(b) < TOUCH_MM && m.b.distance(a) < TOUCH_MM);
        if a.distance(b) > TOUCH_MM && !out.iter().any(same) {
            out.push(Member { a, b, slot });
        }
    };
    for p in &f.paths {
        if p.sketch_id != 0 {
            let sk = sketches.get(&p.sketch_id).ok_or(KernelError::MissingSketch(p.sketch_id))?;
            let ids = crate::surfacing::sketch_curve_ids(sk, &p.curve_ids)?;
            let frame = sk.plane.frame();
            for c in sk.curves.iter().filter(|c| ids.contains(&c.id())) {
                let SketchCurve::Line { id, start_idx, end_idx } = *c else { return err(format!("curve {} of sketch '{}' is not straight; frame members follow straight lines", c.id(), sk.name)) };
                add(frame.to_world(sk.points[start_idx]), frame.to_world(sk.points[end_idx]), slot(curve_tag(sk, id)));
            }
        }
        let mut refs = p.edges.clone();
        for e in crate::refs::resolve_edges(bodies, &mut refs)?.edges {
            let Some(b) = bodies.iter().find(|b| b.0 == e.part_id) else { continue };
            let mesh = b.3.tessellate_shared(0.2, 0.5)?;
            let Some(line) = mesh.edges.iter().find(|m| m.local_edge_index == e.local_edge_index) else { continue };
            if line.points_mm.len() != 2 {
                return err("frame members follow straight edges only");
            }
            let at = |i: usize| DVec3::from_array(line.points_mm[i].map(f64::from));
            add(at(0), at(1), slot(e.pin.key));
        }
    }
    for (i, l) in f.lines_mm.iter().enumerate() {
        add(DVec3::from_array(l[0]), DVec3::from_array(l[1]), slot(i as u64));
    }
    if out.is_empty() { err("it has no lines to run along; pick a sketch or edges") } else { Ok(out) }
}

/// Outline of the profile around its centre; with `solid`, without what is hollow or open.
fn section(p: &FrameProfile, solid: bool) -> ExactClassifiedWire {
    let (w, h) = p.size();
    let mut segs: Vec<OcctWireSegC> = Vec::new();
    let (mut offsets, mut parents) = (vec![0u32], Vec::new());
    let mut close = |segs: &[OcctWireSegC], parent: i32| {
        offsets.push(segs.len() as u32);
        parents.push(parent);
    };
    let poly = |segs: &mut Vec<OcctWireSegC>, pts: &[[f64; 2]]| {
        for i in 0..pts.len() {
            segs.push(OcctWireSegC { kind: 0, p0: pts[i], pmid: [0.0; 2], p1: pts[(i + 1) % pts.len()], c2: [0.0; 2] });
        }
    };
    let rounded = |segs: &mut Vec<OcctWireSegC>, w: f64, h: f64, r: f64| {
        let (x, y) = (w * 0.5, h * 0.5);
        if r < 1e-6 {
            return poly(segs, &[[-x, -y], [x, -y], [x, y], [-x, y]]);
        }
        let q = r * std::f64::consts::FRAC_1_SQRT_2;
        // Corner centres, counter-clockwise from the lower right.
        for (c, from, to) in [
            (DVec2::new(x - r, r - y), DVec2::new(0.0, -r), DVec2::new(r, 0.0)),
            (DVec2::new(x - r, y - r), DVec2::new(r, 0.0), DVec2::new(0.0, r)),
            (DVec2::new(r - x, y - r), DVec2::new(0.0, r), DVec2::new(-r, 0.0)),
            (DVec2::new(r - x, r - y), DVec2::new(-r, 0.0), DVec2::new(0.0, -r)),
        ] {
            let mid = (from + to).normalize() * (q * std::f64::consts::SQRT_2);
            segs.push(OcctWireSegC { kind: 1, p0: (c + from).to_array(), pmid: (c + mid).to_array(), p1: (c + to).to_array(), c2: [0.0; 2] });
            let next = c + to + to.perp().normalize() * (if to.x.abs() > 0.5 * r { h } else { w } - 2.0 * r);
            segs.push(OcctWireSegC { kind: 0, p0: (c + to).to_array(), pmid: [0.0; 2], p1: next.to_array(), c2: [0.0; 2] });
        }
    };
    let circle = |segs: &mut Vec<OcctWireSegC>, r: f64, hole: bool| segs.push(OcctWireSegC { kind: 2, p0: [0.0; 2], pmid: [r, f64::from(u8::from(hole))], p1: [0.0; 2], c2: [0.0; 2] });
    let (x, y) = (w * 0.5, h * 0.5);
    match *p {
        FrameProfile::RectTube { wall_mm, radius_mm, .. } => {
            rounded(&mut segs, w, h, radius_mm);
            close(&segs, -1);
            if !solid {
                let outer = segs.len();
                rounded(&mut segs, w - 2.0 * wall_mm, h - 2.0 * wall_mm, (radius_mm - wall_mm).max(0.0));
                // Holes run clockwise.
                segs[outer..].reverse();
                for s in &mut segs[outer..] {
                    std::mem::swap(&mut s.p0, &mut s.p1);
                }
                close(&segs, 0);
            }
        }
        FrameProfile::RoundTube { wall_mm, .. } => {
            circle(&mut segs, x, false);
            close(&segs, -1);
            if !solid {
                circle(&mut segs, x - wall_mm, true);
                close(&segs, 0);
            }
        }
        FrameProfile::Round { .. } => {
            circle(&mut segs, x, false);
            close(&segs, -1);
        }
        FrameProfile::Angle { t_mm: t, .. } if !solid => {
            poly(&mut segs, &[[-x, -y], [x, -y], [x, t - y], [t - x, t - y], [t - x, y], [-x, y]]);
            close(&segs, -1);
        }
        FrameProfile::Channel { web_mm: s, flange_mm: t, .. } if !solid => {
            poly(&mut segs, &[[-x, -y], [x, -y], [x, t - y], [s - x, t - y], [s - x, y - t], [x, y - t], [x, y], [-x, y]]);
            close(&segs, -1);
        }
        FrameProfile::IBeam { web_mm, flange_mm: t, .. } if !solid => {
            let s = web_mm * 0.5;
            poly(&mut segs, &[[-x, -y], [x, -y], [x, t - y], [s, t - y], [s, y - t], [x, y - t], [x, y], [-x, y], [-x, y - t], [-s, y - t], [-s, t - y], [-x, t - y]]);
            close(&segs, -1);
        }
        _ => {
            poly(&mut segs, &[[-x, -y], [x, -y], [x, y], [-x, y]]);
            close(&segs, -1);
        }
    }
    ExactClassifiedWire { segs, wire_seg_offsets: offsets, parent_loop: parents }
}

/// Profile plane at the start of a member: `v` is up (+Y for a vertical member), then turned.
fn profile_frame(m: &Member, rotation_deg: f64) -> PlaneFrame3 {
    let d = m.dir();
    let up = if d.z.abs() > 0.999 { DVec3::Y } else { DVec3::Z };
    let v = (up - d * up.dot(d)).normalize();
    let turn = glam::DQuat::from_axis_angle(d, rotation_deg.to_radians());
    let v = turn * v;
    PlaneFrame3 { origin: m.a, u_axis: v.cross(d), v_axis: v, normal: d }
}

/// Half the size of a member's profile along `dir`.
fn half_along(f: &PlaneFrame3, p: &FrameProfile, dir: DVec3) -> f64 {
    let (w, h) = p.size();
    if matches!(p, FrameProfile::RoundTube { .. } | FrameProfile::Round { .. }) {
        return w * 0.5 * (1.0 - f.normal.dot(dir).powi(2)).max(0.0).sqrt();
    }
    (f.u_axis.dot(dir).abs() * w + f.v_axis.dot(dir).abs() * h) * 0.5
}

/// Builds the members as parts of their own and records their cut-list entries.
pub(crate) fn apply(bodies: &mut Vec<Body>, f: &FrameData, sketches: &HashMap<FeatureId, SketchData>, info: &mut HashMap<u32, PartInfo>, part_ids: &mut PartIds) -> Result<(), KernelError> {
    for (part, m) in build(f, sketches, bodies, info)? {
        let id = part_ids.next_for(m);
        bodies.push((id, format!("{} {id}", f.profile.label()), PART_COLORS[0], part.0));
        info.insert(id, PartInfo { beam: Some(part.1), ..Default::default() });
    }
    Ok(())
}

pub(crate) fn build(f: &FrameData, sketches: &HashMap<FeatureId, SketchData>, bodies: &[Body], info: &HashMap<u32, PartInfo>) -> Result<Vec<((OcctShape, BeamInfo), u32)>, KernelError> {
    if let Some(p) = f.profile.problem() {
        return err(p);
    }
    let ms = members(f, sketches, bodies)?;
    let frames: Vec<PlaneFrame3> = ms.iter().map(|m| profile_frame(m, f.rotation_deg)).collect();
    let (w, h) = f.profile.size();
    let radius = w.hypot(h) * 0.5;

    let mut ends = vec![[End::default(); 2]; ms.len()];
    // Members whose solid cross-section is taken out of a member: `(trimmed, by)`.
    let mut trims: Vec<(usize, usize)> = Vec::new();
    // Ends inside a member of an earlier frame: `(member, body)`. They stop at its wall.
    let mut onto: Vec<(usize, usize)> = Vec::new();
    let mut seen: Vec<DVec3> = Vec::new();
    for (j, b) in bodies.iter().enumerate().filter(|_| f.corner != FrameCorner::None) {
        let Some(beam) = info.get(&b.0).and_then(|i| i.beam.as_ref()) else { continue };
        let Some((lo, hi)) = b.3.bounds() else { continue };
        for (i, m) in ms.iter().enumerate() {
            let lean = DVec3::from_array(beam.dir).angle_between(m.dir());
            for e in 0..2 {
                let p = m.end(e);
                if lean.sin() > 1e-3 && p.cmpgt(lo + TOUCH_MM).all() && p.cmplt(hi - TOUCH_MM).all() {
                    // So far that the whole end reaches the other one's middle.
                    ends[i][e] = End { extend: radius / lean.tan().abs(), miter: None, angle_deg: (90.0 - lean.to_degrees()).abs() };
                    onto.push((i, j));
                    seen.push(p);
                }
            }
        }
    }
    for m in &ms {
        for e in 0..2 {
            let node = m.end(e);
            if f.corner == FrameCorner::None || seen.iter().any(|s| s.distance(node) < TOUCH_MM) {
                continue;
            }
            seen.push(node);
            let here: Vec<(usize, usize)> = (0..ms.len()).flat_map(|j| [(j, 0), (j, 1)]).filter(|&(j, k)| ms[j].end(k).distance(node) < TOUCH_MM).collect();
            let dir = |(j, k): (usize, usize)| ms[j].inward(k);
            // Members that pass through this point without ending here.
            let passing: Vec<usize> = (0..ms.len())
                .filter(|&j| {
                    let along = (node - ms[j].a).dot(ms[j].dir());
                    along > TOUCH_MM && along < ms[j].a.distance(ms[j].b) - TOUCH_MM && (ms[j].a + ms[j].dir() * along).distance(node) < TOUCH_MM
                })
                .collect();
            let mut main: Vec<(usize, usize)> = Vec::new();
            if passing.is_empty() {
                let angled = |x: (usize, usize), y: (usize, usize)| dir(x).cross(dir(y)).length() > 1e-3;
                let pair = here.iter().enumerate().find_map(|(n, &x)| here[n + 1..].iter().find(|&&y| angled(x, y)).map(|&y| (x, y)));
                match (pair, f.corner) {
                    (Some((x, y)), FrameCorner::Miter) => {
                        let half = dir(x).angle_between(dir(y)) * 0.5;
                        for (me, other) in [(x, y), (y, x)] {
                            ends[me.0][me.1] = End {
                                extend: radius / half.tan() + 1.0,
                                miter: Some((dir(me) - dir(other)).normalize()),
                                angle_deg: 90.0 - half.to_degrees(),
                            };
                        }
                        main = vec![x, y];
                    }
                    (Some((x, y)), _) => {
                        ends[x.0][x.1].extend = half_along(&frames[y.0], &f.profile, dir(x));
                        main = vec![x];
                    }
                    (None, _) => {}
                }
            }
            for &x in here.iter().filter(|x| !main.contains(x)) {
                let by: Vec<usize> = main.iter().map(|m| m.0).chain(passing.iter().copied()).filter(|&j| ms[j].dir().cross(ms[x.0].dir()).length() > 1e-3).collect();
                if let Some(&j) = by.first() {
                    let lean = ms[j].dir().angle_between(ms[x.0].dir());
                    ends[x.0][x.1] = End { extend: 2.0 * radius / lean.sin().max(0.1), miter: None, angle_deg: (90.0 - lean.to_degrees()).abs() };
                    trims.extend(by.into_iter().map(|j| (x.0, j)));
                }
            }
        }
    }

    let tags = |slot: u32, role: u64, n: usize| (1..=n as u64).map(|k| splitmix64(u64::from(slot) << 16 | role << 8 | k)).collect::<Vec<u64>>();
    // A member cut to length at its mitres, hollow or filled.
    let stock = |i: usize, solid: bool| -> Result<OcctShape, KernelError> {
        let (m, wire) = (&ms[i], section(&f.profile, solid));
        let (s, e) = (ends[i][0], ends[i][1]);
        let start = PlaneFrame3 { origin: m.a - m.dir() * s.extend, ..frames[i] };
        let mut shape = OcctShape::extrude_wire_named(start, &wire, m.a.distance(m.b) + s.extend + e.extend, false, ProfileNaming { feature_id: f.id, seg_tags: &tags(m.slot, 0, wire.segs.len()) })?;
        for (k, end) in ends[i].iter().enumerate() {
            let Some(n) = end.miter else { continue };
            let size = 4.0 * (end.extend + radius) + 10.0;
            let c = size * 0.5;
            let mut square = Vec::new();
            for (p, q) in [([-c, -c], [c, -c]), ([c, -c], [c, c]), ([c, c], [-c, c]), ([-c, c], [-c, -c])] {
                square.push(OcctWireSegC { kind: 0, p0: p, pmid: [0.0; 2], p1: q, c2: [0.0; 2] });
            }
            let block = ExactClassifiedWire { segs: square, wire_seg_offsets: vec![0, 4], parent_loop: vec![-1] };
            let cut = PlaneFrame3::from_origin_normal(m.end(k), -n);
            let tool = OcctShape::extrude_wire_named(cut, &block, size, false, ProfileNaming { feature_id: f.id, seg_tags: &tags(m.slot, k as u64 + 1, 4) })?;
            shape = shape.combine(&tool, ExtrudeMode::Remove)?;
        }
        Ok(shape)
    };

    let mut out = Vec::with_capacity(ms.len());
    for (i, m) in ms.iter().enumerate() {
        let mut shape = stock(i, false)?;
        let mut tools = trims.iter().filter(|t| t.0 == i).map(|t| stock(t.1, true)).collect::<Result<Vec<_>, _>>()?;
        tools.extend(onto.iter().filter(|t| t.0 == i).map(|t| bodies[t.1].3.clone()));
        for tool in &tools {
            shape = shape.combine(tool, ExtrudeMode::Remove)?;
            // What sticks out on the far side falls away.
            let mut best: Option<(f64, OcctShape)> = None;
            for piece in shape.explode_solids()? {
                let v = piece.compute_mass_props()?.volume_mm3;
                if best.as_ref().is_none_or(|b| v > b.0) {
                    best = Some((v, piece));
                }
            }
            match best {
                Some((_, piece)) => shape = piece,
                None => return err("a member is completely inside another one"),
            }
        }
        let mesh = shape.tessellate_shared(0.15, 0.25)?;
        let along = mesh.positions_mm.iter().map(|p| DVec3::from_array(p.map(f64::from)).dot(m.dir()));
        let (lo, hi) = along.fold((f64::MAX, f64::MIN), |(lo, hi), t| (lo.min(t), hi.max(t)));
        let length_mm = ((hi - lo) * 100.0).round() / 100.0;
        let round = |a: f64| (a * 100.0).round() / 100.0;
        let beam = BeamInfo { profile: f.profile.label(), length_mm, end_angles_deg: [round(ends[i][0].angle_deg), round(ends[i][1].angle_deg)], dir: m.dir().to_array() };
        out.push(((shape, beam), m.slot));
    }
    Ok(out)
}
