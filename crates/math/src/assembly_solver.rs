#![forbid(unsafe_code)]

//! Assembly mates: data model (mates, connector frames, topology anchors) and the 6-DOF
//! assembly solver.
//!
//! # Solver design
//!
//! Every non-grounded instance carries a pose `(t, q)` (translation in mm, unit quaternion).
//! `AssemblyInstance::rotation_deg` (XYZ Euler, degrees) is only a wire format: it is converted
//! to a quaternion once at the input and back at the output, choosing the Euler triple that is
//! closest to the input triple (no 180 degree Euler flips, no 360 degree wraps). Instances whose
//! pose did not change keep their exact input values.
//!
//! Mates and movement relations are residual blocks; the solver is a damped Gauss-Newton
//! (Levenberg) least-squares solve over the 6 local parameters `(omega, v)` of every moving
//! instance. The Levenberg step `(J^T J + mu I) d = -J^T r` never has a component in the null
//! space of `J`, so degrees of freedom the mates leave free are not touched: the solve is a
//! minimal-motion solve warm-started from the current poses (the previous solution).
//!
//! What a person drags on screen is moved by [`drag_assembly`]. Instances that are put somewhere by
//! a request (`dragged`) are solved in phases: (A) dragged instances are pinned exactly where the caller put them and
//! the rest solves around them; if that is infeasible (the dragged pose violates mates to
//! grounded/pinned geometry), (B) the dragged instances become soft targets (origin dominant)
//! and everything settles to the closest feasible configuration, followed by (C) a polish pass
//! without the soft targets. Results that do not converge or contain non-finite values are
//! rejected and the previous poses are kept.

use glam::{DMat3, DQuat, DVec3, EulerRot};
use serde::{Deserialize, Serialize};

mod drag;
pub use crate::mate_frame::MateFrame;
pub use drag::{DragPull, drag_assembly};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AssemblyMateKind {
    Fastened,
    Revolute,
    Slider,
    Cylindrical,
    Planar,
    Parallel,
    /// The two points stay together, every turn is free (a ball in its socket).
    Ball,
}

// ---------------------------------------------------------------------------------------------
// Topology anchors
// ---------------------------------------------------------------------------------------------

/// Which topological feature a mate reference is attached to. Resolution rules live in
/// `inventia_protocol::mate_anchor` (they need the part's B-Rep mesh descriptors).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MateAnchorKind {
    /// Center of a face (planar: center of the face's 2D bounding box in its canonical basis;
    /// other surfaces: vertex average). z = face normal.
    #[default]
    FaceCenter,
    /// Point on a planar face at relative coordinates `param = [u, v]` (0..1) of the face's 2D
    /// bounding box in its canonical in-plane basis. z = face normal.
    PlanarFacePoint,
    /// Point on a cylinder axis at relative axial position `param[0]` (0 = start, 1 = end of the
    /// face's axial extent along the canonical axis direction). z = axis.
    CylinderAxis,
    /// Center of a circular (full or partial) edge. z = circle normal.
    CircularEdgeCenter,
    /// Arc-length midpoint of an edge.
    EdgeMidpoint,
    /// End point of an edge (`param[0]` = 0 start, 1 end; re-resolved by continuity).
    EdgeEndpoint,
    /// Fixed in the part's own coordinate system: the frame is `fallback`, whatever the geometry
    /// does. Used by mate references placed on the Part Studio origin.
    PartFrame,
}

/// Geometric signature of the anchored entity, refreshed on every successful resolution. Used
/// to sanity-check persistent ids (kernel face/edge ids are canonical sort indices and may shift
/// when topology is added or removed) and to re-find the entity by proximity.
#[derive(Copy, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MateAnchorSignature {
    /// 0 unknown, 1 plane, 2 cylinder, 3 other face, 10 straight edge, 11 circular edge,
    /// 12 other edge.
    pub surface: u8,
    /// Reference point (face bbox center / axis point / circle center / edge midpoint), part
    /// local, mm.
    pub ref_point_mm: [f64; 3],
    /// Reference direction (face normal / canonical axis / circle normal / edge direction).
    pub dir: [f64; 3],
    pub radius_mm: f64,
    /// Area (faces, mm^2) or length (edges, mm).
    pub size: f64,
}

/// Persistent attachment of a mate reference to part topology. The connector frame is
/// re-derived from the current part geometry on every rebuild; `fallback` is the last
/// successfully resolved frame (part-local) and is kept when the topology disappears.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MateAnchor {
    pub part_id: u32,
    pub kind: MateAnchorKind,
    #[serde(default)]
    pub face_id: u32,
    #[serde(default)]
    pub edge_id: u32,
    #[serde(default)]
    pub local_edge_index: u32,
    #[serde(default)]
    pub param: [f64; 2],
    #[serde(default)]
    pub fallback: MateFrame,
    #[serde(default)]
    pub signature: MateAnchorSignature,
}

/// Prefix of `AssemblyMateSpec::status` set when an anchored connector lost its topology.
pub const MATE_STATUS_DANGLING_PREFIX: &str = "Dangling";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssemblyMateSpec {
    pub id: u64,
    pub name: String,
    pub kind: AssemblyMateKind,
    pub instance_a: u64,
    pub connector_a: MateFrame,
    pub instance_b: u64,
    pub connector_b: MateFrame,
    #[serde(default)]
    pub offset_mm: f64,
    #[serde(default)]
    pub angle_deg: f64,
    #[serde(default)]
    pub flipped: bool,
    /// Topology anchor of `connector_a` (None = legacy fixed frame).
    #[serde(default)]
    pub anchor_a: Option<MateAnchor>,
    /// Topology anchor of `connector_b` (None = legacy fixed frame).
    #[serde(default)]
    pub anchor_b: Option<MateAnchor>,
    /// Derived health message (None = OK). Recomputed by the server on every anchor refresh and
    /// solve: `"Dangling: ..."` (anchor topology missing; last frame kept), `"Unsatisfied: ..."`
    /// (over-constrained / conflicting), `"Invalid: ..."` (bad references).
    #[serde(default)]
    pub status: Option<String>,
}

impl Default for AssemblyMateSpec {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 0,
            connector_a: MateFrame::default(),
            instance_b: 0,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        }
    }
}

impl AssemblyMateSpec {
    /// Returns true if this spec encodes a Movement Relation (Gear=1, Linear=2, RackAndPinion=3)
    /// rather than a geometric 6-DOF mate (`connector_a.z_axis_local == [0.0, 0.0, 0.0]`).
    pub fn is_movement_relation(&self) -> bool {
        self.connector_a.z_axis_local == [0.0, 0.0, 0.0]
    }

    pub fn new_movement_relation(
        id: u64,
        name: String,
        mate_a_id: u64,
        mate_b_id: u64,
        relation_code: u8, // 1 = Gear, 2 = Linear, 3 = RackAndPinion
        ratio_or_pitch: f64,
        reverse: bool,
    ) -> Self {
        Self {
            id,
            name,
            kind: AssemblyMateKind::Revolute,
            instance_a: mate_a_id,
            connector_a: MateFrame {
                origin_local_mm: [0.0, 0.0, 0.0],
                z_axis_local: [0.0, 0.0, 0.0],
                x_axis_local: [1.0, 0.0, 0.0],
            },
            instance_b: mate_b_id,
            connector_b: MateFrame::default(),
            offset_mm: ratio_or_pitch,
            angle_deg: f64::from(relation_code),
            flipped: reverse,
            anchor_a: None,
            anchor_b: None,
            status: None,
        }
    }

    /// Returns `Some((relation_code, mate_a_id, mate_b_id, ratio_or_pitch, reverse))` if this is a movement relation.
    pub fn movement_relation_info(&self) -> Option<(u8, u64, u64, f64, bool)> {
        if self.is_movement_relation() {
            Some((
                self.angle_deg.round() as u8,
                self.instance_a,
                self.instance_b,
                self.offset_mm,
                self.flipped,
            ))
        } else {
            None
        }
    }

    /// True when the anchor status marks this mate as dangling.
    pub fn is_dangling(&self) -> bool {
        self.status.as_deref().is_some_and(|s| s.starts_with(MATE_STATUS_DANGLING_PREFIX))
    }
}

