#![allow(unsafe_code)]

use std::ffi::{CStr, CString, c_char, c_int};
use std::path::Path;
use std::ptr::NonNull;
use std::slice;

use inventia_math::{Aabb3, DVec3, PlaneFrame3, Vec3};
use inventia_protocol::{
    BRepSceneMesh, BooleanOp, ChamferMode, EdgePolyline, EdgeRef, ExtrudeMode, FaceDescriptor,
    FaceSurfaceKind,
};

use crate::KernelError;
use std::sync::{Arc, OnceLock};

use crate::cache::{CacheKey, GeometryCache};
use crate::memo::{self, Key, Op};

mod bodies;
pub use bodies::{Curve3, SheetEdge};

#[repr(C)]
struct OcctShapeHandle {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct OcctWireSegC {
    pub kind: u32,
    pub p0: [f64; 2],
    pub pmid: [f64; 2],
    pub p1: [f64; 2],
    /// Second control point of a cubic Bezier curve (the first is `pmid`).
    pub c2: [f64; 2],
}

pub type OcctWireSeg2DC = OcctWireSegC;

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct OcctWireLoopC {
    pub segs: *const OcctWireSegC,
    pub num_segs: usize,
    pub parent_loop: i32,
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct OcctSpineSeg3DC {
    pub p0: [f64; 3],
    pub p1: [f64; 3],
    pub is_arc: c_int,
    pub mid: [f64; 3],
}

#[repr(C)]
#[derive(Copy, Clone, Debug)]
pub struct OcctEdgeRefC {
    pub local_edge_index: u32,
    pub midpoint_mm: [f64; 3],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub struct OcctMassPropsC {
    pub volume_mm3: f64,
    pub surface_area_mm2: f64,
    pub center_of_mass_mm: [f64; 3],
    pub inertia_at_com_mm5: [[f64; 3]; 3],
}

#[repr(C)]
struct OcctStepPartC {
    shape: *const OcctShapeHandle,
    name_utf8: *const c_char,
    has_color: c_int,
    color_rgba: [f32; 4],
    material_name_utf8: *const c_char,
    density_g_cm3: f64,
}

#[repr(C)]
struct OcctStepPartMetaC {
    name_utf8: *mut c_char,
    has_color: c_int,
    color_rgba: [f32; 4],
    material_name_utf8: *mut c_char,
    density_g_cm3: f64,
}

/// One part of a STEP export: a product named `name`, coloured `color_rgba` (sRGB 0..1)
/// and tagged with a material name + density (g/cm^3). `None` fields are left out of the file.
#[derive(Clone, Copy)]
pub struct StepPart<'a> {
    pub shape: &'a OcctShape,
    pub name: Option<&'a str>,
    pub color_rgba: Option<[f32; 4]>,
    /// `(material name, density g/cm^3)`.
    pub material: Option<(&'a str, f64)>,
}

/// Part metadata read back from a STEP file (one entry per top-level product, in file order).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StepPartMeta {
    pub name: Option<String>,
    pub color_rgba: Option<[f32; 4]>,
    /// `(material name, density g/cm^3)`.
    pub material: Option<(String, f64)>,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct OcctFaceInfoC {
    face_id: u32,
    surface_kind: u32,
    area_mm2: f64,
    param0: [f64; 3],
    param1: [f64; 3],
    radius_mm: f64,
    maker: u64,
}

#[repr(C)]
struct OcctMeshBufferC {
    positions_xyz: *mut f32,
    normals_xyz: *mut f32,
    vertex_face_ids: *mut u32,
    num_vertices: usize,
    indices: *mut u32,
    num_indices: usize,
    faces: *mut OcctFaceInfoC,
    num_faces: usize,
    edge_ids: *mut u32,
    edge_makers: *mut u64,
    edge_smooth: *mut u8,
    edge_offsets: *mut u32,
    edge_points_xyz: *mut f32,
    num_edges: usize,
    total_edge_points: usize,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct OcctProjCurveC {
    kind: u32,
    visible: u32,
    p0: [f64; 2],
    p1: [f64; 2],
    center: [f64; 2],
    radius: f64,
    a0: f64,
    a1: f64,
    pts_offset: u32,
    pts_count: u32,
}

#[repr(C)]
struct OcctProjResultC {
    curves: *mut OcctProjCurveC,
    num_curves: usize,
    points_xy: *mut f64,
    num_points: usize,
}

unsafe extern "C" {
    fn occt_project_hlr(
        shapes: *const *const OcctShapeHandle, num_shapes: usize,
        toward_viewer: *const f64, up: *const f64, deflection_mm: f64,
        out: *mut OcctProjResultC, out_error: *mut *mut c_char,
    ) -> c_int;
    fn occt_free_projection(result: *mut OcctProjResultC);

    fn occt_get_version() -> *const c_char;
    fn occt_free_shape(handle: *mut OcctShapeHandle);
    fn occt_free_error(err_str: *mut c_char);
    fn occt_free_mesh(mesh: *mut OcctMeshBufferC);

    fn occt_extrude_planar_loops(
        origin: *const f64, u_axis: *const f64, v_axis: *const f64, normal: *const f64,
        segs: *const OcctWireSegC, wire_seg_offsets: *const u32, parent_loop: *const i32,
        num_loops: usize, depth_mm: f64, symmetric: c_int, feature_id: u64, seg_tags: *const u64,
        out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_revolve_planar_loops(
        origin: *const f64, u_axis: *const f64, v_axis: *const f64, normal: *const f64,
        segs: *const OcctWireSegC, wire_seg_offsets: *const u32, parent_loop: *const i32,
        num_loops: usize, axis_origin: *const f64, axis_dir: *const f64,
        angle_rad: f64, symmetric: c_int, feature_id: u64, seg_tags: *const u64,
        out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_combine_shapes(
        base: *const OcctShapeHandle, tools: *const *const OcctShapeHandle, tool_count: usize, op_mode: c_int,
        out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_explode_solids(
        handle: *const OcctShapeHandle, out_solids: *mut *mut *mut OcctShapeHandle,
        out_count: *mut usize, out_error: *mut *mut c_char,
    ) -> c_int;

    fn occt_free_shape_array(arr: *mut *mut OcctShapeHandle, count: usize);

    fn occt_shape_distance(
        a: *const OcctShapeHandle, b: *const OcctShapeHandle, out: *mut f64, out_error: *mut *mut c_char,
    ) -> c_int;

    fn occt_watch_cancel(flag: *const u8);
    fn occt_note_step(name: *const c_char);
    fn occt_report_crashes(dir: *const c_char);
    fn occt_known_volume(h: *const OcctShapeHandle) -> f64;
    fn occt_shape_to_bytes(h: *const OcctShapeHandle, data: *mut *mut u8, len: *mut usize) -> c_int;
    fn occt_shape_from_bytes(data: *const u8, len: usize) -> *mut OcctShapeHandle;
    fn occt_empty_shape() -> *mut OcctShapeHandle;
    fn occt_free_bytes(data: *mut u8);
    fn occt_volume(h: *const OcctShapeHandle) -> f64;
    fn occt_touching(a: *const OcctShapeHandle, others: *const *const OcctShapeHandle, count: usize, out: *mut u8) -> c_int;
    fn occt_shapes_touch(
        a: *const OcctShapeHandle, b: *const OcctShapeHandle, exact: c_int,
    ) -> c_int;

    fn occt_fillet_edges(
        shape: *const OcctShapeHandle, edges: *const OcctEdgeRefC, num_edges: usize,
        radius_mm: f64, feature_id: u64, out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_chamfer_edges(
        shape: *const OcctShapeHandle, edges: *const OcctEdgeRefC, num_edges: usize,
        mode: c_int, dist1_mm: f64, dist2_mm: f64, flip_direction: c_int,
        feature_id: u64, out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_mirror_shape(
        shape: *const OcctShapeHandle, plane_origin: *const f64,
        plane_normal: *const f64, plane_u_axis: *const f64,
        out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_make_compound(
        shapes: *const *const OcctShapeHandle, num_shapes: usize,
        out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_transform_solid(
        shape: *const OcctShapeHandle, translation: *const f64,
        rotation_rad: *const f64, out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_locate_shape(
        shape: *const OcctShapeHandle, translation: *const f64,
        rotation_rad: *const f64, out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_tessellate_shape(
        shape: *const OcctShapeHandle, linear_deflection_mm: f64,
        angular_deflection_rad: f64, out_mesh: *mut OcctMeshBufferC,
        out_error: *mut *mut c_char,
    ) -> c_int;

    fn occt_tessellate_shape_adaptive(
        shape: *const OcctShapeHandle, num_parts_hint: usize,
        out_mesh: *mut OcctMeshBufferC, out_error: *mut *mut c_char,
    ) -> c_int;

    fn occt_export_step_parts(
        parts: *const OcctStepPartC, num_parts: usize, utf8_path: *const c_char, out_error: *mut *mut c_char,
    ) -> c_int;

    fn occt_read_step_part_meta(
        utf8_path: *const c_char, out_parts: *mut *mut OcctStepPartMetaC, out_count: *mut usize,
        out_error: *mut *mut c_char,
    ) -> c_int;

    fn occt_free_step_part_meta(parts: *mut OcctStepPartMetaC, count: usize);

    fn occt_compute_mass_props(
        handle: *const OcctShapeHandle, out_props: *mut OcctMassPropsC, out_error: *mut *mut c_char,
    ) -> c_int;

    fn occt_extrude_face_ref(
        part_shape: *const OcctShapeHandle, local_face_index: u32,
        centroid_mm: *const f64, normal_hint: *const f64,
        depth_mm: f64, symmetric: c_int, feature_id: u64, out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_import_step(
        utf8_path: *const c_char, out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_sweep_wire_segments(
        profile_loops: *const OcctWireLoopC,
        num_profile_loops: usize,
        profile_origin: *const f64,
        profile_u: *const f64,
        profile_v: *const f64,
        profile_normal: *const f64,
        path_segs: *const OcctWireSeg2DC,
        num_path_segs: usize,
        path_origin: *const f64,
        path_u: *const f64,
        path_v: *const f64,
        feature_id: u64,
        seg_tags: *const u64,
        out_error: *mut c_char,
        err_cap: usize,
    ) -> *mut OcctShapeHandle;

    fn occt_sweep_wire_along_3d_points(
        profile_loops: *const OcctWireLoopC,
        num_profile_loops: usize,
        profile_origin: *const f64,
        profile_u: *const f64,
        profile_v: *const f64,
        profile_normal: *const f64,
        spine_segs: *const OcctSpineSeg3DC,
        num_spine_segs: usize,
        out_error: *mut c_char,
        err_cap: usize,
    ) -> *mut OcctShapeHandle;

    fn occt_sweep_planar_loops(
        profile_origin: *const f64,
        profile_u_axis: *const f64,
        profile_v_axis: *const f64,
        profile_normal: *const f64,
        profile_segs: *const OcctWireSegC,
        profile_wire_seg_offsets: *const u32,
        profile_parent_loop: *const i32,
        num_profile_loops: usize,
        spine_segs: *const OcctSpineSeg3DC,
        num_spine_segs: usize,
        feature_id: u64,
        seg_tags: *const u64,
        out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;

    fn occt_revolve_shape(
        shape: *const OcctShapeHandle,
        axis_origin: *const f64,
        axis_dir: *const f64,
        angle_rad: f64,
        out_error: *mut *mut c_char,
    ) -> *mut OcctShapeHandle;
}

/// The note a call that succeeded left behind (what it had to skip).
fn take_c_note(err_ptr: *mut c_char) -> Option<KernelError> {
    (!err_ptr.is_null()).then(|| take_c_error(err_ptr, ""))
}

/// OpenCASCADE stops early on this thread as soon as `flag` is not 0.
pub(crate) fn watch_cancel(flag: Option<&std::sync::atomic::AtomicU8>) {
    unsafe { occt_watch_cancel(flag.map_or(std::ptr::null(), |f| f.as_ptr().cast_const())) }
}

/// `name` is computed now: a crash report says so.
pub(crate) fn note_step(name: &str) {
    if let Ok(c) = CString::new(name) {
        unsafe { occt_note_step(c.as_ptr()) }
    }
}

pub(crate) fn report_crashes(dir: &Path) {
    if let Ok(c) = CString::new(dir.to_string_lossy().as_bytes()) {
        unsafe { occt_report_crashes(c.as_ptr()) }
    }
}

fn take_c_error(err_ptr: *mut c_char, fallback: &str) -> KernelError {
    let stopped = crate::work::cancelled();
    if err_ptr.is_null() {
        return if stopped { KernelError::Cancelled } else { KernelError::Occt(fallback.to_string()) };
    }
    let msg = unsafe { CStr::from_ptr(err_ptr).to_string_lossy().into_owned() };
    unsafe { occt_free_error(err_ptr) };
    if stopped { KernelError::Cancelled } else { KernelError::Occt(msg) }
}

pub fn occt_version() -> String {
    unsafe {
        let ptr = occt_get_version();
        if ptr.is_null() {
            "unknown".to_string()
        } else {
            format!("OCCT {}", CStr::from_ptr(ptr).to_string_lossy())
        }
    }
}

/// Persistent-naming input of a profile sweep: the creating feature and one sketch entity
/// tag per profile segment (`seg_tags.len() == wire.segs.len()`, or empty = untagged).
/// See [`crate::sketch_loops::profile_segment_tags`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ProfileNaming<'a> {
    pub feature_id: u64,
    pub seg_tags: &'a [u64],
}

impl ProfileNaming<'_> {
    /// No naming input: faces get deterministic geometric names.
    pub const NONE: ProfileNaming<'static> = ProfileNaming { feature_id: 0, seg_tags: &[] };

    fn tags_ptr(&self, num_segs: usize) -> *const u64 {
        if self.seg_tags.len() == num_segs && num_segs > 0 { self.seg_tags.as_ptr() } else { std::ptr::null() }
    }
}

fn wire_key(k: Key, wire: &crate::sketch_loops::ExactClassifiedWire, naming: ProfileNaming<'_>) -> Key {
    segs_key(k, &wire.segs)
        .list(wire.wire_seg_offsets.iter().map(|&o| u64::from(o)))
        .list(wire.parent_loop.iter().map(|&p| p as u64))
        .int(naming.feature_id)
        .list(naming.seg_tags.iter().copied())
}

fn segs_key(k: Key, segs: &[OcctWireSegC]) -> Key {
    segs.iter().fold(k.int(segs.len() as u64), |k, s| k.int(u64::from(s.kind)).nums(&s.p0).nums(&s.pmid).nums(&s.p1).nums(&s.c2))
}

fn spine_key(k: Key, segs: &[OcctSpineSeg3DC]) -> Key {
    segs.iter().fold(k.int(segs.len() as u64), |k, s| k.int(s.is_arc as u64).nums(&s.p0).nums(&s.p1).nums(&s.mid))
}

/// Safe RAII handle around an OpenCASCADE `TopoDS_Shape`.
///
/// Every face carries a persistent name (`csrc/occt_naming.h`) carried through OCCT's
/// operation history, so the face / edge ids of [`OcctShape::tessellate`] survive upstream edits.
///
/// Clones share one handle. A shape from the [`GeometryCache`] is read when it is first needed.
#[derive(Clone)]
pub struct OcctShape {
    inner: Arc<Inner>,
    tag: u64,
}

struct Inner {
    handle: OnceLock<RawShape>,
    stored: Option<(Arc<GeometryCache>, CacheKey)>,
    volume_mm3: OnceLock<f64>,
}

struct RawShape(NonNull<OcctShapeHandle>);

// Handles are never changed after they are made (what they remember is behind a lock).
unsafe impl Send for RawShape {}
unsafe impl Sync for RawShape {}

impl Drop for RawShape {
    fn drop(&mut self) {
        unsafe { occt_free_shape(self.0.as_ptr()) };
    }
}

/// Set in the tag of shapes that are not known by their inputs (another run gives another tag).
pub(crate) const VOLATILE: u64 = 1 << 63;

impl OcctShape {
    fn own(ptr: NonNull<OcctShapeHandle>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let handle = OnceLock::new();
        let _ = handle.set(RawShape(ptr));
        Self {
            inner: Arc::new(Inner { handle, stored: None, volume_mm3: OnceLock::new() }),
            tag: VOLATILE | NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// A shape of the cache, known by `tag` and not read yet.
    pub(crate) fn stored(tag: u64, volume_mm3: Option<f64>, cache: Arc<GeometryCache>, bytes: CacheKey) -> Self {
        let volume = OnceLock::new();
        if let Some(v) = volume_mm3 {
            let _ = volume.set(v);
        }
        Self { inner: Arc::new(Inner { handle: OnceLock::new(), stored: Some((cache, bytes)), volume_mm3: volume }), tag }
    }

    pub(crate) fn stored_as(&self) -> Option<CacheKey> {
        self.inner.stored.as_ref().map(|s| s.1)
    }

    fn raw(&self) -> *mut OcctShapeHandle {
        self.inner
            .handle
            .get_or_init(|| {
                let read = self.inner.stored.as_ref().and_then(|(cache, key)| {
                    let shape = cache.shape_bytes(key).and_then(|b| NonNull::new(unsafe { occt_shape_from_bytes(b.as_ptr(), b.len()) }));
                    if shape.is_none() {
                        cache.mark_damaged();
                    }
                    shape
                });
                // An empty shape: the rebuild sees that the cache is damaged and starts over.
                RawShape(read.or_else(|| NonNull::new(unsafe { occt_empty_shape() })).expect("an empty shape"))
            })
            .0
            .as_ptr()
    }

    pub(crate) fn to_bytes(&self) -> Option<Vec<u8>> {
        let (mut data, mut len) = (std::ptr::null_mut(), 0usize);
        if unsafe { occt_shape_to_bytes(self.raw(), &mut data, &mut len) } == 0 || data.is_null() {
            return None;
        }
        let out = unsafe { slice::from_raw_parts(data, len) }.to_vec();
        unsafe { occt_free_bytes(data) };
        Some(out)
    }

    /// Equal for clones and for shapes made the same way from the same inputs.
    pub(crate) fn tag(&self) -> u64 {
        self.tag
    }

    pub(crate) fn tagged(mut self, tag: u64) -> Self {
        self.tag = tag;
        self
    }

    pub(crate) fn known_volume(&self) -> Option<f64> {
        self.inner.volume_mm3.get().copied().or_else(|| {
            let v = unsafe { occt_known_volume(self.inner.handle.get()?.0.as_ptr()) };
            (v >= 0.0).then_some(v)
        })
    }

    pub fn extrude_wire(
        frame: PlaneFrame3,
        wire: &crate::sketch_loops::ExactClassifiedWire,
        depth_mm: f64,
        symmetric: bool,
    ) -> Result<Self, KernelError> {
        Self::extrude_wire_named(frame, wire, depth_mm, symmetric, ProfileNaming::NONE)
    }

    /// [`OcctShape::extrude_wire`] with persistent face names from `naming`.
    pub fn extrude_wire_named(
        frame: PlaneFrame3,
        wire: &crate::sketch_loops::ExactClassifiedWire,
        depth_mm: f64,
        symmetric: bool,
        naming: ProfileNaming<'_>,
    ) -> Result<Self, KernelError> {
        memo::shape(wire_key(Key::new(Op::Extrude).frame(&frame).num(depth_mm).int(u64::from(symmetric)), wire, naming), || {
            let (org, u, v, n) = (
                frame.origin.to_array(),
                frame.u_axis.to_array(),
                frame.v_axis.to_array(),
                frame.normal.to_array(),
            );
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_extrude_planar_loops(
                    org.as_ptr(), u.as_ptr(), v.as_ptr(), n.as_ptr(),
                    wire.segs.as_ptr(), wire.wire_seg_offsets.as_ptr(), wire.parent_loop.as_ptr(),
                    wire.num_loops(), depth_mm, i32::from(symmetric),
                    naming.feature_id, naming.tags_ptr(wire.segs.len()), &mut err_ptr,
                )
            };
            NonNull::new(raw)
                .map(Self::own)
                .ok_or_else(|| take_c_error(err_ptr, "occt_extrude_planar_loops returned null"))
        })
    }

    pub fn revolve_wire(
        frame: PlaneFrame3,
        wire: &crate::sketch_loops::ExactClassifiedWire,
        axis_origin: DVec3,
        axis_dir: DVec3,
        angle_rad: f64,
        symmetric: bool,
    ) -> Result<Self, KernelError> {
        Self::revolve_wire_named(frame, wire, axis_origin, axis_dir, angle_rad, symmetric, ProfileNaming::NONE)
    }

    /// [`OcctShape::revolve_wire`] with persistent face names from `naming`.
    pub fn revolve_wire_named(
        frame: PlaneFrame3,
        wire: &crate::sketch_loops::ExactClassifiedWire,
        axis_origin: DVec3,
        axis_dir: DVec3,
        angle_rad: f64,
        symmetric: bool,
        naming: ProfileNaming<'_>,
    ) -> Result<Self, KernelError> {
        memo::shape(wire_key(Key::new(Op::Revolve).frame(&frame).vec(axis_origin).vec(axis_dir).num(angle_rad).int(u64::from(symmetric)), wire, naming), || {
            let (org, u, v, n) = (
                frame.origin.to_array(),
                frame.u_axis.to_array(),
                frame.v_axis.to_array(),
                frame.normal.to_array(),
            );
            let (ax_org, ax_d) = (axis_origin.to_array(), axis_dir.to_array());
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_revolve_planar_loops(
                    org.as_ptr(), u.as_ptr(), v.as_ptr(), n.as_ptr(),
                    wire.segs.as_ptr(), wire.wire_seg_offsets.as_ptr(), wire.parent_loop.as_ptr(),
                    wire.num_loops(), ax_org.as_ptr(), ax_d.as_ptr(),
                    angle_rad, i32::from(symmetric),
                    naming.feature_id, naming.tags_ptr(wire.segs.len()), &mut err_ptr,
                )
            };
            NonNull::new(raw)
                .map(Self::own)
                .ok_or_else(|| take_c_error(err_ptr, "occt_revolve_planar_loops returned null"))
        })
    }

    pub fn sweep_wire_2d(
        profile_frame: PlaneFrame3,
        profile_wire: &crate::sketch_loops::ExactClassifiedWire,
        path_frame: PlaneFrame3,
        path_segs: &[OcctWireSegC],
    ) -> Result<Self, KernelError> {
        Self::sweep_wire_2d_named(profile_frame, profile_wire, path_frame, path_segs, ProfileNaming::NONE)
    }

    /// [`OcctShape::sweep_wire_2d`] with persistent face names from `naming`.
    pub fn sweep_wire_2d_named(
        profile_frame: PlaneFrame3,
        profile_wire: &crate::sketch_loops::ExactClassifiedWire,
        path_frame: PlaneFrame3,
        path_segs: &[OcctWireSegC],
        naming: ProfileNaming<'_>,
    ) -> Result<Self, KernelError> {
        memo::shape(segs_key(wire_key(Key::new(Op::Sweep2d).frame(&profile_frame).frame(&path_frame), profile_wire, naming), path_segs), || {
            let (p_org, p_u, p_v, p_n) = (
                profile_frame.origin.to_array(),
                profile_frame.u_axis.to_array(),
                profile_frame.v_axis.to_array(),
                profile_frame.normal.to_array(),
            );
            let (path_org, path_u, path_v) = (
                path_frame.origin.to_array(),
                path_frame.u_axis.to_array(),
                path_frame.v_axis.to_array(),
            );

            let num_loops = profile_wire.num_loops();
            let mut loops = Vec::with_capacity(num_loops);
            for i in 0..num_loops {
                let s = profile_wire.wire_seg_offsets[i] as usize;
                let e = profile_wire.wire_seg_offsets[i + 1] as usize;
                let count = e.saturating_sub(s);
                loops.push(OcctWireLoopC {
                    segs: unsafe { profile_wire.segs.as_ptr().add(s) },
                    num_segs: count,
                    parent_loop: profile_wire.parent_loop[i],
                });
            }

            let mut err_buf = [0i8; 512];
            let raw = unsafe {
                occt_sweep_wire_segments(
                    loops.as_ptr(),
                    loops.len(),
                    p_org.as_ptr(),
                    p_u.as_ptr(),
                    p_v.as_ptr(),
                    p_n.as_ptr(),
                    path_segs.as_ptr(),
                    path_segs.len(),
                    path_org.as_ptr(),
                    path_u.as_ptr(),
                    path_v.as_ptr(),
                    naming.feature_id,
                    naming.tags_ptr(profile_wire.segs.len()),
                    err_buf.as_mut_ptr() as *mut c_char,
                    err_buf.len(),
                )
            };
            if let Some(ptr) = NonNull::new(raw) {
                Ok(Self::own(ptr))
            } else {
                let msg = unsafe { CStr::from_ptr(err_buf.as_ptr() as *const c_char).to_string_lossy().into_owned() };
                let err_msg = if msg.is_empty() { "occt_sweep_wire_segments failed".into() } else { msg };
                Err(KernelError::Occt(err_msg))
            }
        })
    }

    pub fn sweep_wire_along_3d_points(
        profile_frame: PlaneFrame3,
        profile_wire: &crate::sketch_loops::ExactClassifiedWire,
        spine_segs: &[OcctSpineSeg3DC],
    ) -> Result<Self, KernelError> {
        memo::shape(spine_key(wire_key(Key::new(Op::SweepPoints).frame(&profile_frame), profile_wire, ProfileNaming::NONE), spine_segs), || {
            let (p_org, p_u, p_v, p_n) = (
                profile_frame.origin.to_array(),
                profile_frame.u_axis.to_array(),
                profile_frame.v_axis.to_array(),
                profile_frame.normal.to_array(),
            );

            let num_loops = profile_wire.num_loops();
            let mut loops = Vec::with_capacity(num_loops);
            for i in 0..num_loops {
                let s = profile_wire.wire_seg_offsets[i] as usize;
                let e = profile_wire.wire_seg_offsets[i + 1] as usize;
                let count = e.saturating_sub(s);
                loops.push(OcctWireLoopC {
                    segs: unsafe { profile_wire.segs.as_ptr().add(s) },
                    num_segs: count,
                    parent_loop: profile_wire.parent_loop[i],
                });
            }

            let mut err_buf = [0i8; 512];
            let raw = unsafe {
                occt_sweep_wire_along_3d_points(
                    loops.as_ptr(),
                    loops.len(),
                    p_org.as_ptr(),
                    p_u.as_ptr(),
                    p_v.as_ptr(),
                    p_n.as_ptr(),
                    spine_segs.as_ptr(),
                    spine_segs.len(),
                    err_buf.as_mut_ptr() as *mut c_char,
                    err_buf.len(),
                )
            };
            if let Some(ptr) = NonNull::new(raw) {
                Ok(Self::own(ptr))
            } else {
                let msg = unsafe { CStr::from_ptr(err_buf.as_ptr() as *const c_char).to_string_lossy().into_owned() };
                let err_msg = if msg.is_empty() { "occt_sweep_wire_along_3d_points failed".into() } else { msg };
                Err(KernelError::Occt(err_msg))
            }
        })
    }

    pub fn sweep_wire_along_3d_spine(
        profile_frame: PlaneFrame3,
        profile_wire: &crate::sketch_loops::ExactClassifiedWire,
        spine_segs: &[OcctSpineSeg3DC],
    ) -> Result<Self, KernelError> {
        Self::sweep_wire_along_3d_spine_named(profile_frame, profile_wire, spine_segs, ProfileNaming::NONE)
    }

    /// [`OcctShape::sweep_wire_along_3d_spine`] with persistent face names from `naming`.
    pub fn sweep_wire_along_3d_spine_named(
        profile_frame: PlaneFrame3,
        profile_wire: &crate::sketch_loops::ExactClassifiedWire,
        spine_segs: &[OcctSpineSeg3DC],
        naming: ProfileNaming<'_>,
    ) -> Result<Self, KernelError> {
        memo::shape(spine_key(wire_key(Key::new(Op::SweepSpine).frame(&profile_frame), profile_wire, naming), spine_segs), || {
            let (p_org, p_u, p_v, p_n) = (
                profile_frame.origin.to_array(),
                profile_frame.u_axis.to_array(),
                profile_frame.v_axis.to_array(),
                profile_frame.normal.to_array(),
            );

            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_sweep_planar_loops(
                    p_org.as_ptr(),
                    p_u.as_ptr(),
                    p_v.as_ptr(),
                    p_n.as_ptr(),
                    profile_wire.segs.as_ptr(),
                    profile_wire.wire_seg_offsets.as_ptr(),
                    profile_wire.parent_loop.as_ptr(),
                    profile_wire.num_loops(),
                    spine_segs.as_ptr(),
                    spine_segs.len(),
                    naming.feature_id,
                    naming.tags_ptr(profile_wire.segs.len()),
                    &mut err_ptr,
                )
            };
            NonNull::new(raw)
                .map(Self::own)
                .ok_or_else(|| take_c_error(err_ptr, "occt_sweep_planar_loops failed"))
        })
    }

    pub fn revolve_around_axis(&self, axis_origin: DVec3, axis_dir: DVec3, angle_rad: f64) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::RevolveShape).shape(self).vec(axis_origin).vec(axis_dir).num(angle_rad), || {
            let (ax_org, ax_d) = (axis_origin.to_array(), axis_dir.to_array());
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_revolve_shape(self.raw(), ax_org.as_ptr(), ax_d.as_ptr(), angle_rad, &mut err_ptr)
            };
            NonNull::new(raw).map(Self::own).ok_or_else(|| take_c_error(err_ptr, "occt_revolve_shape failed"))
        })
    }

    fn combine_internal(&self, tools: &[&Self], op_code: c_int) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Combine).shape(self).shapes(tools.iter().copied()).int(op_code as u64), || {
            let list: Vec<*const OcctShapeHandle> = tools.iter().map(|t| t.raw().cast_const()).collect();
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_combine_shapes(self.raw(), list.as_ptr(), list.len(), op_code, &mut err_ptr)
            };
            NonNull::new(raw)
                .map(Self::own)
                .ok_or_else(|| take_c_error(err_ptr, "occt_combine_shapes returned null"))
        })
    }

    pub fn combine(&self, tool: &Self, mode: ExtrudeMode) -> Result<Self, KernelError> {
        let op_code = match mode { ExtrudeMode::New => 0, ExtrudeMode::Add => 1, ExtrudeMode::Remove => 2 };
        self.combine_internal(&[tool], op_code)
    }

    /// Joins all of `others` to this shape in one operation: much faster than one by one.
    pub fn join_all(&self, others: &[&Self]) -> Result<Self, KernelError> {
        if others.is_empty() { Ok(self.clone()) } else { self.combine_internal(others, 1) }
    }

    /// Cuts from each shape all of its tools, one operation per shape, several shapes at a time.
    pub fn cut_each(jobs: &[(Self, Vec<&Self>)]) -> Vec<Result<Self, KernelError>> {
        let key = |(base, tools): &(Self, Vec<&Self>)| Key::new(Op::Combine).shape(base).shapes(tools.iter().copied()).int(2);
        let mut done: Vec<Option<Result<Self, KernelError>>> = jobs.iter().map(|j| memo::known_shape(&key(j)).map(Ok)).collect();
        // The memo belongs to this thread: the others only compute.
        let mut open: Vec<(usize, Self, Vec<Self>)> =
            (0..jobs.len()).filter(|&i| done[i].is_none()).map(|i| (i, jobs[i].0.clone(), jobs[i].1.iter().map(|&t| t.clone()).collect())).collect();
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 8).min(open.len());
        let run = |(i, base, tools): (usize, Self, Vec<Self>)| (i, base.combine_internal(&tools.iter().collect::<Vec<_>>(), 2));
        let results: Vec<(usize, Result<Self, KernelError>)> = if threads < 2 {
            open.into_iter().map(run).collect()
        } else {
            open.reverse();
            let queue = std::sync::Mutex::new(open);
            let next = || queue.lock().unwrap_or_else(|p| p.into_inner()).pop();
            let work = crate::work::Work::current().unwrap_or_default();
            std::thread::scope(|s| {
                let workers: Vec<_> = (0..threads).map(|_| s.spawn(|| work.run(|| std::iter::from_fn(next).map(run).collect::<Vec<_>>()))).collect();
                workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
            })
        };
        for (i, r) in results {
            if let Ok(s) = &r {
                memo::keep_shape(key(&jobs[i]), s);
            }
            done[i] = Some(r);
        }
        done.into_iter().map(|r| r.unwrap_or_else(|| Err(KernelError::Occt("the cut stopped unexpectedly".into())))).collect()
    }

    pub fn combine_op(&self, tool: &Self, op: BooleanOp) -> Result<Self, KernelError> {
        let op_code = match op { BooleanOp::Union => 1, BooleanOp::Subtract => 2, BooleanOp::Intersect => 3 };
        self.combine_internal(&[tool], op_code)
    }

    pub fn explode_solids(&self) -> Result<Vec<Self>, KernelError> {
        memo::shapes(Key::new(Op::Explode).shape(self), || {
            let mut out_solids: *mut *mut OcctShapeHandle = std::ptr::null_mut();
            let mut out_count: usize = 0;
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let ok = unsafe {
                occt_explode_solids(self.raw(), &mut out_solids, &mut out_count, &mut err_ptr)
            };
            if ok == 0 {
                return Err(take_c_error(err_ptr, "occt_explode_solids failed"));
            }
            if out_count == 0 || out_solids.is_null() {
                return Ok(Vec::new());
            }
            let raw_slice = unsafe { slice::from_raw_parts(out_solids, out_count) };
            let mut result = Vec::with_capacity(out_count);
            for &h in raw_slice {
                if let Some(ptr) = NonNull::new(h) {
                    result.push(Self::own(ptr));
                }
            }
            unsafe {
                // Free the outer array container; handles have been moved into OcctShape RAII instances
                delete_raw_array(out_solids);
            }
            Ok(result)
        })
    }

    /// Smallest distance to `other` (0 = touching or overlapping) and the closest point on each.
    pub fn distance(&self, other: &Self) -> Result<(f64, DVec3, DVec3), KernelError> {
        let mut out = [0.0; 7];
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let ok = unsafe { occt_shape_distance(self.raw(), other.raw(), out.as_mut_ptr(), &mut err_ptr) };
        if ok == 0 {
            return Err(take_c_error(err_ptr, "occt_shape_distance failed"));
        }
        Ok((out[0], DVec3::from_slice(&out[1..4]), DVec3::from_slice(&out[4..7])))
    }

    pub fn intersects_or_touches(&self, other: &Self) -> bool {
        self.touch(other, true)
    }

    /// Volume in mm3; measured once per shape.
    pub fn volume(&self) -> Result<f64, KernelError> {
        if let Some(v) = self.known_volume() {
            return Ok(v);
        }
        let v = unsafe { occt_volume(self.raw()) };
        if v < 0.0 { Err(KernelError::Occt("its volume could not be measured".into())) } else { Ok(v) }
    }

    /// Which of `others` touch this shape: one intersection for all of them.
    pub fn touching(&self, others: &[&Self]) -> Vec<bool> {
        memo::flags(Key::new(Op::Touching).shape(self).shapes(others.iter().copied()), || {
            let list: Vec<*const OcctShapeHandle> = others.iter().map(|t| t.raw().cast_const()).collect();
            let mut out = vec![0u8; list.len()];
            let ok = unsafe { occt_touching(self.raw(), list.as_ptr(), list.len(), out.as_mut_ptr()) };
            if ok == 0 { others.iter().map(|o| self.intersects_or_touches(o)).collect() } else { out.iter().map(|&f| f != 0).collect() }
        })
    }

    /// Quick: `false` is certain, `true` only means that faces are near each other.
    pub fn may_touch(&self, other: &Self) -> bool {
        self.touch(other, false)
    }

    fn touch(&self, other: &Self, exact: bool) -> bool {
        memo::flag(Key::new(Op::Touches).shape(self).shape(other).int(u64::from(exact)), || {
            let ok = unsafe { occt_shapes_touch(self.raw(), other.raw(), c_int::from(exact)) };
            ok != 0
        })
    }

    /// Fillets the referenced edges (stable local id first, recorded midpoint as fallback).
    /// `feature_id` names the blend faces (0 = unnamed).
    /// The filleted shape, plus what could not be done when only some edges were rounded.
    pub fn fillet_edges(&self, edges: &[EdgeRef], radius_mm: f64, feature_id: u64) -> Result<(Self, Option<KernelError>), KernelError> {
        memo::shape_with_note(Key::new(Op::Fillet).shape(self).edges(edges).num(radius_mm).int(feature_id), || {
            let c_edges: Vec<OcctEdgeRefC> = edges.iter().map(|e| OcctEdgeRefC {
                local_edge_index: e.local_edge_index,
                midpoint_mm: e.midpoint_mm,
            }).collect();
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_fillet_edges(self.raw(), c_edges.as_ptr(), c_edges.len(), radius_mm, feature_id, &mut err_ptr)
            };
            match NonNull::new(raw) {
                Some(ptr) => Ok((Self::own(ptr), take_c_note(err_ptr))),
                None => Err(take_c_error(err_ptr, "occt_fillet_edges failed")),
            }
        })
    }

    /// The chamfered shape, plus what could not be done when only some edges were cut.
    pub fn chamfer_edges(
        &self,
        edges: &[EdgeRef],
        mode: ChamferMode,
        dist1_mm: f64,
        dist2_mm: f64,
        flip_direction: bool,
        feature_id: u64,
    ) -> Result<(Self, Option<KernelError>), KernelError> {
        memo::shape_with_note(Key::new(Op::Chamfer).shape(self).edges(edges).int(mode as u64).num(dist1_mm).num(dist2_mm).int(u64::from(flip_direction)).int(feature_id), || {
            let c_edges: Vec<OcctEdgeRefC> = edges.iter().map(|e| OcctEdgeRefC {
                local_edge_index: e.local_edge_index,
                midpoint_mm: e.midpoint_mm,
            }).collect();
            let m_code = match mode { ChamferMode::EqualDistance => 0, ChamferMode::TwoDistances => 1 };
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_chamfer_edges(self.raw(), c_edges.as_ptr(), c_edges.len(), m_code, dist1_mm, dist2_mm, i32::from(flip_direction), feature_id, &mut err_ptr)
            };
            match NonNull::new(raw) {
                Some(ptr) => Ok((Self::own(ptr), take_c_note(err_ptr))),
                None => Err(take_c_error(err_ptr, "occt_chamfer_edges failed")),
            }
        })
    }

    pub fn mirror(&self, frame: PlaneFrame3) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Mirror).shape(self).frame(&frame), || {
            let (org, n, u) = (frame.origin.to_array(), frame.normal.to_array(), frame.u_axis.to_array());
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe { occt_mirror_shape(self.raw(), org.as_ptr(), n.as_ptr(), u.as_ptr(), &mut err_ptr) };
            NonNull::new(raw).map(Self::own).ok_or_else(|| take_c_error(err_ptr, "occt_mirror_shape failed"))
        })
    }

    pub fn make_compound(shapes: &[&OcctShape]) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Compound).list(shapes.iter().map(|s| s.tag)), || {
            let raw_ptrs: Vec<*const OcctShapeHandle> = shapes.iter().map(|s| s.raw() as *const _).collect();
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe { occt_make_compound(raw_ptrs.as_ptr(), raw_ptrs.len(), &mut err_ptr) };
            NonNull::new(raw).map(Self::own).ok_or_else(|| take_c_error(err_ptr, "occt_make_compound failed"))
        })
    }

    pub fn transform(&self, translation: DVec3, rotation_rad: DVec3) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::Transform).shape(self).vec(translation).vec(rotation_rad), || {
            let (t, r) = (translation.to_array(), rotation_rad.to_array());
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_transform_solid(self.raw(), t.as_ptr(), r.as_ptr(), &mut err_ptr)
            };
            NonNull::new(raw)
                .map(Self::own)
                .ok_or_else(|| take_c_error(err_ptr, "occt_transform_solid failed"))
        })
    }

    /// Instance of this shape under an extra location (shared geometry, like a STEP assembly
    /// occurrence). Rotation `Rz * Ry * Rx` (radians), then translation.
    pub fn located(&self, translation: DVec3, rotation_rad: DVec3) -> Result<Self, KernelError> {
        let (t, r) = (translation.to_array(), rotation_rad.to_array());
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { occt_locate_shape(self.raw(), t.as_ptr(), r.as_ptr(), &mut err_ptr) };
        NonNull::new(raw).map(Self::own).ok_or_else(|| take_c_error(err_ptr, "occt_locate_shape failed"))
    }

    pub fn translate(&self, translation: DVec3) -> Result<Self, KernelError> {
        self.transform(translation, DVec3::ZERO)
    }

    pub fn tessellate(&self, linear_deflection_mm: f64, angular_deflection_rad: f64) -> Result<BRepSceneMesh, KernelError> {
        self.tessellate_shared(linear_deflection_mm, angular_deflection_rad).map(std::sync::Arc::unwrap_or_clone)
    }

    /// [`OcctShape::tessellate`] without a copy of the mesh.
    pub fn tessellate_shared(&self, linear_deflection_mm: f64, angular_deflection_rad: f64) -> Result<std::sync::Arc<BRepSceneMesh>, KernelError> {
        memo::mesh(Key::new(Op::Tessellate).shape(self).num(linear_deflection_mm).num(angular_deflection_rad), || {
            let mut c_mesh = OcctMeshBufferC {
                positions_xyz: std::ptr::null_mut(), normals_xyz: std::ptr::null_mut(),
                vertex_face_ids: std::ptr::null_mut(), num_vertices: 0,
                indices: std::ptr::null_mut(), num_indices: 0,
                faces: std::ptr::null_mut(), num_faces: 0,
                edge_ids: std::ptr::null_mut(), edge_makers: std::ptr::null_mut(), edge_smooth: std::ptr::null_mut(), edge_offsets: std::ptr::null_mut(),
                edge_points_xyz: std::ptr::null_mut(), num_edges: 0, total_edge_points: 0,
            };
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let ok = unsafe {
                occt_tessellate_shape(self.raw(), linear_deflection_mm, angular_deflection_rad, &mut c_mesh, &mut err_ptr)
            };
            if ok == 0 { return Err(take_c_error(err_ptr, "occt_tessellate_shape failed")); }
            let scene = unsafe { convert_c_mesh(&c_mesh) };
            unsafe { occt_free_mesh(&mut c_mesh) };
            Ok(scene)
        })
    }

    pub fn tessellate_adaptive(&self, num_parts_hint: usize) -> Result<BRepSceneMesh, KernelError> {
        // The hint only separates few parts from many (`occt_tessellate_shape_adaptive`).
        let num_parts_hint = if num_parts_hint > 20 { 21 } else { 1 };
        self.tessellate_adaptive_shared(num_parts_hint).map(std::sync::Arc::unwrap_or_clone)
    }

    fn tessellate_adaptive_shared(&self, num_parts_hint: usize) -> Result<std::sync::Arc<BRepSceneMesh>, KernelError> {
        memo::mesh(Key::new(Op::TessellateAdaptive).shape(self).int(num_parts_hint as u64), || {
            let mut c_mesh = OcctMeshBufferC {
                positions_xyz: std::ptr::null_mut(), normals_xyz: std::ptr::null_mut(),
                vertex_face_ids: std::ptr::null_mut(), num_vertices: 0,
                indices: std::ptr::null_mut(), num_indices: 0,
                faces: std::ptr::null_mut(), num_faces: 0,
                edge_ids: std::ptr::null_mut(), edge_makers: std::ptr::null_mut(), edge_smooth: std::ptr::null_mut(), edge_offsets: std::ptr::null_mut(),
                edge_points_xyz: std::ptr::null_mut(), num_edges: 0, total_edge_points: 0,
            };
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let ok = unsafe {
                occt_tessellate_shape_adaptive(self.raw(), num_parts_hint, &mut c_mesh, &mut err_ptr)
            };
            if ok == 0 { return Err(take_c_error(err_ptr, "occt_tessellate_shape_adaptive failed")); }
            let scene = unsafe { convert_c_mesh(&c_mesh) };
            unsafe { occt_free_mesh(&mut c_mesh) };
            Ok(scene)
        })
    }

    /// This shape as one unnamed STEP product (no colour, no material); see [`export_parts_to_step`].
    pub fn export_step(&self, path: &Path) -> Result<(), KernelError> {
        export_parts_to_step(&[StepPart { shape: self, name: None, color_rgba: None, material: None }], path)
    }

    pub fn compute_mass_props(&self) -> Result<inventia_protocol::PartMassProps, KernelError> {
        memo::props(Key::new(Op::MassProps).shape(self), || {
            let mut props = OcctMassPropsC::default();
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let ok = unsafe {
                occt_compute_mass_props(self.raw(), &mut props, &mut err_ptr)
            };
            if ok == 0 {
                return Err(take_c_error(err_ptr, "occt_compute_mass_props failed"));
            }
            Ok(inventia_protocol::PartMassProps {
                volume_mm3: props.volume_mm3,
                surface_area_mm2: props.surface_area_mm2,
                center_of_mass_mm: props.center_of_mass_mm,
                inertia_at_com_mm5: props.inertia_at_com_mm5,
            })
        })
    }

    pub fn extrude_face_ref(
        &self,
        local_face_index: u32,
        centroid_mm: [f64; 3],
        normal_hint: [f64; 3],
        depth_mm: f64,
        symmetric: bool,
        feature_id: u64,
    ) -> Result<Self, KernelError> {
        memo::shape(Key::new(Op::ExtrudeFace).shape(self).int(u64::from(local_face_index)).nums(&centroid_mm).nums(&normal_hint).num(depth_mm).int(u64::from(symmetric)).int(feature_id), || {
            let mut err_ptr: *mut c_char = std::ptr::null_mut();
            let raw = unsafe {
                occt_extrude_face_ref(
                    self.raw(),
                    local_face_index,
                    centroid_mm.as_ptr(),
                    normal_hint.as_ptr(),
                    depth_mm,
                    i32::from(symmetric),
                    feature_id,
                    &mut err_ptr,
                )
            };
            NonNull::new(raw)
                .map(Self::own)
                .ok_or_else(|| take_c_error(err_ptr, "occt_extrude_face_ref failed"))
        })
    }

    pub fn import_step(path: &Path) -> Result<Self, KernelError> {
        let path_str = path.to_string_lossy();
        let c_path = CString::new(path_str.as_bytes())
            .map_err(|_| KernelError::Occt("Invalid STEP file path (contains interior NUL)".into()))?;
        let mut err_ptr: *mut c_char = std::ptr::null_mut();
        let raw = unsafe { occt_import_step(c_path.as_ptr(), &mut err_ptr) };
        let known = std::fs::read(path).ok().map(|b| memo::tag_of(&crate::cache::hash(&[env!("INVENTIA_ENGINE_HASH").as_bytes(), b"step", &b])));
        NonNull::new(raw)
            .map(|p| { let s = Self::own(p); if let Some(t) = known { s.tagged(t) } else { s } })
            .ok_or_else(|| take_c_error(err_ptr, "occt_import_step failed"))
    }
}

