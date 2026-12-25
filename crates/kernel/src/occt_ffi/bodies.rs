//! References by persistent name, curves in space, lofts, surfaces and sheet metal.

use std::ffi::{c_char, c_int};
use std::ptr::{NonNull, null_mut};
use std::slice;

use inventia_math::{DVec3, PlaneFrame3};
use inventia_protocol::{BendLine, CutKeep, EdgePin, EdgeRef, FacePin, FaceRef, PartId};

use super::{OcctShape, OcctShapeHandle, OcctWireSegC, delete_raw_array, take_c_error};
use crate::KernelError;
use crate::memo::{self, Key, Op};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct EdgePinC {
    src: u32,
    local_id: u32,
    midpoint_mm: [f64; 3],
    key: u64,
    faces: [u64; 2],
    siblings: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FacePinC {
    local_id: u32,
    centroid_mm: [f64; 3],
    normal: [f64; 3],
    key: u64,
    planar: c_int,
}

/// A curve in space with the tag its surface is named from.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Curve3 {
    kind: u32,
    a: [f64; 3],
    b: [f64; 3],
    c: [f64; 3],
    d: [f64; 3],
    radius: f64,
    tag: u64,
}

impl Curve3 {
    /// A profile segment drawn on `frame`.
    pub fn from_seg(frame: &PlaneFrame3, s: &OcctWireSegC, tag: u64) -> Self {
        let at = |p: [f64; 2]| (frame.origin + frame.u_axis * p[0] + frame.v_axis * p[1]).to_array();
        match s.kind {
            0 => Self { kind: 0, a: at(s.p0), b: at(s.p1), tag, ..Default::default() },
            1 => Self { kind: 1, a: at(s.p0), b: at(s.pmid), c: at(s.p1), tag, ..Default::default() },
            3 => Self { kind: 3, a: at(s.p0), b: at(s.pmid), c: at(s.c2), d: at(s.p1), tag, ..Default::default() },
            _ => Self { kind: 2, a: at(s.p0), b: frame.normal.to_array(), c: frame.u_axis.to_array(), radius: s.pmid[0], tag, ..Default::default() },
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SheetEdgeC {
    p0: [f64; 3],
    p1: [f64; 3],
    n: [f64; 3],
    o: [f64; 3],
    thickness_mm: f64,
}

/// A straight edge of a plate.
#[derive(Clone, Copy, Debug)]
pub struct SheetEdge {
    pub p0: DVec3,
    pub p1: DVec3,
    /// Outward normal of the plate's face the edge belongs to.
    pub normal: DVec3,
    /// Away from the plate, in that face.
    pub outward: DVec3,
    pub thickness_mm: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BendC {
    p0: [f64; 3],
    p1: [f64; 3],
    angle_rad: f64,
    radius_mm: f64,
}

type Handle = *const OcctShapeHandle;
type Out = *mut OcctShapeHandle;
type Err = *mut *mut c_char;

unsafe extern "C" {
    fn occt_resolve_edges(shape: Handle, refs: *const EdgePinC, n: usize, only_key: c_int, out: *mut *mut EdgePinC, out_n: *mut usize, err: Err) -> c_int;
    fn occt_free_edge_pins(pins: *mut EdgePinC);
    fn occt_resolve_face(shape: Handle, pin: *mut FacePinC, only_key: c_int) -> c_int;
    fn occt_has_solid(shape: Handle) -> c_int;
    fn occt_contains(h: *const OcctShapeHandle, p: *const f64, tolerance: f64) -> c_int;
    fn occt_bounds(shape: Handle, out: *mut f64) -> c_int;
    fn occt_curves(curves: *const Curve3, n: usize, err: Err) -> Out;
    fn occt_edge_curves(shape: Handle, ids: *const u32, n: usize, err: Err) -> Out;
    fn occt_join_curves(sets: *const Handle, n: usize, err: Err) -> Out;
    fn occt_face_border(shape: Handle, id: u32, index: usize, err: Err) -> Out;
    fn occt_point(at: *const f64) -> Out;
    fn occt_curves_extrude(curves: Handle, from: *const f64, along: *const f64, feature_id: u64, err: Err) -> Out;
    fn occt_curves_revolve(curves: Handle, origin: *const f64, dir: *const f64, angle_rad: f64, symmetric: c_int, feature_id: u64, err: Err) -> Out;
    fn occt_curves_sweep(curves: Handle, path: Handle, feature_id: u64, err: Err) -> Out;
    fn occt_curves_fill(curves: Handle, feature_id: u64, err: Err) -> Out;
    fn occt_loft(sections: *const Handle, n: usize, solid: c_int, ruled: c_int, feature_id: u64, err: Err) -> Out;
    fn occt_offset_faces(shape: Handle, ids: *const u32, n: usize, distance_mm: f64, feature_id: u64, err: Err) -> Out;
    fn occt_shell(solid: Handle, ids: *const u32, n: usize, thickness_mm: f64, outside: c_int, feature_id: u64, err: Err) -> Out;
    fn occt_place_copy(shape: Handle, translation: *const f64, rotation_rad: *const f64, mark: u64, err: Err) -> Out;
    fn occt_thicken(surface: Handle, thickness_mm: f64, symmetric: c_int, feature_id: u64, err: Err) -> Out;
    fn occt_split(target: Handle, tool: Handle, keep: c_int, feature_id: u64, err: Err) -> Out;
    fn occt_plane_face(origin: *const f64, u: *const f64, normal: *const f64, half_size_mm: f64, feature_id: u64, err: Err) -> Out;
    fn occt_sew(shapes: *const Handle, n: usize, tolerance_mm: f64, err: Err) -> Out;
    fn occt_explode_bodies(shape: Handle, out: *mut *mut Out, n: *mut usize, err: Err) -> c_int;
    fn occt_sheet_edge(shape: Handle, id: u32, out: *mut SheetEdgeC, err: Err) -> c_int;
    fn occt_unfold(shape: Handle, face: u32, thickness_mm: f64, k: f64, feature_id: u64, bends: *mut *mut BendC, n: *mut usize, thickness: *mut f64, err: Err) -> Out;
    fn occt_free_bends(bends: *mut BendC);
}

/// Runs one shape-making call.
fn made(call: impl FnOnce(Err) -> Out) -> Result<OcctShape, KernelError> {
    let mut err: *mut c_char = null_mut();
    let raw = call(&mut err);
    NonNull::new(raw).map(OcctShape::own).ok_or_else(|| take_c_error(err, "The operation failed"))
}

fn handles(shapes: &[&OcctShape]) -> Vec<Handle> {
    shapes.iter().map(|s| s.raw() as Handle).collect()
}

fn tags<'a>(shapes: &'a [&OcctShape]) -> impl ExactSizeIterator<Item = u64> + 'a {
    shapes.iter().map(|s| s.tag)
}

impl OcctShape {
    /// The edges `refs` stand for, as `(index into refs, edge of part `part_id`)`; a reference may
    /// be answered by several edges or none. `only_key` looks by persistent name alone.
    pub fn find_edges(&self, part_id: PartId, refs: &[EdgeRef], only_key: bool) -> Result<Vec<(usize, EdgeRef)>, KernelError> {
        let key = refs.iter().fold(Key::new(Op::FindEdges).shape(self).int(u64::from(only_key)).int(u64::from(part_id)).edges(refs), |k, r| {
            k.int(r.pin.key).int(r.pin.faces[0]).int(r.pin.faces[1]).int(u64::from(r.pin.siblings))
        });
        memo::edges(key, || {
            let input: Vec<EdgePinC> = refs
                .iter()
                .map(|r| EdgePinC { src: 0, local_id: r.local_edge_index, midpoint_mm: r.midpoint_mm, key: r.pin.key, faces: r.pin.faces, siblings: r.pin.siblings })
                .collect();
            let (mut out, mut n, mut err) = (null_mut(), 0, null_mut());
            if unsafe { occt_resolve_edges(self.raw(), input.as_ptr(), input.len(), only_key.into(), &mut out, &mut n, &mut err) } == 0 {
                return Err(take_c_error(err, "Looking up edges failed"));
            }
            let found = if n == 0 { Vec::new() } else { unsafe { slice::from_raw_parts(out, n) }.to_vec() };
            unsafe { occt_free_edge_pins(out) };
            Ok(found
                .into_iter()
                .map(|p| {
                    let edge = EdgeRef {
                        part_id,
                        edge_id: part_id * 10_000 + p.local_id,
                        local_edge_index: p.local_id,
                        midpoint_mm: p.midpoint_mm,
                        pin: EdgePin { key: p.key, faces: p.faces, siblings: p.siblings },
                    };
                    (p.src as usize, edge)
                })
                .collect())
        })
    }

    /// The face `r` stands for and whether it is flat.
    pub fn find_face(&self, part_id: PartId, r: &FaceRef, only_key: bool) -> Option<(FaceRef, bool)> {
        let key = Key::new(Op::FindFace).shape(self).int(u64::from(part_id)).int(u64::from(r.face_id % 10_000)).nums(&r.centroid_mm).nums(&r.normal).int(r.pin.key).int(u64::from(only_key));
        memo::face(key, || {
            let mut p = FacePinC { local_id: r.face_id % 10_000, centroid_mm: r.centroid_mm, normal: r.normal, key: r.pin.key, planar: 0 };
            (unsafe { occt_resolve_face(self.raw(), &mut p, only_key.into()) } != 0).then(|| {
                let face = FaceRef { part_id, face_id: part_id * 10_000 + p.local_id, centroid_mm: p.centroid_mm, normal: p.normal, pin: FacePin { key: p.key } };
                (face, p.planar != 0)
            })
        })
    }

    /// A solid rather than a surface.
    pub fn has_solid(&self) -> bool {
        memo::flag(Key::new(Op::HasSolid).shape(self), || unsafe { occt_has_solid(self.raw()) != 0 })
    }

    /// Whether `p` is inside a solid of the shape, more than `tolerance_mm` from its surface.
    pub fn contains(&self, p: DVec3, tolerance_mm: f64) -> bool {
        unsafe { occt_contains(self.raw(), p.to_array().as_ptr(), tolerance_mm) != 0 }
    }

    /// Corners of a box around the shape.
    pub fn bounds(&self) -> Option<(DVec3, DVec3)> {
        let mut b = [0.0; 6];
        (unsafe { occt_bounds(self.raw(), b.as_mut_ptr()) } != 0).then(|| (DVec3::from_slice(&b[..3]), DVec3::from_slice(&b[3..])))
    }

    /// `curves` joined end to end.
    pub fn curves(curves: &[Curve3]) -> Result<Self, KernelError> {
        let key = curves.iter().fold(Key::new(Op::Curves).int(curves.len() as u64), |k, c| {
            k.int(u64::from(c.kind)).nums(&c.a).nums(&c.b).nums(&c.c).num(c.radius).int(c.tag)
        });
        memo::shape(key, || made(|e| unsafe { occt_curves(curves.as_ptr(), curves.len(), e) }))
    }

    /// Edges of this shape (by local id) joined end to end.
    pub fn edge_curves(&self, local_ids: &[u32]) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::EdgeCurves).shape(self).list(local_ids.iter().map(|&i| u64::from(i))), || {
            made(|e| unsafe { occt_edge_curves(self.raw(), local_ids.as_ptr(), local_ids.len(), e) })
        })
    }

    pub fn join_curves(sets: &[&OcctShape]) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::JoinCurves).list(tags(sets)), || {
            let h = handles(sets);
            made(|e| unsafe { occt_join_curves(h.as_ptr(), h.len(), e) })
        })
    }

    /// Borders of a face: the outer one first, then its holes.
    pub fn face_borders(&self, local_id: u32) -> Result<Vec<Self>, KernelError> {
        memo::shapes(Key::new(Op::FaceBorders).shape(self).int(u64::from(local_id)), || {
            let mut out = Vec::new();
            loop {
                let mut err: *mut c_char = null_mut();
                match NonNull::new(unsafe { occt_face_border(self.raw(), local_id, out.len(), &mut err) }) {
                    Some(p) => out.push(Self::own(p)),
                    None if err.is_null() => return Ok(out),
                    None => return Err(take_c_error(err, "Reading the face failed")),
                }
            }
        })
    }

    pub fn point(at: DVec3) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Point).vec(at), || made(|_| unsafe { occt_point(at.to_array().as_ptr()) }))
    }

    pub fn curves_extrude(&self, from: DVec3, along: DVec3, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::CurvesExtrude).shape(self).vec(from).vec(along).int(feature_id), || {
            made(|e| unsafe { occt_curves_extrude(self.raw(), from.to_array().as_ptr(), along.to_array().as_ptr(), feature_id, e) })
        })
    }

    pub fn curves_revolve(&self, origin: DVec3, dir: DVec3, angle_rad: f64, symmetric: bool, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::CurvesRevolve).shape(self).vec(origin).vec(dir).num(angle_rad).int(symmetric.into()).int(feature_id), || {
            made(|e| unsafe { occt_curves_revolve(self.raw(), origin.to_array().as_ptr(), dir.to_array().as_ptr(), angle_rad, symmetric.into(), feature_id, e) })
        })
    }

    pub fn curves_sweep(&self, path: &Self, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::CurvesSweep).shape(self).shape(path).int(feature_id), || made(|e| unsafe { occt_curves_sweep(self.raw(), path.raw(), feature_id, e) }))
    }

    pub fn curves_fill(&self, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::CurvesFill).shape(self).int(feature_id), || made(|e| unsafe { occt_curves_fill(self.raw(), feature_id, e) }))
    }

    /// Through outlines (from [`OcctShape::curves`] and the like) and end points, in order.
    pub fn loft(sections: &[&OcctShape], solid: bool, ruled: bool, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Loft).list(tags(sections)).int(solid.into()).int(ruled.into()).int(feature_id), || {
            let h = handles(sections);
            made(|e| unsafe { occt_loft(h.as_ptr(), h.len(), solid.into(), ruled.into(), feature_id, e) })
        })
    }

    pub fn offset_faces(&self, local_ids: &[u32], distance_mm: f64, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::OffsetFaces).shape(self).list(local_ids.iter().map(|&i| u64::from(i))).num(distance_mm).int(feature_id), || {
            made(|e| unsafe { occt_offset_faces(self.raw(), local_ids.as_ptr(), local_ids.len(), distance_mm, feature_id, e) })
        })
    }

    /// Hollowed out; the faces `open` stay open.
    pub fn shell(&self, open: &[u32], thickness_mm: f64, outside: bool, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Shell).shape(self).list(open.iter().map(|&i| u64::from(i))).num(thickness_mm).int(outside.into()).int(feature_id), || {
            made(|e| unsafe { occt_shell(self.raw(), open.as_ptr(), open.len(), thickness_mm, outside.into(), feature_id, e) })
        })
    }

    /// Like `transform`, for a body that exists beside this one: its faces have names of their
    /// own, different for every `mark`.
    pub fn copied(&self, translation: DVec3, rotation_rad: DVec3, mark: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Copy).shape(self).vec(translation).vec(rotation_rad).int(mark), || {
            made(|e| unsafe { occt_place_copy(self.raw(), translation.to_array().as_ptr(), rotation_rad.to_array().as_ptr(), mark, e) })
        })
    }

    pub fn thicken(&self, thickness_mm: f64, symmetric: bool, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Thicken).shape(self).num(thickness_mm).int(symmetric.into()).int(feature_id), || {
            made(|e| unsafe { occt_thicken(self.raw(), thickness_mm, symmetric.into(), feature_id, e) })
        })
    }

    /// Cut by the faces of `tool`; the pieces kept, in one shape.
    pub fn split(&self, tool: &Self, keep: CutKeep, feature_id: u64) -> Result<Self, KernelError> {
        let side = match keep {
            CutKeep::Both => 0,
            CutKeep::Front => 1,
            CutKeep::Back => 2,
        };
        memo::shape(Key::new(Op::Split).shape(self).shape(tool).int(side as u64).int(feature_id), || made(|e| unsafe { occt_split(self.raw(), tool.raw(), side, feature_id, e) }))
    }

    pub fn plane_face(frame: &PlaneFrame3, half_size_mm: f64, feature_id: u64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::PlaneFace).frame(frame).num(half_size_mm).int(feature_id), || {
            let (o, u, n) = (frame.origin.to_array(), frame.u_axis.to_array(), frame.normal.to_array());
            made(|e| unsafe { occt_plane_face(o.as_ptr(), u.as_ptr(), n.as_ptr(), half_size_mm, feature_id, e) })
        })
    }

    pub fn sew(shapes: &[&OcctShape], tolerance_mm: f64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Sew).list(tags(shapes)).num(tolerance_mm), || {
            let h = handles(shapes);
            made(|e| unsafe { occt_sew(h.as_ptr(), h.len(), tolerance_mm, e) })
        })
    }

    /// Solids and connected surfaces, each on its own.
    pub fn explode_bodies(&self) -> Result<Vec<Self>, KernelError> {
        memo::shapes(Key::new(Op::ExplodeBodies).shape(self), || {
            let (mut out, mut n, mut err) = (null_mut(), 0, null_mut());
            if unsafe { occt_explode_bodies(self.raw(), &mut out, &mut n, &mut err) } == 0 {
                return Err(take_c_error(err, "Separating the bodies failed"));
            }
            let bodies = if n == 0 { Vec::new() } else { unsafe { slice::from_raw_parts(out, n) }.iter().filter_map(|&p| NonNull::new(p).map(Self::own)).collect() };
            unsafe { delete_raw_array(out) };
            Ok(bodies)
        })
    }

    pub fn sheet_edge(&self, local_id: u32) -> Result<SheetEdge, KernelError> {
        let (mut e, mut err) = (SheetEdgeC::default(), null_mut());
        if unsafe { occt_sheet_edge(self.raw(), local_id, &mut e, &mut err) } == 0 {
            return Err(take_c_error(err, "Reading the edge failed"));
        }
        let v = DVec3::from_array;
        Ok(SheetEdge { p0: v(e.p0), p1: v(e.p1), normal: v(e.n), outward: v(e.o), thickness_mm: e.thickness_mm })
    }

    /// The flat plate (on the XY plane, top face at z = 0), its bends and its thickness.
    pub fn unfold(&self, local_face: u32, thickness_mm: f64, k_factor: f64, feature_id: u64) -> Result<(Self, Vec<BendLine>, f64), KernelError> {
        memo::flat(Key::new(Op::Unfold).shape(self).int(local_face.into()).num(thickness_mm).num(k_factor).int(feature_id), || {
            let (mut bends, mut n, mut t) = (null_mut(), 0, 0.0);
            let shape = made(|e| unsafe { occt_unfold(self.raw(), local_face, thickness_mm, k_factor, feature_id, &mut bends, &mut n, &mut t, e) })?;
            let lines = if n == 0 { Vec::new() } else { unsafe { slice::from_raw_parts(bends, n) }.to_vec() };
            unsafe { occt_free_bends(bends) };
            let lines = lines.iter().map(|b| BendLine { start_mm: b.p0, end_mm: b.p1, angle_deg: b.angle_rad.to_degrees(), radius_mm: b.radius_mm }).collect();
            Ok((shape, lines, t))
        })
    }
}