/// Structural validation of a mate list against the set of existing instance ids (instance id
/// `0` is the virtual assembly origin and always exists). Returns `(mate_id, reason)` for every
/// mate that cannot be solved: self-mates, missing instances, non-finite connectors, movement
/// relations referencing missing / non-geometric / identical mates, unknown relation codes.
pub fn validate_assembly_mates(mates: &[AssemblyMateSpec], instance_ids: &[u64]) -> Vec<(u64, String)> {
    let mut out = Vec::new();
    let exists = |id: u64| id == 0 || instance_ids.contains(&id);
    for m in mates {
        if let Some((code, ma, mb, ratio, _)) = m.movement_relation_info() {
            if !(1..=3).contains(&code) {
                out.push((m.id, format!("unknown movement relation code {code}")));
                continue;
            }
            if ma == mb {
                out.push((m.id, "relation references the same mate twice".into()));
                continue;
            }
            if !ratio.is_finite() {
                out.push((m.id, "relation ratio is not finite".into()));
                continue;
            }
            for r in [ma, mb] {
                match mates.iter().find(|x| x.id == r) {
                    None => out.push((m.id, format!("relation references missing mate #{r}"))),
                    Some(x) if x.is_movement_relation() => {
                        out.push((m.id, format!("relation references another relation #{r}")))
                    }
                    Some(x) if x.instance_a == x.instance_b || !exists(x.instance_a) || !exists(x.instance_b) => {
                        out.push((m.id, format!("relation references invalid mate #{r}")))
                    }
                    _ => {}
                }
            }
            continue;
        }
        if m.instance_a == m.instance_b {
            out.push((m.id, "mate references the same instance twice".into()));
            continue;
        }
        if !exists(m.instance_a) || !exists(m.instance_b) {
            out.push((m.id, "mate references a deleted instance".into()));
            continue;
        }
        if !m.connector_a.is_finite()
            || !m.connector_b.is_finite()
            || !m.offset_mm.is_finite()
            || !m.angle_deg.is_finite()
        {
            out.push((m.id, "mate reference has non-finite values".into()));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Pose helpers
// ---------------------------------------------------------------------------------------------

fn instance_matrix(translation_mm: [f64; 3], rotation_deg: [f64; 3]) -> (DVec3, DMat3) {
    let t = DVec3::from_array(translation_mm);
    let rx = rotation_deg[0].to_radians();
    let ry = rotation_deg[1].to_radians();
    let rz = rotation_deg[2].to_radians();
    let r = DMat3::from_euler(EulerRot::XYZ, rx, ry, rz);
    (t, r)
}

/// XYZ Euler degrees of `r`, exact also near +-90 degrees about Y, where X and Z turn about the
/// same axis.
fn rotation_to_euler_deg(r: DMat3) -> [f64; 3] {
    let (c0, c1, c2) = (r.x_axis, r.y_axis, r.z_axis);
    let rx = (-c2.y).atan2(c2.z);
    let (s, c) = rx.sin_cos();
    let ry = c2.x.atan2(c0.x.hypot(c1.x));
    let rz = (c * c0.y + s * c0.z).atan2(c * c1.y + s * c1.z);
    [rx.to_degrees(), ry.to_degrees(), rz.to_degrees()]
}

fn wrap_pi(a: f64) -> f64 {
    let tau = std::f64::consts::TAU;
    let mut r = (a + std::f64::consts::PI).rem_euclid(tau) - std::f64::consts::PI;
    if r <= -std::f64::consts::PI {
        r += tau;
    }
    r
}

/// XYZ Euler angles (degrees) of `q`, choosing among the equivalent triples the one closest to
/// `prev_deg` (handles the `(a+180, 180-b, c+180)` ambiguity and 360 degree wraps), so a
/// continuously moving rotation produces continuous wire values.
pub fn quat_to_euler_deg_near(q: DQuat, prev_deg: [f64; 3]) -> [f64; 3] {
    let m = DMat3::from_quat(q.normalize());
    let base = rotation_to_euler_deg(m);
    let alt = [base[0] + 180.0, 180.0 - base[1], base[2] + 180.0];
    let mut best = base;
    let mut best_d = f64::INFINITY;
    for cand in [base, alt] {
        let mut c = cand;
        for k in 0..3 {
            if prev_deg[k].is_finite() {
                c[k] += 360.0 * ((prev_deg[k] - c[k]) / 360.0).round();
            }
        }
        // Only accept triples that really reproduce the rotation.
        let (_, rm) = instance_matrix([0.0; 3], c);
        let err = (rm.x_axis - m.x_axis).length() + (rm.y_axis - m.y_axis).length() + (rm.z_axis - m.z_axis).length();
        if err > 1e-6 {
            continue;
        }
        let d: f64 = (0..3).map(|k| if prev_deg[k].is_finite() { (c[k] - prev_deg[k]).powi(2) } else { 0.0 }).sum();
        if d < best_d {
            best_d = d;
            best = c;
        }
    }
    best
}

#[derive(Clone, Copy, Debug)]
struct Pose {
    t: DVec3,
    q: DQuat,
}

impl Pose {
    fn from_wire(t: [f64; 3], r_deg: [f64; 3]) -> Self {
        let (tv, r) = instance_matrix(t, r_deg);
        Self { t: tv, q: DQuat::from_mat3(&r).normalize() }
    }

    fn identity() -> Self {
        Self { t: DVec3::ZERO, q: DQuat::IDENTITY }
    }

    fn is_finite(&self) -> bool {
        self.t.is_finite() && self.q.is_finite()
    }

    /// Local update: rotate by `exp(omega)` about `pivot` (world), then translate by `v`.
    fn apply_delta(&self, d: &[f64], pivot: DVec3) -> Self {
        let w = DVec3::new(d[0], d[1], d[2]);
        let v = DVec3::new(d[3], d[4], d[5]);
        let dq = DQuat::from_scaled_axis(w);
        Self { t: pivot + v + dq * (self.t - pivot), q: (dq * self.q).normalize() }
    }

    /// First `other`, then this.
    fn mul(&self, other: &Pose) -> Self {
        Self { t: self.t + self.q * other.t, q: (self.q * other.q).normalize() }
    }

    fn inverse(&self) -> Self {
        let q = self.q.conjugate();
        Self { t: -(q * self.t), q }
    }

    fn rotate_about(&self, rot: DQuat, pivot: DVec3) -> Self {
        Self { t: pivot + rot * (self.t - pivot), q: (rot * self.q).normalize() }
    }

    fn same_as(&self, other: &Pose) -> bool {
        (self.t - other.t).length() < 1e-12 && self.q.dot(other.q).abs() > 1.0 - 1e-15
    }
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    o: DVec3,
    x: DVec3,
    y: DVec3,
    z: DVec3,
}

impl Frame {
    fn local(mf: &MateFrame) -> Self {
        let (x, y, z) = mf.orthonormal_basis();
        Self { o: DVec3::from_array(mf.origin_local_mm), x, y, z }
    }

    fn world(&self, p: &Pose) -> Self {
        Self { o: p.t + p.q * self.o, x: p.q * self.x, y: p.q * self.y, z: p.q * self.z }
    }
}

fn rotation_between_vectors(from: DVec3, to: DVec3) -> DMat3 {
    let dot = from.dot(to).clamp(-1.0, 1.0);
    if dot > 0.999999 {
        return DMat3::IDENTITY;
    }
    if dot < -0.999999 {
        let mut axis = from.cross(DVec3::X);
        if axis.length_squared() < 1e-6 {
            axis = from.cross(DVec3::Y);
        }
        return DMat3::from_axis_angle(axis.normalize_or_zero(), std::f64::consts::PI);
    }
    let axis = from.cross(to).normalize_or_zero();
    let angle = dot.acos();
    DMat3::from_axis_angle(axis, angle)
}

// ---------------------------------------------------------------------------------------------
// Residual model
// ---------------------------------------------------------------------------------------------

/// Length scale (mm per rad) of orientation residuals relative to positional ones.
const ROT_SCALE_MM: f64 = 10.0;
/// Rotation weight (mm per rad) of the drag soft target: the dragged origin dominates, the
/// orientation only breaks ties.
const SOFT_ROT_SCALE_MM: f64 = 0.05;
/// Weight of the drag soft target against mate residuals in phase B.
const SOFT_WEIGHT: f64 = 0.05;
/// The solver aims for this on every mate residual component (mm, or mm-equivalent).
pub const MATE_RESIDUAL_TOL: f64 = 1e-6;
/// Mates that say the same thing twice (four bolts through two plates) never agree to the last
/// digit: measured or rounded sizes differ a little. So much is still "together".
pub const MATE_ACCEPT_MM: f64 = 0.01;
pub const MATE_ACCEPT_DEG: f64 = 0.01;

#[derive(Clone, Copy, Debug)]
struct GeomMate {
    id: u64,
    kind: AssemblyMateKind,
    a: usize,
    b: usize,
    fa: Frame,
    fb: Frame,
    offset: f64,
    angle: f64,
    flipped: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelKind {
    Gear,
    Linear,
    RackPinion,
}

#[derive(Clone, Copy, Debug)]
struct Relation {
    id: u64,
    kind: RelKind,
    ma: usize,
    mb: usize,
    k: f64,
}

fn push3(out: &mut Vec<f64>, v: DVec3) {
    out.extend_from_slice(&[v.x, v.y, v.z]);
}

fn mate_target_axes(m: &GeomMate, wa: &Frame) -> (DVec3, DVec3) {
    let zt = if m.flipped { -wa.z } else { wa.z };
    let xt = wa.x * m.angle.cos() + wa.y * m.angle.sin();
    (zt, xt)
}

fn mate_residual(m: &GeomMate, poses: &[Pose], out: &mut Vec<f64>) {
    let wa = m.fa.world(&poses[m.a]);
    let wb = m.fb.world(&poses[m.b]);
    let (zt, xt) = mate_target_axes(m, &wa);
    let d = wb.o - wa.o;
    let l = ROT_SCALE_MM;
    match m.kind {
        AssemblyMateKind::Fastened => {
            push3(out, d - zt * m.offset);
            push3(out, (wb.z - zt) * l);
            push3(out, (wb.x - xt) * l);
        }
        AssemblyMateKind::Revolute => {
            push3(out, d - zt * m.offset);
            push3(out, (wb.z - zt) * l);
        }
        AssemblyMateKind::Slider => {
            push3(out, d - zt * d.dot(zt));
            push3(out, (wb.z - zt) * l);
            push3(out, (wb.x - xt) * l);
        }
        AssemblyMateKind::Cylindrical => {
            push3(out, d - zt * d.dot(zt));
            push3(out, (wb.z - zt) * l);
        }
        AssemblyMateKind::Planar => {
            out.push(d.dot(zt) - m.offset);
            push3(out, (wb.z - zt) * l);
        }
        AssemblyMateKind::Parallel => {
            push3(out, (wb.z - zt) * l);
        }
        AssemblyMateKind::Ball => push3(out, d),
    }
}

/// `(angle_rad, slide_mm)` of mate `m`: rotation of connector B's x about A's z measured in A's
/// (x, y) plane, and travel of B's origin along the mate axis.
fn mate_coords(m: &GeomMate, poses: &[Pose]) -> (f64, f64) {
    let wa = m.fa.world(&poses[m.a]);
    let wb = m.fb.world(&poses[m.b]);
    let (zt, _) = mate_target_axes(m, &wa);
    let slide = (wb.o - wa.o).dot(zt);
    let xp = wb.x - wa.z * wb.x.dot(wa.z);
    let angle = xp.dot(wa.y).atan2(xp.dot(wa.x));
    (angle, slide)
}

fn relation_residual(r: &Relation, mates: &[GeomMate], poses: &[Pose]) -> f64 {
    let (ang_a, sl_a) = mate_coords(&mates[r.ma], poses);
    let (ang_b, sl_b) = mate_coords(&mates[r.mb], poses);
    match r.kind {
        RelKind::Gear => wrap_pi(ang_b - r.k * ang_a) * ROT_SCALE_MM,
        RelKind::Linear => sl_b - r.k * sl_a,
        RelKind::RackPinion => sl_b - r.k * ang_a,
    }
}

#[derive(Clone, Copy, Debug)]
enum Block {
    Mate(usize),
    Rel(usize),
    Soft(usize, Pose),
    Pull(usize, Pull),
}

/// A pull on one point of an instance (see [`drag`]).
#[derive(Clone, Copy, Debug)]
struct Pull {
    /// The point, in the instance's coordinates.
    grab: DVec3,
    to: DVec3,
    turn: DQuat,
    /// Direction in which the distance counts little (away from the viewer); zero: none.
    along: DVec3,
    /// Weights of the distance, and of the turn (mm per rad).
    pos: f64,
    rot: f64,
}

impl Block {
    /// Wanted, but not a condition.
    fn is_wish(&self) -> bool {
        matches!(self, Block::Soft(..) | Block::Pull(..))
    }
}

struct Problem<'a> {
    mates: &'a [GeomMate],
    rels: &'a [Relation],
}

impl Problem<'_> {
    fn block_instances(&self, b: &Block, out: &mut Vec<usize>) {
        out.clear();
        match *b {
            Block::Mate(i) => {
                out.push(self.mates[i].a);
                out.push(self.mates[i].b);
            }
            Block::Rel(i) => {
                let r = &self.rels[i];
                for m in [r.ma, r.mb] {
                    out.push(self.mates[m].a);
                    out.push(self.mates[m].b);
                }
            }
            Block::Soft(inst, _) | Block::Pull(inst, _) => out.push(inst),
        }
        out.sort_unstable();
        out.dedup();
    }

    fn eval_block(&self, b: &Block, poses: &[Pose], out: &mut Vec<f64>) {
        out.clear();
        match *b {
            Block::Mate(i) => mate_residual(&self.mates[i], poses, out),
            Block::Rel(i) => out.push(relation_residual(&self.rels[i], self.mates, poses)),
            Block::Soft(inst, target) => {
                let p = &poses[inst];
                push3(out, (p.t - target.t) * SOFT_WEIGHT);
                let mut dq = p.q * target.q.conjugate();
                if dq.w < 0.0 {
                    dq = -dq;
                }
                push3(out, dq.to_scaled_axis() * (SOFT_ROT_SCALE_MM * SOFT_WEIGHT));
            }
            Block::Pull(inst, pull) => {
                let p = &poses[inst];
                push3(out, pull.offset(p) * pull.pos);
                let mut dq = p.q * pull.turn.conjugate();
                if dq.w < 0.0 {
                    dq = -dq;
                }
                push3(out, dq.to_scaled_axis() * pull.rot);
            }
        }
    }

    fn is_wrapped(&self, b: &Block) -> bool {
        matches!(*b, Block::Rel(i) if self.rels[i].kind == RelKind::Gear)
    }

    fn cost(&self, blocks: &[Block], poses: &[Pose], buf: &mut Vec<f64>) -> f64 {
        let mut c = 0.0;
        for b in blocks {
            self.eval_block(b, poses, buf);
            c += buf.iter().map(|v| v * v).sum::<f64>();
        }
        c
    }

    /// How far the blocks are from holding: 1 = as much as is accepted.
    fn misfit(&self, blocks: &[Block], poses: &[Pose], buf: &mut Vec<f64>) -> f64 {
        blocks.iter().filter(|b| !b.is_wish()).map(|b| self.block_misfit(b, poses, buf)).fold(0.0, f64::max)
    }

    fn block_misfit(&self, b: &Block, poses: &[Pose], buf: &mut Vec<f64>) -> f64 {
        let turn = ROT_SCALE_MM * MATE_ACCEPT_DEG.to_radians();
        self.eval_block(b, poses, buf);
        // The first rows are lengths, the others angles.
        let lengths = match *b {
            Block::Mate(i) => match self.mates[i].kind {
                AssemblyMateKind::Parallel => 0,
                AssemblyMateKind::Planar => 1,
                _ => 3,
            },
            Block::Rel(i) if self.rels[i].kind == RelKind::Gear => 0,
            _ => usize::MAX,
        };
        let part = |(i, v): (usize, &f64)| if v.is_finite() { v.abs() / if i < lengths { MATE_ACCEPT_MM } else { turn } } else { f64::INFINITY };
        buf.iter().enumerate().map(part).fold(0.0, f64::max)
    }

    fn max_constraint_residual(&self, blocks: &[Block], poses: &[Pose], buf: &mut Vec<f64>) -> f64 {
        let mut mx: f64 = 0.0;
        for b in blocks {
            if b.is_wish() {
                continue;
            }
            self.eval_block(b, poses, buf);
            for v in buf.iter() {
                if !v.is_finite() {
                    return f64::INFINITY;
                }
                mx = mx.max(v.abs());
            }
        }
        mx
    }
}

/// Symmetric matrix in envelope (skyline / profile) storage: row `i` keeps columns
/// `first[i]..=i` of the lower triangle. Cholesky factorization never fills outside the
/// envelope, so with a bandwidth-reducing (reverse Cuthill-McKee) ordering of the instance
/// graph a chain / tree assembly costs `O(n * b^2)` instead of the dense `O(n^3)`.
#[derive(Clone, Debug)]
struct Envelope {
    first: Vec<usize>,
    start: Vec<usize>,
    data: Vec<f64>,
}

impl Envelope {
    fn new(first: Vec<usize>) -> Self {
        let mut start = Vec::with_capacity(first.len());
        let mut len = 0;
        for (i, &f) in first.iter().enumerate() {
            start.push(len);
            len += i + 1 - f;
        }
        Self { first, start, data: vec![0.0; len] }
    }

    fn n(&self) -> usize {
        self.first.len()
    }

    /// Adds `v` at `(i, j)` of the lower triangle (`j <= i`, inside the envelope).
    #[inline]
    fn add(&mut self, i: usize, j: usize, v: f64) {
        debug_assert!(j <= i && j >= self.first[i]);
        let k = self.start[i] + j - self.first[i];
        self.data[k] += v;
    }

    #[inline]
    fn at(&self, i: usize, j: usize) -> f64 {
        self.data[self.start[i] + j - self.first[i]]
    }

    fn diag_max(&self) -> f64 {
        (0..self.n()).map(|i| self.at(i, i)).fold(0.0_f64, f64::max)
    }

    /// In-place `L L^T` factorization and solve of `self x = b`. Returns false if not SPD.
    fn cholesky_solve(&mut self, b: &mut [f64]) -> bool {
        let n = self.n();
        for i in 0..n {
            let fi = self.first[i];
            for j in fi..=i {
                let fj = self.first[j];
                let k0 = fi.max(fj);
                let (si, sj) = (self.start[i] - fi, self.start[j] - fj);
                let mut s = self.data[si + j];
                for k in k0..j {
                    s -= self.data[si + k] * self.data[sj + k];
                }
                if j < i {
                    s /= self.data[sj + j];
                } else {
                    if s <= 0.0 || !s.is_finite() {
                        return false;
                    }
                    s = s.sqrt();
                }
                self.data[si + j] = s;
            }
        }
        for i in 0..n {
            let fi = self.first[i];
            let si = self.start[i] - fi;
            let row = &self.data[si + fi..si + i];
            let s = b[i] - row.iter().zip(&b[fi..i]).map(|(l, x)| l * x).sum::<f64>();
            b[i] = s / self.data[si + i];
        }
        for i in (0..n).rev() {
            let fi = self.first[i];
            let si = self.start[i] - fi;
            b[i] /= self.data[si + i];
            let bi = b[i];
            for (x, l) in b[fi..i].iter_mut().zip(&self.data[si + fi..si + i]) {
                *x -= l * bi;
            }
        }
        true
    }
}

/// Reverse Cuthill-McKee order of a graph (`adj` sorted neighbour lists). Deterministic.
fn rcm_order(adj: &[Vec<usize>]) -> Vec<usize> {
    let n = adj.len();
    let mut order = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut by_degree: Vec<usize> = (0..n).collect();
    by_degree.sort_by_key(|&v| (adj[v].len(), v));
    for &root in &by_degree {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        let mut q = std::collections::VecDeque::from([root]);
        while let Some(v) = q.pop_front() {
            order.push(v);
            let mut nb: Vec<usize> = adj[v].iter().copied().filter(|&w| !seen[w]).collect();
            nb.sort_by_key(|&w| (adj[w].len(), w));
            for w in nb {
                seen[w] = true;
                q.push_back(w);
            }
        }
    }
    order.reverse();
    order
}

/// Damped Gauss-Newton (Levenberg) over the movers' local 6-DOF parameters. Returns the number
/// of iterations used.
fn lm_solve(prob: &Problem, blocks: &[Block], poses: &mut [Pose], movers: &[usize], max_iters: usize) -> usize {
    if movers.is_empty() || blocks.is_empty() {
        return 0;
    }
    let n = movers.len() * 6;
    // Mover adjacency (two movers share a block) -> RCM order -> envelope profile.
    let mut mover_idx = vec![usize::MAX; poses.len()];
    for (k, &m) in movers.iter().enumerate() {
        mover_idx[m] = k;
    }
    let mut block_movers: Vec<Vec<usize>> = Vec::with_capacity(blocks.len());
    {
        let mut insts = Vec::new();
        for blk in blocks {
            prob.block_instances(blk, &mut insts);
            let mut ks: Vec<usize> = insts.iter().map(|&i| mover_idx[i]).filter(|&k| k != usize::MAX).collect();
            ks.sort_unstable();
            ks.dedup();
            block_movers.push(ks);
        }
    }
    let mut adj = vec![Vec::new(); movers.len()];
    for ks in &block_movers {
        for &a in ks {
            for &b in ks {
                if a != b {
                    adj[a].push(b);
                }
            }
        }
    }
    for l in &mut adj {
        l.sort_unstable();
        l.dedup();
    }
    let order = rcm_order(&adj);
    let mut pos = vec![0usize; movers.len()];
    for (p, &k) in order.iter().enumerate() {
        pos[k] = p;
    }
    let mut col_of = vec![usize::MAX; poses.len()];
    for (k, &m) in movers.iter().enumerate() {
        col_of[m] = pos[k] * 6;
    }
    let mut first_block: Vec<usize> = (0..movers.len()).map(|k| pos[k]).collect();
    for ks in &block_movers {
        if let Some(lo) = ks.iter().map(|&k| pos[k]).min() {
            for &k in ks {
                first_block[k] = first_block[k].min(lo);
            }
        }
    }
    let mut first = vec![0usize; n];
    for k in 0..movers.len() {
        for p in 0..6 {
            first[pos[k] * 6 + p] = first_block[k] * 6;
        }
    }
    let profile = Envelope::new(first);
    // Rotation pivots: mean world origin of each mover's connectors (minimal-motion metric).
    let mut pivots: Vec<DVec3> = movers.iter().map(|&m| poses[m].t).collect();
    {
        let mut sums = vec![(DVec3::ZERO, 0usize); movers.len()];
        for gm in prob.mates {
            for (inst, f) in [(gm.a, &gm.fa), (gm.b, &gm.fb)] {
                if col_of[inst] != usize::MAX {
                    let k = mover_idx[inst];
                    sums[k].0 += poses[inst].t + poses[inst].q * f.o;
                    sums[k].1 += 1;
                }
            }
        }
        for (k, (s, c)) in sums.into_iter().enumerate() {
            if c > 0 {
                pivots[k] = s / c as f64;
            }
        }
    }

    let mut buf = Vec::new();
    let mut rp = Vec::new();
    let mut rm = Vec::new();
    let mut insts = Vec::new();
    let mut cost = prob.cost(blocks, poses, &mut buf);
    let mut mu = 1e-6;
    let h = 1e-6;
    let mut iters = 0;

    for _ in 0..max_iters {
        iters += 1;
        if !cost.is_finite() {
            break;
        }
        if prob.max_constraint_residual(blocks, poses, &mut buf) < MATE_RESIDUAL_TOL * 1e-3
            && !blocks.iter().any(Block::is_wish)
        {
            break;
        }
        let mut hmat = profile.clone();
        let mut g = vec![0.0; n];
        for blk in blocks {
            prob.block_instances(blk, &mut insts);
            let movers_here: Vec<usize> = insts.iter().copied().filter(|&i| col_of[i] != usize::MAX).collect();
            if movers_here.is_empty() {
                continue;
            }
            prob.eval_block(blk, poses, &mut buf);
            let rows = buf.len();
            let r0 = buf.clone();
            // Local Jacobian: rows x (6 * movers_here)
            let nc = movers_here.len() * 6;
            let mut jl = vec![0.0; rows * nc];
            let wrapped = prob.is_wrapped(blk);
            for (li, &inst) in movers_here.iter().enumerate() {
                let pivot = pivots[mover_idx[inst]];
                let base = poses[inst];
                for p in 0..6 {
                    let mut d = [0.0; 6];
                    d[p] = h;
                    poses[inst] = base.apply_delta(&d, pivot);
                    prob.eval_block(blk, poses, &mut rp);
                    d[p] = -h;
                    poses[inst] = base.apply_delta(&d, pivot);
                    prob.eval_block(blk, poses, &mut rm);
                    poses[inst] = base;
                    for r in 0..rows {
                        let mut diff = rp[r] - rm[r];
                        if wrapped {
                            diff = wrap_pi(diff / ROT_SCALE_MM) * ROT_SCALE_MM;
                        }
                        jl[r * nc + li * 6 + p] = diff / (2.0 * h);
                    }
                }
            }
            for (li, &ia) in movers_here.iter().enumerate() {
                let ca = col_of[ia];
                for pa in 0..6 {
                    let mut gs = 0.0;
                    for r in 0..rows {
                        gs += jl[r * nc + li * 6 + pa] * r0[r];
                    }
                    g[ca + pa] += gs;
                    for (lj, &ib) in movers_here.iter().enumerate() {
                        let cb = col_of[ib];
                        for pb in 0..6 {
                            // Lower triangle only (symmetric).
                            if cb + pb > ca + pa {
                                continue;
                            }
                            let mut s = 0.0;
                            for r in 0..rows {
                                s += jl[r * nc + li * 6 + pa] * jl[r * nc + lj * 6 + pb];
                            }
                            hmat.add(ca + pa, cb + pb, s);
                        }
                    }
                }
            }
        }
        let gmax = g.iter().fold(0.0_f64, |a, v| a.max(v.abs()));
        if gmax < 1e-16 {
            break;
        }
        let diag_max = hmat.diag_max().max(1e-12);
        let mut improved = false;
        let mut step_norm = 0.0;
        for _ in 0..12 {
            let mut a = hmat.clone();
            let damping = mu * diag_max;
            for i in 0..n {
                a.add(i, i, damping + 1e-15 * diag_max);
            }
            let mut step: Vec<f64> = g.iter().map(|v| -v).collect();
            if !a.cholesky_solve(&mut step) || step.iter().any(|v| !v.is_finite()) {
                mu = (mu * 10.0).min(1e12);
                continue;
            }
            let trial: Vec<Pose> = {
                let mut t = poses.to_vec();
                for (k, &m) in movers.iter().enumerate() {
                    let c = col_of[m];
                    t[m] = poses[m].apply_delta(&step[c..c + 6], pivots[k]);
                }
                t
            };
            let new_cost = prob.cost(blocks, &trial, &mut buf);
            if new_cost.is_finite() && new_cost <= cost {
                step_norm = step.iter().map(|v| v * v).sum::<f64>().sqrt();
                poses.copy_from_slice(&trial);
                // Keep pivots attached to the moved bodies.
                for (k, pv) in pivots.iter_mut().enumerate() {
                    let c = col_of[movers[k]];
                    let d = &step[c..c + 6];
                    *pv += DVec3::new(d[3], d[4], d[5]);
                }
                let rel = (cost - new_cost) / cost.max(1e-300);
                cost = new_cost;
                mu = (mu / 4.0).max(1e-12);
                improved = true;
                if rel < 1e-14 && step_norm < 1e-12 {
                    return iters;
                }
                break;
            }
            mu = (mu * 8.0).min(1e12);
        }
        if !improved || step_norm < 1e-13 {
            break;
        }
    }
    iters
}

/// Snap prepass: rotate free movers whose mate axes are far from aligned (> 45 degrees) into
/// the right orientation before the least-squares refinement (whose basin of attraction does
/// not include antiparallel axes). Walks a BFS spanning forest from the `roots`.
fn snap_prepass(mates: &[GeomMate], poses: &mut [Pose], fixed: &[bool], movable: &[bool], roots: &[usize]) {
    let mut visited: Vec<bool> = fixed.iter().take(poses.len()).copied().collect();
    for &r in roots {
        visited[r] = true;
    }
    let mut queue: std::collections::VecDeque<usize> =
        visited.iter().enumerate().filter(|(_, v)| **v).map(|(i, _)| i).collect();
    let cos_lim = std::f64::consts::FRAC_PI_4.cos();
    while let Some(u) = queue.pop_front() {
        for m in mates {
            let (v, v_is_b) = if m.a == u && !visited[m.b] {
                (m.b, true)
            } else if m.b == u && !visited[m.a] {
                (m.a, false)
            } else {
                continue;
            };
            visited[v] = true;
            queue.push_back(v);
            if !movable[v] {
                continue;
            }
            let wa = m.fa.world(&poses[m.a]);
            let wb = m.fb.world(&poses[m.b]);
            if m.kind == AssemblyMateKind::Ball {
                continue;
            }
            let wants_x = matches!(m.kind, AssemblyMateKind::Fastened | AssemblyMateKind::Slider);
            // Target z / x for the moving connector.
            let (cur_z, cur_x, tgt_z, tgt_x, pivot) = if v_is_b {
                let (zt, xt) = mate_target_axes(m, &wa);
                (wb.z, wb.x, zt, xt, wb.o)
            } else {
                let za = if m.flipped { -wb.z } else { wb.z };
                let xa = DQuat::from_axis_angle(za, -m.angle) * wb.x;
                (wa.z, wa.x, za, xa, wa.o)
            };
            let z_bad = cur_z.dot(tgt_z) < cos_lim;
            if !z_bad && !wants_x {
                continue;
            }
            let r1 = DQuat::from_mat3(&rotation_between_vectors(cur_z, tgt_z));
            let mut rot = r1;
            if wants_x {
                let x1 = r1 * cur_x;
                let xp = (x1 - tgt_z * x1.dot(tgt_z)).normalize_or_zero();
                if xp.length_squared() > 0.5 && (xp.dot(tgt_x) < cos_lim || z_bad) {
                    let ang = xp.cross(tgt_x).dot(tgt_z).atan2(xp.dot(tgt_x).clamp(-1.0, 1.0));
                    rot = DQuat::from_axis_angle(tgt_z, ang) * r1;
                } else if !z_bad {
                    continue;
                }
            }
            poses[v] = poses[v].rotate_about(rot, pivot);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Public solver API
// ---------------------------------------------------------------------------------------------

/// One instance handed to [`solve_assembly`].
#[derive(Clone, Debug, PartialEq)]
pub struct AssemblySolveInstance {
    pub id: u64,
    pub translation_mm: [f64; 3],
    /// XYZ Euler, degrees (wire format; converted with continuity).
    pub rotation_deg: [f64; 3],
    /// Immovable.
    pub grounded: bool,
    /// Pinned to its given pose if feasible, otherwise a soft target (origin dominant).
    pub dragged: bool,
}

impl AssemblySolveInstance {
    pub fn new(id: u64, translation_mm: [f64; 3], rotation_deg: [f64; 3]) -> Self {
        Self { id, translation_mm, rotation_deg, grounded: false, dragged: false }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AssemblySolveReport {
    /// Poses were written back (all components converged).
    pub accepted: bool,
    /// Every mate / relation holds within [`MATE_ACCEPT_MM`] and [`MATE_ACCEPT_DEG`] after the solve.
    pub converged: bool,
    /// The dragged instances reached their requested poses exactly (phase A succeeded).
    pub drag_target_reached: bool,
    pub iterations: usize,
    /// Largest residual component over all valid mates and relations.
    pub max_residual: f64,
    /// Residual norm per valid mate / relation id.
    pub mate_residuals: Vec<(u64, f64)>,
    /// Valid mates / relations that are not satisfied (conflicting or over-constrained sets).
    pub unsatisfied_mates: Vec<u64>,
    /// Where a solve failed: how far each mate / relation involved was off (mm or mm-equivalent)
    /// when all of them were met as well as possible. The largest is most likely the one that
    /// does not fit.
    pub misfits: Vec<(u64, f64)>,
    /// Mates skipped because their references are invalid (see [`validate_assembly_mates`]).
    pub invalid_mates: Vec<(u64, String)>,
}

struct Dsu(Vec<usize>);
impl Dsu {
    fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    fn find(&mut self, x: usize) -> usize {
        let mut r = x;
        while self.0[r] != r {
            r = self.0[r];
        }
        let mut c = x;
        while self.0[c] != r {
            let nx = self.0[c];
            self.0[c] = r;
            c = nx;
        }
        r
    }
    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            // Smaller index becomes the root: deterministic.
            if ra < rb {
                self.0[rb] = ra;
            } else {
                self.0[ra] = rb;
            }
        }
    }
}

/// Instances and mates as the solver sees them.
struct Model {
    invalid: Vec<(u64, String)>,
    /// One per instance, in order; the assembly origin last when a mate uses it.
    poses: Vec<Pose>,
    /// Never moves.
    hard: Vec<bool>,
    dragged: Vec<bool>,
    gmates: Vec<GeomMate>,
    rels: Vec<Relation>,
    /// Movable instances that depend on each other.
    comps: Vec<Vec<usize>>,
}

impl Model {
    fn new(instances: &[AssemblySolveInstance], mates: &[AssemblyMateSpec]) -> Self {
        // Work set: instances (+ virtual origin 0 when referenced and absent).
        let ids: Vec<u64> = instances.iter().map(|i| i.id).collect();
        let not_valid = validate_assembly_mates(mates, &ids);
        let invalid: Vec<u64> = not_valid.iter().map(|(id, _)| *id).collect();

        let mut poses: Vec<Pose> = Vec::with_capacity(instances.len() + 1);
        let mut hard: Vec<bool> = Vec::with_capacity(instances.len() + 1);
        let mut dragged: Vec<bool> = Vec::with_capacity(instances.len() + 1);
        let mut work_ids: Vec<u64> = Vec::with_capacity(instances.len() + 1);
        for inst in instances.iter() {
            let p = Pose::from_wire(inst.translation_mm, inst.rotation_deg);
            let finite = p.is_finite();
            poses.push(if finite { p } else { Pose::identity() });
            // Non-finite input poses are frozen (never propagated into other instances).
            hard.push(inst.grounded || !finite);
            dragged.push(inst.dragged && !inst.grounded && finite);
            work_ids.push(inst.id);
        }
        let needs_origin = !work_ids.contains(&0)
            && mates.iter().any(|m| !m.is_movement_relation() && (m.instance_a == 0 || m.instance_b == 0));
        if needs_origin {
            poses.push(Pose::identity());
            hard.push(true);
            dragged.push(false);
            work_ids.push(0);
        }
        let idx_of = |id: u64| work_ids.iter().position(|&w| w == id);

        let mut gmates: Vec<GeomMate> = Vec::new();
        for m in mates {
            if m.is_movement_relation() || invalid.contains(&m.id) {
                continue;
            }
            let (Some(a), Some(b)) = (idx_of(m.instance_a), idx_of(m.instance_b)) else { continue };
            if !poses[a].is_finite() || !poses[b].is_finite() {
                continue;
            }
            gmates.push(GeomMate {
                id: m.id,
                kind: m.kind,
                a,
                b,
                fa: Frame::local(&m.connector_a),
                fb: Frame::local(&m.connector_b),
                offset: m.offset_mm,
                angle: m.angle_deg.to_radians(),
                flipped: m.flipped,
            });
        }
        let mut rels: Vec<Relation> = Vec::new();
        for m in mates {
            let Some((code, ma, mb, ratio, reverse)) = m.movement_relation_info() else { continue };
            if invalid.contains(&m.id) {
                continue;
            }
            let (Some(ia), Some(ib)) = (gmates.iter().position(|g| g.id == ma), gmates.iter().position(|g| g.id == mb)) else {
                continue;
            };
            let sign = if reverse { -1.0 } else { 1.0 };
            let (kind, k) = match code {
                1 => (RelKind::Gear, sign * if ratio.abs() < 1e-6 { 1.0 } else { ratio.abs() }),
                2 => (RelKind::Linear, sign * if ratio.abs() < 1e-6 { 1.0 } else { ratio.abs() }),
                3 => (RelKind::RackPinion, sign * ratio.abs().max(0.1)),
                _ => continue,
            };
            rels.push(Relation { id: m.id, kind, ma: ia, mb: ib, k });
        }

        let n = poses.len();
        // Components over non-hard instances (hard instances do not couple components).
        let mut dsu = Dsu::new(n);
        let mut touched = vec![false; n];
        let link = |dsu: &mut Dsu, a: usize, b: usize| {
            if !hard[a] && !hard[b] {
                dsu.union(a, b);
            }
        };
        for g in &gmates {
            link(&mut dsu, g.a, g.b);
            touched[g.a] = true;
            touched[g.b] = true;
        }
        for r in &rels {
            let all = [gmates[r.ma].a, gmates[r.ma].b, gmates[r.mb].a, gmates[r.mb].b];
            let movable: Vec<usize> = all.iter().copied().filter(|&i| !hard[i]).collect();
            for w in movable.windows(2) {
                link(&mut dsu, w[0], w[1]);
            }
        }
        let mut comps: Vec<Vec<usize>> = Vec::new();
        let mut comp_of_root = vec![usize::MAX; n];
        for i in 0..n {
            if hard[i] || !touched[i] {
                continue;
            }
            let r = dsu.find(i);
            if comp_of_root[r] == usize::MAX {
                comp_of_root[r] = comps.len();
                comps.push(Vec::new());
            }
            comps[comp_of_root[r]].push(i);
        }
        Self { invalid: not_valid, poses, hard, dragged, gmates, rels, comps }
    }
}

/// The mates and relations that involve one of `comp`.
fn blocks_of(gmates: &[GeomMate], rels: &[Relation], comp: &[usize]) -> Vec<Block> {
    let has = |i: usize| comp.contains(&i);
    let mates = gmates.iter().enumerate().filter(|(_, g)| has(g.a) || has(g.b)).map(|(i, _)| Block::Mate(i));
    let related = |r: &Relation| [gmates[r.ma].a, gmates[r.ma].b, gmates[r.mb].a, gmates[r.mb].b].into_iter().any(has);
    mates.chain(rels.iter().enumerate().filter(|(_, r)| related(r)).map(|(i, _)| Block::Rel(i))).collect()
}

/// The mates and relations that do not hold (within [`MATE_ACCEPT_MM`] and [`MATE_ACCEPT_DEG`])
/// where the instances stand. Mates with invalid references are left out.
pub fn unsatisfied_mates(instances: &[AssemblySolveInstance], mates: &[AssemblyMateSpec]) -> Vec<u64> {
    let m = Model::new(instances, mates);
    let prob = Problem { mates: &m.gmates, rels: &m.rels };
    let mut buf = Vec::new();
    let mut bad = |b: Block| prob.block_misfit(&b, &m.poses, &mut buf) > 1.0;
    let mut out: Vec<u64> = m.gmates.iter().enumerate().filter(|(i, _)| bad(Block::Mate(*i))).map(|(_, g)| g.id).collect();
    out.extend(m.rels.iter().enumerate().filter(|(i, _)| bad(Block::Rel(*i))).map(|(_, r)| r.id));
    out
}

/// Solve all mates. Instances are updated in place only when the result is accepted (each
/// connected component must converge; non-finite results are rejected). Deterministic:
/// iteration order follows slice order.
pub fn solve_assembly(
    instances: &mut [AssemblySolveInstance],
    mates: &[AssemblyMateSpec],
    max_iters: usize,
) -> AssemblySolveReport {
    let mut report = AssemblySolveReport { accepted: true, converged: true, drag_target_reached: true, ..Default::default() };
    if instances.is_empty() || mates.is_empty() {
        return report;
    }
    let max_iters = max_iters.max(30);

    let Model { invalid, poses: start, hard, dragged, gmates, rels, comps } = Model::new(instances, mates);
    report.invalid_mates = invalid;
    let mut poses = start.clone();
    let n = poses.len();

    let mut buf = Vec::new();
    for comp in &comps {
        let in_comp = |i: usize| comp.contains(&i);
        let blocks_m = blocks_of(&gmates, &rels, comp);
        let prob = Problem { mates: &gmates, rels: &rels };
        let comp_drag: Vec<usize> = comp.iter().copied().filter(|&i| dragged[i]).collect();
        let comp_free: Vec<usize> = comp.iter().copied().filter(|&i| !dragged[i]).collect();
        let comp_start: Vec<(usize, Pose)> = comp.iter().map(|&i| (i, poses[i])).collect();
        let restore = |poses: &mut [Pose]| {
            for &(i, p) in &comp_start {
                poses[i] = p;
            }
        };
        let any_hard_link = gmates.iter().any(|g| (in_comp(g.a) && hard[g.b]) || (in_comp(g.b) && hard[g.a]));
        let mut ok = false;
        let mut drag_reached = true;

        // Phase A: dragged pinned; if no dragged and no ground link, the first member is the
        // gauge root (matches legacy behavior: earlier instances stay put).
        let gauge: Vec<usize> = if comp_drag.is_empty() && !any_hard_link { vec![comp[0]] } else { Vec::new() };
        let movers_a: Vec<usize> = comp_free.iter().copied().filter(|i| !gauge.contains(i)).collect();
        {
            let mut fixed = hard.clone();
            for &i in comp_drag.iter().chain(gauge.iter()) {
                fixed[i] = true;
            }
            let movable: Vec<bool> = (0..n).map(|i| movers_a.contains(&i)).collect();
            let roots: Vec<usize> = comp_drag.iter().chain(gauge.iter()).copied().collect();
            snap_prepass(&gmates, &mut poses, &fixed, &movable, &roots);
            report.iterations += lm_solve(&prob, &blocks_m, &mut poses, &movers_a, max_iters);
            if prob.max_constraint_residual(&blocks_m, &poses, &mut buf) <= MATE_RESIDUAL_TOL
                && poses.iter().all(Pose::is_finite)
            {
                ok = true;
            }
        }
        // Without a drag, mates that repeat each other may differ a little (a drag that is almost
        // possible goes on to phase B, or the parts would drift apart bit by bit).
        let near = |prob: &Problem, poses: &[Pose], buf: &mut Vec<f64>| comp_drag.is_empty() && prob.misfit(&blocks_m, poses, buf) <= 1.0 && poses.iter().all(Pose::is_finite);
        ok = ok || near(&prob, &poses, &mut buf);
        // Phase A2 (static, gauge only): let every member move.
        if !ok && !gauge.is_empty() {
            restore(&mut poses);
            let movers: Vec<usize> = comp.clone();
            report.iterations += lm_solve(&prob, &blocks_m, &mut poses, &movers, max_iters);
            ok = near(&prob, &poses, &mut buf);
        }
        // Phase B + C: dragged become soft targets, then polish without them.
        if !ok && !comp_drag.is_empty() {
            restore(&mut poses);
            drag_reached = false;
            let movers: Vec<usize> = comp.clone();
            let movable: Vec<bool> = (0..n).map(|i| comp_free.contains(&i)).collect();
            let mut fixed = hard.clone();
            for &i in &comp_drag {
                fixed[i] = true;
            }
            snap_prepass(&gmates, &mut poses, &fixed, &movable, &comp_drag);
            let mut blocks_b = blocks_m.clone();
            for &i in &comp_drag {
                blocks_b.push(Block::Soft(i, start[i]));
            }
            report.iterations += lm_solve(&prob, &blocks_b, &mut poses, &movers, max_iters * 2);
            report.iterations += lm_solve(&prob, &blocks_m, &mut poses, &movers, max_iters);
            ok = prob.misfit(&blocks_m, &poses, &mut buf) <= 1.0 && poses.iter().all(Pose::is_finite);
        }
        if !ok {
            for b in &blocks_m {
                let id = match *b {
                    Block::Mate(i) => gmates[i].id,
                    Block::Rel(i) => rels[i].id,
                    Block::Soft(..) | Block::Pull(..) => continue,
                };
                let off = prob.block_misfit(b, &poses, &mut buf) * MATE_ACCEPT_MM;
                report.misfits.push((id, off));
            }
            restore(&mut poses);
            report.accepted = false;
        }
        if !drag_reached && !comp_drag.is_empty() {
            report.drag_target_reached = false;
        }
    }

    // Residual report (over the final, possibly restored, poses).
    let prob = Problem { mates: &gmates, rels: &rels };
    let mut max_res: f64 = 0.0;
    for (i, g) in gmates.iter().enumerate() {
        prob.eval_block(&Block::Mate(i), &poses, &mut buf);
        let nrm = buf.iter().map(|v| v * v).sum::<f64>().sqrt();
        let mx = buf.iter().fold(0.0_f64, |a, v| a.max(v.abs()));
        max_res = max_res.max(mx);
        report.mate_residuals.push((g.id, nrm));
        if prob.block_misfit(&Block::Mate(i), &poses, &mut buf) > 1.0 {
            report.unsatisfied_mates.push(g.id);
        }
    }
    for (i, r) in rels.iter().enumerate() {
        prob.eval_block(&Block::Rel(i), &poses, &mut buf);
        let v = buf.first().copied().unwrap_or(0.0).abs();
        max_res = max_res.max(v);
        report.mate_residuals.push((r.id, v));
        if prob.block_misfit(&Block::Rel(i), &poses, &mut buf) > 1.0 {
            report.unsatisfied_mates.push(r.id);
        }
    }
    report.max_residual = max_res;
    report.converged = report.unsatisfied_mates.is_empty();
    if !report.accepted {
        report.drag_target_reached = false;
    }

    // Write back with Euler continuity; untouched instances keep their exact input values.
    for (k, inst) in instances.iter_mut().enumerate() {
        // Unchanged (or rejected) instances keep their exact input values; a rejected drag keeps
        // the requested pose and the caller decides whether to revert it.
        if hard[k] || poses[k].same_as(&start[k]) {
            continue;
        }
        if !poses[k].is_finite() {
            continue;
        }
        inst.translation_mm = poses[k].t.to_array();
        inst.rotation_deg = quat_to_euler_deg_near(poses[k].q, inst.rotation_deg);
    }
    report
}

/// Legacy entry point: each entry is `(instance_id, translation_mm, rotation_deg, marked)`.
/// Marked instances are grounded, except that within one connected mate component only the
/// first marked instance is hard and the other marked ones are soft pins.
pub fn solve_assembly_mates(instances: &mut [(u64, [f64; 3], [f64; 3], bool)], mates: &[AssemblyMateSpec]) -> AssemblySolveReport {
    solve_assembly_mates_with_dragged(instances, mates, None, 25)
}

/// Legacy entry point distinguishing grounded instances (`marked`) from one user-dragged
/// instance (`dragged_id`, pinned when feasible, otherwise a soft target).
pub fn solve_assembly_mates_with_dragged(
    instances: &mut [(u64, [f64; 3], [f64; 3], bool)],
    mates: &[AssemblyMateSpec],
    dragged_id: Option<u64>,
    max_iters: usize,
) -> AssemblySolveReport {
    let mut work: Vec<AssemblySolveInstance> = instances
        .iter()
        .map(|&(id, t, r, marked)| AssemblySolveInstance {
            id,
            translation_mm: t,
            rotation_deg: r,
            grounded: marked && dragged_id != Some(id),
            dragged: dragged_id == Some(id),
        })
        .collect();
    if dragged_id.is_none() {
        // Only the first marked instance of each connected component stays hard.
        let n = work.len();
        let mut dsu = Dsu::new(n);
        for m in mates.iter().filter(|m| !m.is_movement_relation()) {
            if let (Some(a), Some(b)) = (work.iter().position(|w| w.id == m.instance_a), work.iter().position(|w| w.id == m.instance_b)) {
                dsu.union(a, b);
            }
        }
        let mut seen_root = Vec::new();
        for (i, w) in work.iter_mut().enumerate() {
            if w.grounded {
                let r = dsu.find(i);
                if seen_root.contains(&r) {
                    w.grounded = false;
                    w.dragged = true;
                } else {
                    seen_root.push(r);
                }
            }
        }
    }
    let report = solve_assembly(&mut work, mates, max_iters);
    for (dst, src) in instances.iter_mut().zip(work.iter()) {
        dst.1 = src.translation_mm;
        dst.2 = src.rotation_deg;
    }
    report
}

#[cfg(test)]
#[allow(clippy::needless_range_loop)]
mod tests {
    use super::*;

    fn chain_mate(id: u64, a: u64, b: u64, kind: AssemblyMateKind) -> AssemblyMateSpec {
        AssemblyMateSpec {
            id,
            name: format!("M{id}"),
            kind,
            instance_a: a,
            connector_a: MateFrame::new([10.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            instance_b: b,
            connector_b: MateFrame::new([-10.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        }
    }

    /// Scale test: 500 instances / 499 mates in one chain (fastened + revolute + slider mix)
    /// from slightly perturbed poses. Measures one full solve and checks determinism. (The
    /// dense normal equations made this ~286 s; the RCM envelope Cholesky makes it ~0.1 s.)
    #[test]
    fn chain_500_instances_solves_fast_and_deterministically() {
        let n = 500u64;
        let make = || -> Vec<AssemblySolveInstance> {
            (1..=n)
                .map(|i| {
                    // Near-solved start (the edit / drag regime): sub-mm and sub-degree errors.
                    let e = (i % 7) as f64 * 0.05;
                    let mut s = AssemblySolveInstance::new(i, [i as f64 * 20.0 + e, e, -e], [e, 0.0, (i % 5) as f64 * 0.1]);
                    s.grounded = i == 1;
                    s
                })
                .collect()
        };
        let kinds = [AssemblyMateKind::Fastened, AssemblyMateKind::Revolute, AssemblyMateKind::Fastened, AssemblyMateKind::Slider];
        let mates: Vec<AssemblyMateSpec> = (1..n).map(|i| chain_mate(1000 + i, i, i + 1, kinds[(i % 4) as usize])).collect();
        let mut a = make();
        let t0 = std::time::Instant::now();
        let ra = solve_assembly(&mut a, &mates, 60);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("[bench] assembly chain {n} instances / {} mates: {ms:.1} ms, iters {}, converged {}, max residual {:.2e}", mates.len(), ra.iterations, ra.converged, ra.max_residual);
        assert!(ra.converged && ra.accepted, "unsatisfied {:?} invalid {:?} worst {:?}", ra.unsatisfied_mates, ra.invalid_mates, ra.mate_residuals.iter().filter(|r| r.1 > 1e-3).collect::<Vec<_>>());
        let mut b = make();
        let rb = solve_assembly(&mut b, &mates, 60);
        assert_eq!(ra, rb);
        for (x, y) in a.iter().zip(&b) {
            assert_eq!(x.translation_mm, y.translation_mm, "deterministic");
        }
        assert!(a[0].translation_mm == [20.05, 0.05, -0.05], "grounded instance never moves");
        assert!(ms < 1000.0, "single solve {ms} ms");
    }

    #[test]
    fn test_fastened_mate() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),  // grounded instance A
            (2, [50.0, 50.0, 50.0], [10.0, 20.0, 30.0], false), // free instance B
        ];
        let mate = AssemblyMateSpec {
            id: 101,
            name: "Fastened1".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 15.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        solve_assembly_mates(&mut instances, &[mate]);

        // Instance B should be positioned at [0, 0, 15] with identity rotation
        let tb = instances[1].1;
        assert!((tb[0] - 0.0).abs() < 1e-4);
        assert!((tb[1] - 0.0).abs() < 1e-4);
        assert!((tb[2] - 15.0).abs() < 1e-4);
        let rb = instances[1].2;
        assert!(rb[0].abs() < 1e-3);
        assert!(rb[1].abs() < 1e-3);
        assert!(rb[2].abs() < 1e-3);
    }

    #[test]
    fn test_revolute_mate() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [20.0, 20.0, 20.0], [0.0, 0.0, 45.0], false),
        ];
        let mate = AssemblyMateSpec {
            id: 102,
            name: "Revolute1".to_string(),
            kind: AssemblyMateKind::Revolute,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        solve_assembly_mates(&mut instances, &[mate]);

        // Origin should snap to [0, 0, 0] while preserving its 45 deg axial rotation
        let tb = instances[1].1;
        assert!(tb[0].abs() < 1e-4);
        assert!(tb[1].abs() < 1e-4);
        assert!(tb[2].abs() < 1e-4);
        let rb = instances[1].2;
        assert!((rb[2] - 45.0).abs() < 1e-2);
    }

    #[test]
    fn test_slider_mate() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [10.0, 15.0, 42.0], [0.0, 0.0, 0.0], false),
        ];
        let mate = AssemblyMateSpec {
            id: 103,
            name: "Slider1".to_string(),
            kind: AssemblyMateKind::Slider,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 90.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        solve_assembly_mates(&mut instances, &[mate]);

        // X and Y perpendicular offset should be 0, while Z slide (42.0) is preserved!
        let tb = instances[1].1;
        assert!(tb[0].abs() < 1e-4);
        assert!(tb[1].abs() < 1e-4);
        assert!((tb[2] - 42.0).abs() < 1e-4);
        let rb = instances[1].2;
        assert!((rb[2] - 90.0).abs() < 1e-2);
    }

    #[test]
    fn test_planar_mate() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [10.0, 20.0, 30.0], [0.0, 0.0, 0.0], false),
        ];
        let mate = AssemblyMateSpec {
            id: 104,
            name: "Planar1".to_string(),
            kind: AssemblyMateKind::Planar,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 5.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        solve_assembly_mates(&mut instances, &[mate]);

        // Normal offset (Z) should become 5.0, in-plane X and Y are free!
        let tb = instances[1].1;
        assert!((tb[0] - 10.0).abs() < 1e-4);
        assert!((tb[1] - 20.0).abs() < 1e-4);
        assert!((tb[2] - 5.0).abs() < 1e-4);
    }

    #[test]
    fn test_parallel_mate() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [10.0, 20.0, 30.0], [90.0, 0.0, 0.0], false),
        ];
        let mate = AssemblyMateSpec {
            id: 105,
            name: "Parallel1".to_string(),
            kind: AssemblyMateKind::Parallel,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        solve_assembly_mates(&mut instances, &[mate]);

        // Z axis of B should align with +Z of A (rotation around X becomes 0)
        let rb = instances[1].2;
        assert!(rb[0].abs() < 1e-3);
    }

    #[test]
    fn test_bidirectional_chain_drag_b_and_c() {
        let mate_ab = AssemblyMateSpec {
            id: 201,
            name: "Fastened_AB".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        let mate_bc = AssemblyMateSpec {
            id: 202,
            name: "Fastened_BC".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 2,
            connector_a: MateFrame::default(),
            instance_b: 3,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        // Case 1: Dragging B by [50.0, 0.0, 0.0] moves A, B, C together by [50.0, 0.0, 0.0]
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),
            (2, [50.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (3, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),
        ];
        solve_assembly_mates(&mut instances, &[mate_ab.clone(), mate_bc.clone()]);

        assert!((instances[0].1[0] - 50.0).abs() < 1e-4, "A should follow dragged B to 50.0, got {:?}", instances[0].1);
        assert!((instances[1].1[0] - 50.0).abs() < 1e-4, "B should remain at 50.0, got {:?}", instances[1].1);
        assert!((instances[2].1[0] - 50.0).abs() < 1e-4, "C should follow dragged B to 50.0, got {:?}", instances[2].1);

        // Case 2: Dragging C by [50.0, 0.0, 0.0] moves A, B, C together by [50.0, 0.0, 0.0]
        let mut instances_c = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),
            (2, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),
            (3, [50.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
        ];
        solve_assembly_mates(&mut instances_c, &[mate_ab, mate_bc]);

        assert!((instances_c[0].1[0] - 50.0).abs() < 1e-4, "A should follow dragged C to 50.0, got {:?}", instances_c[0].1);
        assert!((instances_c[1].1[0] - 50.0).abs() < 1e-4, "B should follow dragged C to 50.0, got {:?}", instances_c[1].1);
        assert!((instances_c[2].1[0] - 50.0).abs() < 1e-4, "C should remain at 50.0, got {:?}", instances_c[2].1);
    }

    #[test]
    fn test_fastened_mate_dragged_relative_to_grounded() {
        let mate = AssemblyMateSpec {
            id: 301,
            name: "Fastened1".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 15.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        // When Instance 1 is grounded and Instance 2 is dragged to [100.0, 50.0, 20.0]
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),         // grounded
            (2, [100.0, 50.0, 20.0], [0.0, 0.0, 0.0], true),      // dragged
        ];

        solve_assembly_mates_with_dragged(&mut instances, std::slice::from_ref(&mate), Some(2), 25);

        // Instance 1 must stay at [0, 0, 0]
        assert!(instances[0].1[0].abs() < 1e-4);
        assert!(instances[0].1[1].abs() < 1e-4);
        assert!(instances[0].1[2].abs() < 1e-4);

        // Instance 2 must snap to [0, 0, 15] - it cannot be ripped away from grounded base!
        assert!(instances[1].1[0].abs() < 1e-4);
        assert!(instances[1].1[1].abs() < 1e-4);
        assert!((instances[1].1[2] - 15.0).abs() < 1e-4);

        // Also test solve_assembly_mates (dragged_id: None) with both marked:
        // connected members must not be treated as immovable against each other
        let mut instances2 = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [100.0, 50.0, 20.0], [0.0, 0.0, 0.0], true),
        ];
        solve_assembly_mates(&mut instances2, &[mate]);
        assert!(instances2[0].1[0].abs() < 1e-4);
        assert!(instances2[1].1[0].abs() < 1e-4);
        assert!((instances2[1].1[2] - 15.0).abs() < 1e-4);
    }

    #[test]
    fn test_drag_grounded_base_moves_assembly() {
        let mate = AssemblyMateSpec {
            id: 302,
            name: "Fastened1".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 15.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        // User is dragging Instance 1 (the grounded base) to [50.0, 20.0, 0.0]
        let mut instances = vec![
            (1, [50.0, 20.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [0.0, 0.0, 15.0], [0.0, 0.0, 0.0], false),
        ];

        solve_assembly_mates_with_dragged(&mut instances, &[mate], Some(1), 25);

        // Instance 1 stays at [50, 20, 0], and Instance 2 moves along to [50, 20, 15]!
        assert!((instances[0].1[0] - 50.0).abs() < 1e-4);
        assert!((instances[0].1[1] - 20.0).abs() < 1e-4);
        assert!((instances[1].1[0] - 50.0).abs() < 1e-4);
        assert!((instances[1].1[1] - 20.0).abs() < 1e-4);
        assert!((instances[1].1[2] - 15.0).abs() < 1e-4);
    }

    #[test]
    fn test_slider_mate_dragged_relative_to_grounded() {
        let mate = AssemblyMateSpec {
            id: 303,
            name: "Slider1".to_string(),
            kind: AssemblyMateKind::Slider,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),    // grounded base
            (2, [10.0, 25.0, 42.0], [0.0, 0.0, 0.0], true),  // dragged slider
        ];

        solve_assembly_mates_with_dragged(&mut instances, &[mate], Some(2), 25);

        // Grounded base stays at 0
        assert!(instances[0].1[0].abs() < 1e-4);
        assert!(instances[0].1[1].abs() < 1e-4);
        assert!(instances[0].1[2].abs() < 1e-4);

        // Slider member snaps X and Y to 0, while preserving slide along Z (42.0)!
        assert!(instances[1].1[0].abs() < 1e-4);
        assert!(instances[1].1[1].abs() < 1e-4);
        assert!((instances[1].1[2] - 42.0).abs() < 1e-4);
    }

    #[test]
    fn child_of_slider_and_revolute_propagates_drag_to_parent() {
        // Part 1: Slider chain propagation
        // A (id=1, grounded) has Slider with B (id=2). B has Fastened with C (id=3).
        // Dragging C along Z to 50.0 should pull B to 50.0 along slider axis.
        let mate_ab = AssemblyMateSpec {
            id: 401,
            name: "Slider_AB".to_string(),
            kind: AssemblyMateKind::Slider,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        let mate_bc = AssemblyMateSpec {
            id: 402,
            name: "Fastened_BC".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 2,
            connector_a: MateFrame::default(),
            instance_b: 3,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),    // grounded base A
            (2, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),   // slider B
            (3, [0.0, 0.0, 50.0], [0.0, 0.0, 0.0], true),   // dragged child C
        ];

        solve_assembly_mates_with_dragged(&mut instances, &[mate_ab, mate_bc], Some(3), 25);

        // Grounded A stays at 0
        assert!(instances[0].1[0].abs() < 1e-4);
        assert!(instances[0].1[1].abs() < 1e-4);
        assert!(instances[0].1[2].abs() < 1e-4);

        // Both B and C must move to 50.0 along Z!
        assert!(instances[1].1[0].abs() < 1e-4);
        assert!(instances[1].1[1].abs() < 1e-4);
        assert!((instances[1].1[2] - 50.0).abs() < 1e-4, "B should be pulled along slider to 50.0, got {:?}", instances[1].1);

        assert!(instances[2].1[0].abs() < 1e-4);
        assert!(instances[2].1[1].abs() < 1e-4);
        assert!((instances[2].1[2] - 50.0).abs() < 1e-4, "C should be fastened to B at 50.0, got {:?}", instances[2].1);

        // Part 2: Revolute radial arm propagation
        // A (id=1, grounded) at origin. B (id=2) Revolute on A along +Z.
        // C (id=3) Fastened to B at radial offset [20.0, 0.0, 0.0].
        // Dragging C to [0.0, 20.0, 0.0] rotates parent B around Z by 90 degrees.
        let mate_rev_ab = AssemblyMateSpec {
            id: 403,
            name: "Revolute_AB".to_string(),
            kind: AssemblyMateKind::Revolute,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        let mate_fast_bc = AssemblyMateSpec {
            id: 404,
            name: "Fastened_BC_Radial".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 2,
            connector_a: MateFrame::new([20.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            instance_b: 3,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        let mut instances_rev = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),
            (3, [0.0, 20.0, 0.0], [0.0, 0.0, 0.0], true), // dragged radially to +Y
        ];

        solve_assembly_mates_with_dragged(&mut instances_rev, &[mate_rev_ab, mate_fast_bc], Some(3), 25);

        // Grounded A stays at 0
        assert!(instances_rev[0].1[0].abs() < 1e-4);
        assert!(instances_rev[0].1[1].abs() < 1e-4);

        // B stays at origin and rotates by ~90 degrees around Z
        assert!(instances_rev[1].1[0].abs() < 1e-4);
        assert!(instances_rev[1].1[1].abs() < 1e-4);
        assert!((instances_rev[1].2[2] - 90.0).abs() < 1e-2, "B should rotate 90 deg, got {:?}", instances_rev[1].2);

        // C follows B to [0.0, 20.0, 0.0]
        assert!(instances_rev[2].1[0].abs() < 1e-2, "C X should be ~0, got {:?}", instances_rev[2].1);
        assert!((instances_rev[2].1[1] - 20.0).abs() < 1e-2, "C Y should be ~20, got {:?}", instances_rev[2].1);
    }

    #[test]
    fn test_gear_movement_relation() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),       // Base
            (2, [0.0, 0.0, 0.0], [0.0, 0.0, 45.0], true),      // Gear A dragged to 45 deg
            (3, [50.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),     // Gear B driven
        ];
        let mate_a = AssemblyMateSpec {
            id: 501,
            name: "Rev_A".to_string(),
            kind: AssemblyMateKind::Revolute,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        let mate_b = AssemblyMateSpec {
            id: 502,
            name: "Rev_B".to_string(),
            kind: AssemblyMateKind::Revolute,
            instance_a: 1,
            connector_a: MateFrame::new([50.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            instance_b: 3,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        // Gear relation: ratio 2.0, reverse = true => target angle of B is -2.0 * 45 = -90 deg
        let gear_rel = AssemblyMateSpec::new_movement_relation(
            503,
            "GearRel".to_string(),
            501,
            502,
            1, // Gear
            2.0,
            true,
        );

        solve_assembly_mates_with_dragged(&mut instances, &[mate_a, mate_b, gear_rel], Some(2), 25);

        assert!((instances[1].2[2] - 45.0).abs() < 1e-2, "Gear A should stay at 45 deg, got {:?}", instances[1].2);
        assert!((instances[2].2[2] - (-90.0)).abs() < 1e-2, "Gear B should rotate to -90 deg, got {:?}", instances[2].2);
    }

    #[test]
    fn test_linear_movement_relation() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),       // Base
            (2, [0.0, 0.0, 10.0], [0.0, 0.0, 0.0], true),      // Slider A dragged to 10 mm
            (3, [50.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),     // Slider B driven
        ];
        let mate_a = AssemblyMateSpec {
            id: 601,
            name: "Slider_A".to_string(),
            kind: AssemblyMateKind::Slider,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        let mate_b = AssemblyMateSpec {
            id: 602,
            name: "Slider_B".to_string(),
            kind: AssemblyMateKind::Slider,
            instance_a: 1,
            connector_a: MateFrame::new([50.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            instance_b: 3,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        // Linear relation: ratio 3.0, reverse = false => slide of B is 3.0 * 10 = 30 mm
        let linear_rel = AssemblyMateSpec::new_movement_relation(
            603,
            "LinearRel".to_string(),
            601,
            602,
            2, // Linear
            3.0,
            false,
        );

        solve_assembly_mates_with_dragged(&mut instances, &[mate_a, mate_b, linear_rel], Some(2), 25);

        assert!((instances[1].1[2] - 10.0).abs() < 1e-4);
        assert!((instances[2].1[2] - 30.0).abs() < 1e-4, "Slider B should travel to 30 mm, got {:?}", instances[2].1);
    }

    #[test]
    fn test_rack_and_pinion_movement_relation() {
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),       // Base
            (2, [0.0, 0.0, 0.0], [0.0, 0.0, 90.0], true),      // Pinion dragged to 90 deg (PI/2 rad)
            (3, [50.0, 0.0, 0.0], [0.0, 0.0, 0.0], false),     // Rack driven
        ];
        let mate_pinion = AssemblyMateSpec {
            id: 701,
            name: "Pinion_Mate".to_string(),
            kind: AssemblyMateKind::Revolute,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        let mate_rack = AssemblyMateSpec {
            id: 702,
            name: "Rack_Mate".to_string(),
            kind: AssemblyMateKind::Slider,
            instance_a: 1,
            connector_a: MateFrame::new([50.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            instance_b: 3,
            connector_b: MateFrame::default(),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        // Pitch = 10.0 mm/rad. For 90 deg (PI/2 rad), rack travel = 10.0 * PI / 2 ~ 15.70796 mm
        let rp_rel = AssemblyMateSpec::new_movement_relation(
            703,
            "RackAndPinionRel".to_string(),
            701,
            702,
            3, // RackAndPinion
            10.0,
            false,
        );

        solve_assembly_mates_with_dragged(&mut instances, &[mate_pinion, mate_rack, rp_rel], Some(2), 25);

        let expected_slide = 10.0 * std::f64::consts::FRAC_PI_2;
        assert!((instances[2].1[2] - expected_slide).abs() < 1e-3, "Rack slide should be {expected_slide}, got {:?}", instances[2].1);
    }

    #[test]
    fn test_virtual_assembly_origin_grounded() {
        // Instance 0 is not in instances, but mate references instance_a == 0
        let mut instances = vec![
            (1, [50.0, 50.0, 50.0], [0.0, 0.0, 0.0], false),
        ];
        let mate = AssemblyMateSpec {
            id: 801,
            name: "Fastened_Origin".to_string(),
            kind: AssemblyMateKind::Fastened,
            instance_a: 0, // virtual world origin
            connector_a: MateFrame::default(),
            instance_b: 1,
            connector_b: MateFrame::default(),
            offset_mm: 12.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        solve_assembly_mates(&mut instances, &[mate]);

        // Virtual origin 0 is at [0, 0, 0], instance 1 is fastened with offset 12 along Z
        assert_eq!(instances.len(), 1);
        assert!(instances[0].1[0].abs() < 1e-4);
        assert!(instances[0].1[1].abs() < 1e-4);
        assert!((instances[0].1[2] - 12.0).abs() < 1e-4);
    }

    #[test]
    fn test_drag_revolute_child_directly() {
        // Base instance 1 is grounded at origin.
        // Instance 2 is connected to Base via Revolute mate.
        // The mate reference on Instance 2 has an offset of [10.0, 0.0, 0.0] relative to its origin.
        let mate = AssemblyMateSpec {
            id: 901,
            name: "Revolute_Direct_Drag".to_string(),
            kind: AssemblyMateKind::Revolute,
            instance_a: 1,
            connector_a: MateFrame::default(),
            instance_b: 2,
            connector_b: MateFrame::new([10.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };

        // User directly drags child instance 2 to [0.0, -10.0, 0.0]
        let mut instances = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),        // Grounded
            (2, [0.0, -10.0, 0.0], [0.0, 0.0, 0.0], true),      // Dragged child
        ];

        solve_assembly_mates_with_dragged(&mut instances, &[mate], Some(2), 25);

        // Grounded base stays at 0
        assert!(instances[0].1[0].abs() < 1e-4);
        assert!(instances[0].1[1].abs() < 1e-4);
        assert!(instances[0].1[2].abs() < 1e-4);

        // Child origin remains at [0.0, -10.0, 0.0]
        assert!(instances[1].1[0].abs() < 1e-3, "Expected X near 0, got {}", instances[1].1[0]);
        assert!((instances[1].1[1] - (-10.0)).abs() < 1e-3, "Expected Y near -10, got {}", instances[1].1[1]);
        assert!(instances[1].1[2].abs() < 1e-3, "Expected Z near 0, got {}", instances[1].1[2]);

        // Child rotation rotates ~90 degrees around Z
        assert!((instances[1].2[2] - 90.0).abs() < 1e-2, "Expected 90 deg rotation around Z, got {:?}", instances[1].2);
    }

    fn rev_mate(id: u64, a: u64, ca: MateFrame, b: u64, cb: MateFrame) -> AssemblyMateSpec {
        AssemblyMateSpec {
            id,
            name: format!("Revolute {id}"),
            kind: AssemblyMateKind::Revolute,
            instance_a: a,
            connector_a: ca,
            instance_b: b,
            connector_b: cb,
            ..Default::default()
        }
    }

    fn pose_of(t: [f64; 3], r: [f64; 3]) -> Pose {
        Pose::from_wire(t, r)
    }

    #[test]
    fn euler_continuity_roundtrip_and_no_flip() {
        // A rotation stepping through the XYZ gimbal region keeps continuous wire values.
        let mut prev = [0.0, 0.0, 0.0];
        for step in 0..=72 {
            let ang = (step as f64) * 5.0_f64.to_radians();
            let q = DQuat::from_axis_angle(DVec3::new(0.3, 1.0, 0.2).normalize(), ang);
            let e = quat_to_euler_deg_near(q, prev);
            let back = pose_of([0.0; 3], e).q;
            assert!(back.dot(q).abs() > 1.0 - 1e-9, "round trip failed at step {step}: {e:?}");
            if step > 0 {
                for k in 0..3 {
                    assert!((e[k] - prev[k]).abs() < 60.0, "euler jump at step {step}: {prev:?} -> {e:?}");
                }
            }
            prev = e;
        }
    }

    /// Two plates with one hole each, connected by a revolute mate, NOTHING grounded.
    /// Spinning the top plate about the hole axis must leave the bottom plate exactly in place,
    /// keep the mate satisfied and never flip Euler angles.
    #[test]
    fn ungrounded_revolute_pair_spin_drag_is_stable() {
        let hole_a = MateFrame::new([30.0, 0.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let hole_b = MateFrame::new([30.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let mate = rev_mate(10, 1, hole_a, 2, hole_b);
        let a0 = ([12.0, -4.0, 0.0], [0.0, 0.0, 17.0]);
        let mut inst = vec![(1, a0.0, a0.1, false), (2, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false)];
        // Settle once (static solve snaps B onto A's hole).
        let rep = solve_assembly_mates(&mut inst, std::slice::from_ref(&mate));
        assert!(rep.accepted && rep.converged, "{rep:?}");
        let a_settled = (inst[0].1, inst[0].2);
        let b_start = pose_of(inst[1].1, inst[1].2);
        let wa = Frame::local(&hole_a).world(&pose_of(inst[0].1, inst[0].2));
        let mut prev_rot = inst[1].2;
        for step in 1..=40 {
            // Client-style target: rotate B's start pose about the hole axis (absolute from start).
            let ang = (step as f64) * 9.5_f64.to_radians();
            let rot = DQuat::from_axis_angle(wa.z, ang);
            let tgt = b_start.rotate_about(rot, wa.o);
            inst[1].1 = tgt.t.to_array();
            inst[1].2 = quat_to_euler_deg_near(tgt.q, inst[1].2);
            inst[1].3 = true;
            let rep = solve_assembly_mates_with_dragged(&mut inst, std::slice::from_ref(&mate), Some(2), 25);
            assert!(rep.accepted && rep.converged && rep.drag_target_reached, "step {step}: {rep:?}");
            assert!(rep.max_residual < 1e-6);
            for k in 0..3 {
                assert!((inst[0].1[k] - a_settled.0[k]).abs() < 1e-9, "A moved at step {step}");
                assert!((inst[0].2[k] - a_settled.1[k]).abs() < 1e-9, "A rotated at step {step}");
                assert!((inst[1].2[k] - prev_rot[k]).abs() < 30.0, "Euler flip at step {step}: {prev_rot:?} -> {:?}", inst[1].2);
            }
            prev_rot = inst[1].2;
        }
    }

    /// Dragging the top plate by translation moves the other plate along (minimal motion:
    /// translation only, no spin), and re-solving the same target is idempotent (no jitter).
    #[test]
    fn ungrounded_revolute_pair_translate_drag_minimal_motion() {
        let hole_a = MateFrame::new([30.0, 0.0, 5.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let hole_b = MateFrame::new([30.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let mate = rev_mate(11, 1, hole_a, 2, hole_b);
        let mut inst = vec![(1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], false), (2, [0.0, 0.0, 5.0], [0.0, 0.0, 33.0], false)];
        // B's hole must sit on A's hole: B at rotation 33 deg about its own hole needs its origin
        // placed accordingly; let the static solve settle it first.
        solve_assembly_mates(&mut inst, std::slice::from_ref(&mate));
        let b_rot = inst[1].2;
        for step in 1..=10 {
            let mut work = inst.clone();
            work[1].1[0] += 3.0 * step as f64;
            work[1].1[1] -= 1.0 * step as f64;
            work[1].3 = true;
            let rep = solve_assembly_mates_with_dragged(&mut work, std::slice::from_ref(&mate), Some(2), 25);
            assert!(rep.accepted && rep.converged, "{rep:?}");
            assert!((work[0].1[0] - 3.0 * step as f64).abs() < 1e-6, "A should translate along: {:?}", work[0].1);
            assert!((work[0].1[1] + 1.0 * step as f64).abs() < 1e-6);
            for k in 0..3 {
                assert!(work[0].2[k].abs() < 1e-6, "A must not spin: {:?}", work[0].2);
                assert!((work[1].2[k] - b_rot[k]).abs() < 1e-9);
            }
            let again = {
                let mut w2 = work.clone();
                solve_assembly_mates_with_dragged(&mut w2, std::slice::from_ref(&mate), Some(2), 25);
                w2
            };
            for i in 0..2 {
                for k in 0..3 {
                    assert!((again[i].1[k] - work[i].1[k]).abs() < 1e-9);
                    assert!((again[i].2[k] - work[i].2[k]).abs() < 1e-9);
                }
            }
        }
    }

    /// Multi-instance drag through the new API: both dragged instances are pinned, the third
    /// follows; nothing grounded.
    #[test]
    fn multi_drag_pins_all_dragged_instances() {
        let m1 = AssemblyMateSpec { id: 1, kind: AssemblyMateKind::Fastened, instance_a: 1, instance_b: 3, offset_mm: 10.0, ..Default::default() };
        let mut inst = vec![
            AssemblySolveInstance { dragged: true, ..AssemblySolveInstance::new(1, [5.0, 0.0, 0.0], [0.0, 0.0, 0.0]) },
            AssemblySolveInstance { dragged: true, ..AssemblySolveInstance::new(2, [50.0, 0.0, 0.0], [0.0, 0.0, 0.0]) },
            AssemblySolveInstance::new(3, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0]),
        ];
        let rep = solve_assembly(&mut inst, &[m1], 25);
        assert!(rep.accepted && rep.drag_target_reached);
        assert_eq!(inst[0].translation_mm, [5.0, 0.0, 0.0]);
        assert_eq!(inst[1].translation_mm, [50.0, 0.0, 0.0]);
        assert!((inst[2].translation_mm[0] - 5.0).abs() < 1e-9);
        assert!((inst[2].translation_mm[2] - 10.0).abs() < 1e-9);
    }

    #[test]
    fn over_constrained_set_is_reported_not_applied() {
        let m1 = AssemblyMateSpec { id: 1, kind: AssemblyMateKind::Fastened, instance_a: 1, instance_b: 2, offset_mm: 10.0, ..Default::default() };
        let m2 = AssemblyMateSpec { id: 2, kind: AssemblyMateKind::Fastened, instance_a: 1, instance_b: 2, offset_mm: 25.0, ..Default::default() };
        let mut inst = vec![
            AssemblySolveInstance { grounded: true, ..AssemblySolveInstance::new(1, [0.0; 3], [0.0; 3]) },
            AssemblySolveInstance::new(2, [3.0, 4.0, 5.0], [10.0, 0.0, 0.0]),
        ];
        let before = inst.clone();
        let rep = solve_assembly(&mut inst, &[m1, m2], 25);
        assert!(!rep.accepted);
        assert!(!rep.converged);
        assert!(rep.unsatisfied_mates.contains(&1) || rep.unsatisfied_mates.contains(&2));
        assert_eq!(inst, before, "rejected solve must keep previous poses");
    }

    #[test]
    fn degenerate_inputs_do_not_panic() {
        let zero_axis = MateFrame::new([0.0; 3], [0.0, 0.0, 1e-30], [0.0; 3]);
        let nan_frame = MateFrame::new([f64::NAN, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
        let mates = vec![
            AssemblyMateSpec { id: 1, kind: AssemblyMateKind::Revolute, instance_a: 1, connector_a: zero_axis, instance_b: 2, connector_b: zero_axis, ..Default::default() },
            AssemblyMateSpec { id: 2, kind: AssemblyMateKind::Fastened, instance_a: 2, instance_b: 2, ..Default::default() },
            AssemblyMateSpec { id: 3, kind: AssemblyMateKind::Slider, instance_a: 1, instance_b: 99, ..Default::default() },
            AssemblyMateSpec { id: 4, kind: AssemblyMateKind::Planar, instance_a: 1, connector_a: nan_frame, instance_b: 2, ..Default::default() },
            AssemblyMateSpec::new_movement_relation(5, "Gear".into(), 1, 777, 1, 2.0, false),
            AssemblyMateSpec::new_movement_relation(6, "Gear".into(), 1, 1, 1, 0.0, false),
            AssemblyMateSpec::new_movement_relation(7, "Bogus".into(), 1, 3, 9, 1.0, false),
        ];
        let mut inst = vec![
            (1, [0.0, 0.0, 0.0], [0.0, 0.0, 0.0], true),
            (2, [10.0, 0.0, 0.0], [0.0, 90.0, 0.0], false),
            (3, [f64::NAN, 0.0, 0.0], [0.0, 0.0, 0.0], false),
        ];
        let rep = solve_assembly_mates(&mut inst, &mates);
        let bad: Vec<u64> = rep.invalid_mates.iter().map(|(id, _)| *id).collect();
        for id in [2, 3, 4, 5, 6, 7] {
            assert!(bad.contains(&id), "mate {id} should be reported invalid: {:?}", rep.invalid_mates);
        }
        assert!(!bad.contains(&1));
        // The degenerate-axis revolute falls back to +Z and is solved.
        assert!(rep.accepted, "{rep:?}");
        assert!(inst[1].1.iter().all(|v| v.is_finite()) && inst[1].2.iter().all(|v| v.is_finite()));
        assert!(inst[1].1[0].abs() < 1e-6);
        assert!(inst[2].1[0].is_nan(), "non-finite instance is left untouched");
    }

    #[test]
    fn antiparallel_axes_are_snapped() {
        let mate = AssemblyMateSpec { id: 1, kind: AssemblyMateKind::Revolute, instance_a: 1, instance_b: 2, ..Default::default() };
        let mut inst = vec![(1, [0.0; 3], [0.0; 3], true), (2, [5.0, 5.0, 5.0], [180.0, 0.0, 0.0], false)];
        let rep = solve_assembly_mates(&mut inst, &[mate]);
        assert!(rep.accepted && rep.converged, "{rep:?}");
        let q = pose_of(inst[1].1, inst[1].2).q;
        assert!((q * DVec3::Z).dot(DVec3::Z) > 1.0 - 1e-9);
    }

    #[test]
    fn gear_relation_drag_from_either_side() {
        let mate_a = AssemblyMateSpec { id: 1, kind: AssemblyMateKind::Revolute, instance_a: 1, instance_b: 2, ..Default::default() };
        let mate_b = AssemblyMateSpec {
            id: 2,
            kind: AssemblyMateKind::Revolute,
            instance_a: 1,
            connector_a: MateFrame::new([40.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
            instance_b: 3,
            ..Default::default()
        };
        let gear = AssemblyMateSpec::new_movement_relation(3, "G".into(), 1, 2, 1, 2.0, false);
        // Drag driven gear (instance 3) to 60 deg: driver follows at 30 deg.
        let mut inst = vec![
            (1, [0.0; 3], [0.0; 3], true),
            (2, [0.0; 3], [0.0; 3], false),
            (3, [40.0, 0.0, 0.0], [0.0, 0.0, 60.0], true),
        ];
        let rep = solve_assembly_mates_with_dragged(&mut inst, &[mate_a, mate_b, gear], Some(3), 25);
        assert!(rep.accepted && rep.converged, "{rep:?}");
        assert!((inst[1].2[2] - 30.0).abs() < 1e-4, "{:?}", inst[1].2);
        assert!((inst[2].2[2] - 60.0).abs() < 1e-6);
    }
}