pub type OcctSolid = OcctShape;

/// Exact hidden-line projection (OCCT `HLRBRep_Algo`) of `shapes` looking along `-toward_viewer`,
/// in view coordinates (mm): `x = up x toward_viewer`, `y = up`, the world origin at `(0, 0)`.
/// Face-on circles come back as exact circles / arcs, straight edges as lines, everything else as
/// polylines within `deflection_mm`. Smooth (tangent) edges are not drawn.
pub fn project_hlr(
    shapes: &[&OcctShape],
    toward_viewer: DVec3,
    up: DVec3,
    deflection_mm: f64,
) -> Result<crate::drawing::ProjectedView, KernelError> {
    use crate::drawing::{ProjectedView, ViewCurve};
    use inventia_math::DVec2;
    let raw_ptrs: Vec<*const OcctShapeHandle> = shapes.iter().map(|s| s.raw() as *const _).collect();
    let (t, u) = (toward_viewer.to_array(), up.to_array());
    let mut res = OcctProjResultC { curves: std::ptr::null_mut(), num_curves: 0, points_xy: std::ptr::null_mut(), num_points: 0 };
    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let ok = unsafe {
        occt_project_hlr(raw_ptrs.as_ptr(), raw_ptrs.len(), t.as_ptr(), u.as_ptr(), deflection_mm, &mut res, &mut err_ptr)
    };
    if ok == 0 {
        return Err(take_c_error(err_ptr, "occt_project_hlr failed"));
    }
    let curves = if res.num_curves > 0 { unsafe { slice::from_raw_parts(res.curves, res.num_curves) } } else { &[] };
    let pts = if res.num_points > 0 { unsafe { slice::from_raw_parts(res.points_xy, res.num_points * 2) } } else { &[] };
    let mut view = ProjectedView::default();
    for c in curves {
        let curve = match c.kind {
            0 => ViewCurve::Line { a: DVec2::from_array(c.p0), b: DVec2::from_array(c.p1) },
            1 => ViewCurve::Circle { center: DVec2::from_array(c.center), radius: c.radius },
            2 => {
                let sweep = (c.a1 - c.a0).rem_euclid(std::f64::consts::TAU);
                ViewCurve::Arc { center: DVec2::from_array(c.center), radius: c.radius, start_rad: c.a0, end_rad: c.a0 + sweep }
            }
            _ => {
                let (o, n) = (c.pts_offset as usize, c.pts_count as usize);
                let poly: Vec<DVec2> = (o..o + n).filter(|&k| 2 * k + 1 < pts.len()).map(|k| DVec2::new(pts[2 * k], pts[2 * k + 1])).collect();
                if poly.len() < 2 {
                    continue;
                }
                ViewCurve::Polyline(poly)
            }
        };
        if c.visible != 0 { view.visible.push(curve) } else { view.hidden.push(curve) }
    }
    unsafe { occt_free_projection(&mut res) };
    view.sort_canonical();
    Ok(view)
}

pub fn tessellate_solid_adaptive(solid: &OcctSolid, num_parts_hint: usize) -> Result<BRepSceneMesh, String> {
    solid.tessellate_adaptive(num_parts_hint).map_err(|e| e.to_string())
}

fn c_path(path: &Path) -> Result<CString, KernelError> {
    CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| KernelError::Occt("Invalid STEP file path (contains interior NUL)".into()))
}

fn c_text(s: &str, what: &str) -> Result<CString, KernelError> {
    CString::new(s).map_err(|_| KernelError::Occt(format!("STEP {what} contains an interior NUL")))
}

/// Writes `parts` to one STEP file through an OCCT XCAF document (`STEPCAFControl_Writer`):
/// each part is one top-level product carrying its name, colour and material (name + density).
pub fn export_parts_to_step(parts: &[StepPart], path: &Path) -> Result<(), KernelError> {
    if parts.is_empty() {
        return Err(KernelError::Occt("No parts provided for STEP export".into()));
    }
    let c_path = c_path(path)?;
    // Owned C strings outlive the FFI call below.
    let mut texts: Vec<(Option<CString>, Option<CString>)> = Vec::with_capacity(parts.len());
    for p in parts {
        let name = p.name.map(|n| c_text(n, "part name")).transpose()?;
        let mat = p.material.map(|(n, _)| c_text(n, "material name")).transpose()?;
        texts.push((name, mat));
    }
    let c_parts: Vec<OcctStepPartC> = parts
        .iter()
        .zip(&texts)
        .map(|(p, (name, mat))| OcctStepPartC {
            shape: p.shape.raw(),
            name_utf8: name.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            has_color: c_int::from(p.color_rgba.is_some()),
            color_rgba: p.color_rgba.unwrap_or([0.0; 4]),
            material_name_utf8: mat.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            density_g_cm3: p.material.map_or(0.0, |(_, d)| d),
        })
        .collect();
    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let ok = unsafe { occt_export_step_parts(c_parts.as_ptr(), c_parts.len(), c_path.as_ptr(), &mut err_ptr) };
    if ok == 0 {
        return Err(take_c_error(err_ptr, "occt_export_step_parts failed"));
    }
    Ok(())
}

/// Reads the part metadata of a STEP file through an XCAF document (`STEPCAFControl_Reader`):
/// one entry per top-level product, with its name, colour and material when the file has them.
pub fn read_step_part_metadata(path: &Path) -> Result<Vec<StepPartMeta>, KernelError> {
    let c_path = c_path(path)?;
    let mut raw: *mut OcctStepPartMetaC = std::ptr::null_mut();
    let mut count = 0usize;
    let mut err_ptr: *mut c_char = std::ptr::null_mut();
    let ok = unsafe { occt_read_step_part_meta(c_path.as_ptr(), &mut raw, &mut count, &mut err_ptr) };
    if ok == 0 {
        return Err(take_c_error(err_ptr, "occt_read_step_part_meta failed"));
    }
    let text = |p: *mut c_char| (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned());
    let metas = if raw.is_null() {
        Vec::new()
    } else {
        unsafe { slice::from_raw_parts(raw, count) }
            .iter()
            .map(|m| StepPartMeta {
                name: text(m.name_utf8),
                color_rgba: (m.has_color != 0).then_some(m.color_rgba),
                material: text(m.material_name_utf8).map(|n| (n, m.density_g_cm3)),
            })
            .collect()
    };
    unsafe { occt_free_step_part_meta(raw, count) };
    Ok(metas)
}

unsafe fn delete_raw_array(arr: *mut *mut OcctShapeHandle) {
    unsafe {
        occt_free_shape_array(arr, 0);
    }
}

/// List order of faces (planes first, then cylinders, then others, by geometry). Only the order of
/// `BRepSceneMesh::faces` / `edges` is canonical; the ids are the persistent ones.
fn canonical_face_sort_key(
    f: &FaceDescriptor,
) -> (u8, (i64, i64, i64), i64, i64, i64, i64) {
    let quantize = |val: f64| -> i64 { (val * 100.0).round() as i64 };
    let quantize_vec = |v: DVec3| -> (i64, i64, i64) { (quantize(v.x), quantize(v.y), quantize(v.z)) };
    match &f.kind {
        FaceSurfaceKind::Plane { origin, normal } => {
            let n = normal.normalize_or_zero();
            (0u8, quantize_vec(n), quantize(origin.z), quantize(origin.y), quantize(origin.x), quantize(f.area_mm2))
        }
        FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => {
            let mut d = axis_dir.normalize_or_zero();
            if d.z < -1e-6 || (d.z.abs() <= 1e-6 && (d.y < -1e-6 || (d.y.abs() <= 1e-6 && d.x < 0.0))) {
                d = -d;
            }
            (1u8, quantize_vec(d), quantize(axis_origin.z), quantize(axis_origin.y), quantize(axis_origin.x), quantize(*radius_mm))
        }
        FaceSurfaceKind::Other => {
            (2u8, (0, 0, 0), 0, 0, 0, quantize(f.area_mm2))
        }
    }
}

fn canonical_edge_sort_key(edge: &EdgePolyline) -> (i64, i64, i64, i64) {
    let quantize = |val: f64| -> i64 { (val * 100.0).round() as i64 };
    if edge.points_mm.is_empty() {
        return (0, 0, 0, 0);
    }
    let p0 = DVec3::new(edge.points_mm.first().unwrap()[0] as f64, edge.points_mm.first().unwrap()[1] as f64, edge.points_mm.first().unwrap()[2] as f64);
    let p1 = DVec3::new(edge.points_mm.last().unwrap()[0] as f64, edge.points_mm.last().unwrap()[1] as f64, edge.points_mm.last().unwrap()[2] as f64);
    let mid = (p0 + p1) * 0.5;
    let mut total_len = 0.0;
    for pair in edge.points_mm.windows(2) {
        let q0 = DVec3::new(pair[0][0] as f64, pair[0][1] as f64, pair[0][2] as f64);
        let q1 = DVec3::new(pair[1][0] as f64, pair[1][1] as f64, pair[1][2] as f64);
        total_len += (q1 - q0).length();
    }
    (quantize(mid.z), quantize(mid.y), quantize(mid.x), quantize(total_len))
}

unsafe fn convert_c_mesh(m: &OcctMeshBufferC) -> BRepSceneMesh {
    let nv = m.num_vertices;
    let raw_pos = if nv > 0 { unsafe { slice::from_raw_parts(m.positions_xyz, nv * 3) } } else { &[] };
    let raw_nrm = if nv > 0 { unsafe { slice::from_raw_parts(m.normals_xyz, nv * 3) } } else { &[] };
    let indices = if m.num_indices > 0 { unsafe { slice::from_raw_parts(m.indices, m.num_indices) }.to_vec() } else { Vec::new() };

    let mut positions_mm = Vec::with_capacity(nv);
    let mut normals = Vec::with_capacity(nv);
    let mut aabb = Aabb3::EMPTY;
    for i in 0..nv {
        let p = [raw_pos[3 * i], raw_pos[3 * i + 1], raw_pos[3 * i + 2]];
        let n = [raw_nrm[3 * i], raw_nrm[3 * i + 1], raw_nrm[3 * i + 2]];
        aabb.include(Vec3::from_array(p));
        positions_mm.push(p);
        normals.push(n);
    }

    // Face and edge ids are the stable local ids assigned by the shim from persistent names:
    // they are kept as-is; the lists are ordered canonically by geometry (ties by id).
    let raw_faces = if m.num_faces > 0 { unsafe { slice::from_raw_parts(m.faces, m.num_faces) } } else { &[] };
    let mut faces: Vec<FaceDescriptor> = raw_faces.iter().map(|f| {
        let kind = match f.surface_kind {
            0 => FaceSurfaceKind::Plane { origin: DVec3::from_array(f.param0), normal: DVec3::from_array(f.param1) },
            1 => FaceSurfaceKind::Cylinder { axis_origin: DVec3::from_array(f.param0), axis_dir: DVec3::from_array(f.param1), radius_mm: f.radius_mm },
            _ => FaceSurfaceKind::Other,
        };
        FaceDescriptor { face_id: f.face_id, kind, area_mm2: f.area_mm2 }
    }).collect();
    let mut face_makers: Vec<(u32, u64)> = raw_faces.iter().filter(|f| f.maker != 0).map(|f| (f.face_id, f.maker)).collect();
    face_makers.sort_unstable();
    let mut edge_makers = Vec::new();
    let mut smooth_edges = Vec::new();
    faces.sort_by(|a, b| canonical_face_sort_key(a).cmp(&canonical_face_sort_key(b)).then(a.face_id.cmp(&b.face_id)));

    let v_fids = if nv > 0 { unsafe { slice::from_raw_parts(m.vertex_face_ids, nv) }.to_vec() } else { Vec::new() };

    let mut edges = Vec::with_capacity(m.num_edges);
    if m.num_edges > 0 && m.total_edge_points > 0 {
        let e_ids = unsafe { slice::from_raw_parts(m.edge_ids, m.num_edges) };
        let makers = unsafe { slice::from_raw_parts(m.edge_makers, 2 * m.num_edges) };
        edge_makers.extend(e_ids.iter().zip(makers.chunks_exact(2)).flat_map(|(id, by)| by.iter().filter(|m| **m != 0).map(|m| (*id, *m))));
        edge_makers.sort_unstable();
        let smooth = unsafe { slice::from_raw_parts(m.edge_smooth, m.num_edges) };
        smooth_edges.extend(e_ids.iter().zip(smooth).filter(|(_, s)| **s != 0).map(|(id, _)| *id));
        smooth_edges.sort_unstable();
        let e_offs = unsafe { slice::from_raw_parts(m.edge_offsets, m.num_edges + 1) };
        let e_pts = unsafe { slice::from_raw_parts(m.edge_points_xyz, m.total_edge_points * 3) };
        let quantize = |val: f64| -> i64 { (val * 100.0).round() as i64 };
        for i in 0..m.num_edges {
            let (s, e) = (e_offs[i] as usize, e_offs[i + 1] as usize);
            let mut pts = Vec::with_capacity(e.saturating_sub(s));
            for k in s..e { pts.push([e_pts[3 * k], e_pts[3 * k + 1], e_pts[3 * k + 2]]); }
            if pts.len() >= 2 {
                let p0 = pts.first().unwrap();
                let p1 = pts.last().unwrap();
                let q0 = (quantize(p0[2] as f64), quantize(p0[1] as f64), quantize(p0[0] as f64));
                let q1 = (quantize(p1[2] as f64), quantize(p1[1] as f64), quantize(p1[0] as f64));
                if q0 > q1 {
                    pts.reverse();
                }
            }
            edges.push(EdgePolyline {
                edge_id: e_ids[i],
                part_id: 0,
                local_edge_index: e_ids[i],
                points_mm: pts,
            });
        }
        edges.sort_by(|a, b| canonical_edge_sort_key(a).cmp(&canonical_edge_sort_key(b)).then(a.edge_id.cmp(&b.edge_id)));
    }

    BRepSceneMesh {
        positions_mm, normals, vertex_face_ids: v_fids, indices, faces, edges, face_makers, edge_makers, smooth_edges,
        bounds: aabb.is_valid().then_some(aabb),
    }
}
