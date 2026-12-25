#![forbid(unsafe_code)]

use inventia_math::{DatumPlane, DVec2, DVec3, PlaneFrame3, SketchConstraint, SketchCurve, SketchRegion};
use serde::{Deserialize, Serialize};

use crate::modelling::*;

pub type FeatureId = u64;
pub type FaceId = u32;
pub type EdgeId = u32;
pub type PartId = u32;

pub fn default_true() -> bool {
    true
}

/// Persistent identity of upstream geometry that a sketch reference entity is projected from.
/// The `*_mm` payloads are the last-known world-space geometry (refreshed by the kernel on every
/// rebuild); identity is defined by [`ExternalRefSource::same_entity`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExternalRefSource {
    SketchPoint { sketch_id: FeatureId, pt_idx: usize },
    SketchCurve { sketch_id: FeatureId, curve_id: u32 },
    PartVertex {
        part_id: PartId,
        local_pos_mm: [f64; 3],
        /// Edge whose start (`at_end == false`) or end vertex this is, when known.
        #[serde(default)]
        edge_id: Option<EdgeId>,
        #[serde(default)]
        at_end: bool,
    },
    PartEdge { part_id: PartId, edge_id: EdgeId, p0_mm: [f64; 3], p1_mm: [f64; 3] },
    CylinderFace { part_id: PartId, face_id: FaceId, axis_origin_mm: [f64; 3], axis_dir: [f64; 3], radius_mm: f64 },
    /// An axis of the sketch's own frame (or its origin, for a point).
    DatumAxis { is_vertical: bool },
    /// The line in which an origin plane (Top / Front / Right) crosses the sketch plane.
    DatumPlane { plane: DatumPlane },
    CustomPlane { plane_id: FeatureId },
}

fn approx_eq3(a: &[f64; 3], b: &[f64; 3], tol: f64) -> bool {
    (a[0] - b[0]).abs() <= tol && (a[1] - b[1]).abs() <= tol && (a[2] - b[2]).abs() <= tol
}

impl ExternalRefSource {
    /// `true` when both sources denote the same upstream entity. Ignores the last-known
    /// coordinates the kernel refreshes, except where position is the only identity available.
    pub fn same_entity(&self, other: &Self) -> bool {
        const TOL: f64 = 1e-3;
        match (self, other) {
            (Self::SketchPoint { sketch_id: a, pt_idx: pa }, Self::SketchPoint { sketch_id: b, pt_idx: pb }) => {
                a == b && pa == pb
            }
            (Self::SketchCurve { sketch_id: a, curve_id: ca }, Self::SketchCurve { sketch_id: b, curve_id: cb }) => {
                a == b && ca == cb
            }
            (
                Self::PartVertex { part_id: a, local_pos_mm: pa, edge_id: ea, at_end: ta },
                Self::PartVertex { part_id: b, local_pos_mm: pb, edge_id: eb, at_end: tb },
            ) => a == b && (approx_eq3(pa, pb, TOL) || (ea.is_some() && ea == eb && ta == tb)),
            (
                Self::PartEdge { part_id: a, edge_id: ea, p0_mm: a0, p1_mm: a1 },
                Self::PartEdge { part_id: b, edge_id: eb, p0_mm: b0, p1_mm: b1 },
            ) => {
                // Same edge id. Curved non-circular edges are projected as several segments
                // sharing one id; those are told apart by their (different) directions, while a
                // refreshed straight edge keeps its direction even after it moved.
                let dir = |p: &[f64; 3], q: &[f64; 3]| {
                    let d = [q[0] - p[0], q[1] - p[1], q[2] - p[2]];
                    let l = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
                    (l > TOL).then(|| [d[0] / l, d[1] / l, d[2] / l])
                };
                a == b
                    && ea == eb
                    && ((approx_eq3(a0, b0, TOL) && approx_eq3(a1, b1, TOL))
                        || (approx_eq3(a0, b1, TOL) && approx_eq3(a1, b0, TOL))
                        || match (dir(a0, a1), dir(b0, b1)) {
                            (Some(u), Some(v)) => (u[0] * v[0] + u[1] * v[1] + u[2] * v[2]).abs() > 0.999,
                            // Closed (circular) edges have coincident endpoints: identity is the id.
                            (None, None) => true,
                            _ => false,
                        })
            }
            (Self::CylinderFace { part_id: a, face_id: fa, .. }, Self::CylinderFace { part_id: b, face_id: fb, .. }) => {
                a == b && fa == fb
            }
            (Self::DatumAxis { is_vertical: a }, Self::DatumAxis { is_vertical: b }) => a == b,
            (Self::DatumPlane { plane: a }, Self::DatumPlane { plane: b }) => a == b,
            (Self::CustomPlane { plane_id: a }, Self::CustomPlane { plane_id: b }) => a == b,
            _ => false,
        }
    }

    /// The sketch's own axes and the origin planes: always there, drawn only while sketching.
    pub fn is_datum(&self) -> bool {
        matches!(self, Self::DatumAxis { .. } | Self::DatumPlane { .. })
    }

    /// The line of a plane in the sketch (origin plane, user plane or own axis).
    pub fn is_plane(&self) -> bool {
        self.is_datum() || matches!(self, Self::CustomPlane { .. })
    }

    /// Upstream part this source lives on, if any.
    pub fn part_id(&self) -> Option<PartId> {
        match self {
            Self::PartVertex { part_id, .. } | Self::PartEdge { part_id, .. } | Self::CylinderFace { part_id, .. } => {
                Some(*part_id)
            }
            _ => None,
        }
    }

    /// Upstream feature (sketch / plane) this source lives on, if any.
    pub fn feature_id(&self) -> Option<FeatureId> {
        match self {
            Self::SketchPoint { sketch_id, .. } | Self::SketchCurve { sketch_id, .. } => Some(*sketch_id),
            Self::CustomPlane { plane_id } => Some(*plane_id),
            _ => None,
        }
    }
}

/// Binds sketch-local reference entities (points / one curve) to an upstream source. The local
/// entities are fixed solver inputs whose coordinates the kernel rewrites on every rebuild.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExternalRefBinding {
    pub source: ExternalRefSource,
    pub local_pt_indices: Vec<usize>,
    pub local_curve_id: Option<u32>,
    /// Set by the kernel when the upstream entity could not be resolved (deleted, or not
    /// upstream of this sketch). The reference keeps its last-known geometry.
    #[serde(default)]
    pub dangling: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct FaceRef {
    pub part_id: PartId,
    pub face_id: FaceId,
    pub centroid_mm: [f64; 3],
    pub normal: [f64; 3],
    #[serde(default)]
    pub pin: FacePin,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SketchPlaneRef {
    Datum(DatumPlane),
    PlanarFace { source_face_id: FaceId, frame: PlaneFrame3, #[serde(default)] pin: FacePin },
    CustomPlane { plane_id: FeatureId, frame: PlaneFrame3 },
}

impl SketchPlaneRef {
    pub fn frame(&self) -> PlaneFrame3 {
        match self {
            Self::Datum(d) => PlaneFrame3::from_datum(*d),
            Self::PlanarFace { frame, .. } | Self::CustomPlane { frame, .. } => *frame,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Datum(DatumPlane::Top) => "Top Plane (XY)".to_string(),
            Self::Datum(DatumPlane::Front) => "Front Plane (XZ)".to_string(),
            Self::Datum(DatumPlane::Right) => "Right Plane (YZ)".to_string(),
            Self::PlanarFace { source_face_id, .. } => format!("Face #{source_face_id}"),
            Self::CustomPlane { plane_id, .. } => format!("Plane #{plane_id}"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum PlaneCreationMode {
    #[default]
    OffsetFromPlane,
    PlaneAndPoint { point_mm: [f64; 3] },
    ThreePoints { pts_mm: [[f64; 3]; 3] },
    LineAndAngle { line_p0_mm: [f64; 3], line_p1_mm: [f64; 3], angle_deg: f64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlaneData {
    pub id: FeatureId,
    pub name: String,
    pub base: SketchPlaneRef,
    pub offset_mm: f64,
    pub tilt_u_deg: f64,
    pub tilt_v_deg: f64,
    pub frame: PlaneFrame3,
    pub visible: bool,
    #[serde(default)]
    pub mode: PlaneCreationMode,
    #[serde(default)]
    pub offset_expr: Option<String>,
    /// Displayed card extent `[u_min, v_min, u_max, v_max]` in plane-local mm (display only;
    /// not centred on the frame origin; `None` = [`crate::datum::DEFAULT_PLANE_BOUNDS_MM`]).
    #[serde(default)]
    pub display_size_mm: Option<[f64; 4]>,
}

impl PlaneData {
    /// Visible plane `offset_mm` along the normal of `base` (no tilt, default display size).
    pub fn new_offset(id: FeatureId, name: String, base: SketchPlaneRef, offset_mm: f64) -> Self {
        let mut p = Self {
            id,
            name,
            base,
            offset_mm,
            tilt_u_deg: 0.0,
            tilt_v_deg: 0.0,
            frame: PlaneFrame3::default(),
            visible: true,
            mode: PlaneCreationMode::OffsetFromPlane,
            offset_expr: None,
            display_size_mm: None,
        };
        p.recompute_frame();
        p
    }

    /// Displayed card bounds `[u_min, v_min, u_max, v_max]` in plane-local mm.
    pub fn display_bounds(&self) -> [f64; 4] {
        self.display_size_mm.unwrap_or(crate::datum::DEFAULT_PLANE_BOUNDS_MM)
    }

    /// Displayed card size `[w, h]` in mm.
    pub fn display_size(&self) -> [f64; 2] {
        crate::datum::plane_bounds_size(self.display_bounds())
    }

    /// Sets the displayed card bounds (clamped by [`crate::datum::clamp_plane_bounds`]; the
    /// default bounds are stored as `None`). Returns `false` for non-finite bounds.
    pub fn set_display_bounds(&mut self, bounds_mm: [f64; 4]) -> bool {
        let Some(b) = crate::datum::clamp_plane_bounds(bounds_mm) else { return false };
        self.display_size_mm = (b != crate::datum::DEFAULT_PLANE_BOUNDS_MM).then_some(b);
        true
    }


    pub fn recompute_frame(&mut self) {
        match &self.mode {
            PlaneCreationMode::OffsetFromPlane => {
                self.frame = self.base.frame().offset_and_tilted(self.offset_mm, self.tilt_u_deg, self.tilt_v_deg);
            }
            PlaneCreationMode::PlaneAndPoint { point_mm } => {
                let pt = DVec3::from_array(*point_mm);
                let base_f = self.base.frame();
                self.frame = PlaneFrame3 {
                    origin: pt,
                    u_axis: base_f.u_axis,
                    v_axis: base_f.v_axis,
                    normal: base_f.normal,
                };
            }
            PlaneCreationMode::ThreePoints { pts_mm } => {
                let p0 = DVec3::from_array(pts_mm[0]);
                let p1 = DVec3::from_array(pts_mm[1]);
                let p2 = DVec3::from_array(pts_mm[2]);
                let u = p1 - p0;
                let v = p2 - p0;
                if u.length_squared() > 1e-12 && v.length_squared() > 1e-12 {
                    self.frame = PlaneFrame3::from_origin_and_axes(p0, u, v);
                } else {
                    self.frame = self.base.frame();
                }
            }
            PlaneCreationMode::LineAndAngle { line_p0_mm, line_p1_mm, angle_deg } => {
                let p0 = DVec3::from_array(*line_p0_mm);
                let p1 = DVec3::from_array(*line_p1_mm);
                let mut u = (p1 - p0).normalize_or_zero();
                if u.length_squared() < 1e-12 {
                    u = DVec3::X;
                }
                let base_n = self.base.frame().normal;
                let mut ref_v = (base_n - u * u.dot(base_n)).normalize_or_zero();
                if ref_v.length_squared() < 1e-12 {
                    ref_v = if u.y.abs() < 0.9 { DVec3::Y } else { DVec3::Z };
                    ref_v = (ref_v - u * u.dot(ref_v)).normalize_or_zero();
                }
                let rot = glam::DQuat::from_axis_angle(u, angle_deg.to_radians());
                let rotated_v = rot * ref_v;
                let normal = u.cross(rotated_v).normalize_or_zero();
                let v_axis = normal.cross(u).normalize_or_zero();
                self.frame = PlaneFrame3 { origin: p0, u_axis: u, v_axis, normal };
            }
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SketchSegment {
    pub start_idx: usize,
    pub end_idx: usize,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RegionRef {
    pub sketch_id: FeatureId,
    pub region_index: u32,
    #[serde(default)]
    pub pin: RegionPin,
}

impl RegionRef {
    pub fn new(sketch_id: FeatureId, region_index: u32) -> Self {
        Self { sketch_id, region_index, pin: RegionPin::default() }
    }
}

pub const IMPRINT_DISABLED_SENTINEL: u32 = u32::MAX;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SketchData {
    pub id: FeatureId,
    pub name: String,
    pub plane: SketchPlaneRef,
    pub points: Vec<DVec2>,
    pub segments: Vec<SketchSegment>,
    pub curves: Vec<SketchCurve>,
    pub constraints: Vec<SketchConstraint>,
    #[serde(default)]
    pub construction_curves: Vec<u32>,
    pub closed_loops: Vec<Vec<DVec2>>,
    pub regions: Vec<SketchRegion>,
    pub visible: bool,
    #[serde(default)]
    pub next_curve_id_counter: u32,
    #[serde(default)]
    pub user_points: Vec<usize>,
    #[serde(default)]
    pub auto_hidden_once: bool,
    #[serde(default)]
    pub external_bindings: Vec<ExternalRefBinding>,
}

impl SketchData {
    pub fn new(id: FeatureId, name: String, plane: SketchPlaneRef) -> Self {
        Self {
            id,
            name,
            plane,
            points: Vec::new(),
            segments: Vec::new(),
            curves: Vec::new(),
            constraints: Vec::new(),
            construction_curves: Vec::new(),
            closed_loops: Vec::new(),
            regions: Vec::new(),
            visible: true,
            next_curve_id_counter: 0,
            user_points: Vec::new(),
            auto_hidden_once: false,
            external_bindings: Vec::new(),
        }
    }

    pub fn alloc_curve_id(&mut self) -> u32 {
        let max_id = self.curves.iter().map(SketchCurve::id).max().unwrap_or(0);
        self.next_curve_id_counter = self.next_curve_id_counter.max(max_id) + 1;
        self.next_curve_id_counter
    }

    pub fn next_curve_id(&self) -> u32 {
        let max_id = self.curves.iter().map(SketchCurve::id).max().unwrap_or(0);
        self.next_curve_id_counter.max(max_id) + 1
    }

    pub fn next_dimension_id(&self) -> u32 {
        self.constraints
            .iter()
            .filter_map(|c| match c {
                SketchConstraint::Dimension { id, .. } => Some(*id),
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    pub fn recompute_loops(&mut self) {
        if self.curves.is_empty() && !self.segments.is_empty() {
            for (idx, seg) in self.segments.iter().enumerate() {
                self.curves.push(SketchCurve::Line {
                    id: (idx + 1) as u32,
                    start_idx: seg.start_idx,
                    end_idx: seg.end_idx,
                });
            }
        }

        self.segments = self
            .curves
            .iter()
            .filter_map(|c| match *c {
                SketchCurve::Line { start_idx, end_idx, .. } => Some(SketchSegment { start_idx, end_idx }),
                _ => None,
            })
            .collect();

        let excluded = self.profile_excluded_curves();
        let (classified, regions) = inventia_math::extract_sketch_regions_full(
            &self.points,
            &self.curves,
            &excluded,
            &self.constraints,
        );
        self.closed_loops = classified.loops_ccw;
        self.regions = regions;
    }

    pub fn solve_and_recompute_loops(&mut self) {
        if !self.constraints.is_empty() || self.curves.iter().any(|c| matches!(c, SketchCurve::Arc { .. })) {
            inventia_math::solve_sketch_constraints(&mut self.points, &mut self.curves, &self.constraints, 60);
        }
        self.recompute_loops();
    }

    /// Curve ids of projected reference entities (bound to upstream geometry).
    pub fn reference_curve_ids(&self) -> Vec<u32> {
        self.external_bindings.iter().filter_map(|b| b.local_curve_id).collect()
    }

    pub fn is_reference_curve(&self, curve_id: u32) -> bool {
        self.external_bindings.iter().any(|b| b.local_curve_id == Some(curve_id))
    }

    /// `true` for points owned by a reference entity (bound point, or endpoint/center of a
    /// reference curve). Such points are solver inputs and must never be dragged or edited.
    pub fn is_reference_point(&self, pt_idx: usize) -> bool {
        self.external_bindings.iter().any(|b| {
            b.local_pt_indices.contains(&pt_idx)
                || b.local_curve_id.is_some_and(|cid| {
                    self.curves.iter().any(|c| {
                        c.id() == cid
                            && match *c {
                                SketchCurve::Line { start_idx, end_idx, .. } => start_idx == pt_idx || end_idx == pt_idx,
                                SketchCurve::Circle { center_idx, .. } => center_idx == pt_idx,
                                SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                                    center_idx == pt_idx || start_idx == pt_idx || end_idx == pt_idx
                                }
                            }
                    })
                })
        })
    }

    /// Drops reference bindings that can never be valid (self-references, stale local indices or
    /// curve ids, duplicate bindings for the same entity) so a malformed upsert cannot corrupt
    /// the kernel refresh. Returns the number of bindings removed.
    pub fn sanitize_references(&mut self) -> usize {
        let before = self.external_bindings.len();
        let own_id = self.id;
        let n_pts = self.points.len();
        let curve_ids: Vec<u32> = self.curves.iter().map(SketchCurve::id).collect();
        let mut kept: Vec<ExternalRefBinding> = Vec::with_capacity(before);
        for b in std::mem::take(&mut self.external_bindings) {
            let self_ref = b.source.feature_id() == Some(own_id);
            let bad_pts = b.local_pt_indices.iter().any(|&p| p >= n_pts);
            let bad_curve = b.local_curve_id.is_some_and(|c| !curve_ids.contains(&c));
            let empty = b.local_pt_indices.is_empty() && b.local_curve_id.is_none();
            let dup = kept.iter().any(|k| {
                k.source.same_entity(&b.source)
                    && k.local_curve_id.is_some() == b.local_curve_id.is_some()
                    && (k.local_curve_id == b.local_curve_id || k.local_pt_indices == b.local_pt_indices)
            });
            if !(self_ref || bad_pts || bad_curve || empty || dup) {
                kept.push(b);
            }
        }
        self.external_bindings = kept;
        before - self.external_bindings.len()
    }

    /// Number of references whose upstream source could not be resolved on the last rebuild.
    pub fn dangling_reference_count(&self) -> usize {
        self.external_bindings.iter().filter(|b| b.dangling).count()
    }

    /// Curves that never form profiles/regions: construction curves and projected references.
    pub fn profile_excluded_curves(&self) -> Vec<u32> {
        let mut ids = self.construction_curves.clone();
        for id in self.reference_curve_ids() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    pub fn imprint_face(&self) -> bool {
        !self.construction_curves.contains(&IMPRINT_DISABLED_SENTINEL)
    }

    pub fn set_imprint_face(&mut self, enabled: bool) {
        self.construction_curves.retain(|&id| id != IMPRINT_DISABLED_SENTINEL);
        if !enabled {
            self.construction_curves.push(IMPRINT_DISABLED_SENTINEL);
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExtrudeMode {
    New,
    Add,
    Remove,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtrudeData {
    pub id: FeatureId,
    pub name: String,
    pub sketch_id: FeatureId,
    pub selected_regions: Vec<RegionRef>,
    #[serde(default)]
    pub selected_faces: Vec<FaceRef>,
    pub depth_mm: f64,
    pub symmetric: bool,
    pub mode: ExtrudeMode,
    pub target_parts: Vec<PartId>,
    #[serde(default = "default_true")]
    pub merge_all: bool,
    #[serde(default)]
    pub offset_mm: f64,
    #[serde(default)]
    pub depth_expr: Option<String>,
    #[serde(default)]
    pub offset_expr: Option<String>,
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum RevolveAxis {
    SketchU,
    SketchV,
    SketchLine { sketch_id: FeatureId, curve_id: u32 },
    WorldX,
    WorldY,
    WorldZ,
    Custom { origin_mm: [f64; 3], dir: [f64; 3] },
}

impl RevolveAxis {
    pub fn label(&self) -> String {
        match self {
            Self::SketchU => "Sketch Horizontal (U)".to_string(),
            Self::SketchV => "Sketch Vertical (V)".to_string(),
            Self::SketchLine { curve_id, .. } => format!("Sketch Line #{curve_id}"),
            Self::WorldX => "World X Axis".to_string(),
            Self::WorldY => "World Y Axis".to_string(),
            Self::WorldZ => "World Z Axis (+Z)".to_string(),
            Self::Custom { .. } => "Custom Axis".to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RevolveData {
    pub id: FeatureId,
    pub name: String,
    pub sketch_id: FeatureId,
    pub selected_regions: Vec<RegionRef>,
    pub axis: RevolveAxis,
    pub angle_deg: f64,
    pub symmetric: bool,
    pub mode: ExtrudeMode,
    pub target_parts: Vec<PartId>,
    #[serde(default = "default_true")]
    pub merge_all: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgeRef {
    pub part_id: PartId,
    pub edge_id: EdgeId,
    pub local_edge_index: u32,
    pub midpoint_mm: [f64; 3],
    #[serde(default)]
    pub pin: EdgePin,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FilletData {
    pub id: FeatureId,
    pub name: String,
    pub edges: Vec<EdgeRef>,
    pub radius_mm: f64,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChamferMode {
    EqualDistance,
    TwoDistances,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChamferData {
    pub id: FeatureId,
    pub name: String,
    pub edges: Vec<EdgeRef>,
    pub mode: ChamferMode,
    pub dist1_mm: f64,
    pub dist2_mm: f64,
    pub flip_direction: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MirrorData {
    pub id: FeatureId,
    pub name: String,
    pub target_parts: Vec<PartId>,
    pub mirror_plane: SketchPlaneRef,
    pub merge: bool,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BooleanOp {
    Union,
    Subtract,
    Intersect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BooleanData {
    pub id: FeatureId,
    pub name: String,
    pub op: BooleanOp,
    pub targets: Vec<PartId>,
    pub tools: Vec<PartId>,
    pub keep_tools: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ImportStepData {
    pub id: FeatureId,
    pub name: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DerivedData {
    pub id: FeatureId,
    pub name: String,
    /// `None` if from active document, or `Some(path)` if from an external `.inventia` library file!
    #[serde(default)]
    pub external_doc_path: Option<String>,
    pub source_tab_id: u64,
    pub selected_part_ids: Vec<PartId>,
    #[serde(default)]
    pub config_overrides: Vec<(String, f64)>,
    #[serde(default)]
    pub source_version_tag: Option<String>,
}

/// A Part Studio sketch placed into an Assembly tab as a display-only reference (no solids,
/// no mates). Lives in the assembly tab's feature list. Planes and every other feature kind
/// are not importable into assemblies.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssemblySketchData {
    pub id: FeatureId,
    pub name: String,
    /// Part Studio tab that owns the source sketch (same document).
    pub source_tab_id: u64,
    pub source_sketch_id: FeatureId,
    /// Placement pose, same convention as `AssemblyInstance`: `p -> R_xyz(rotation_deg) * p + t`.
    pub translation_mm: [f64; 3],
    /// Degrees (XYZ Euler).
    pub rotation_deg: [f64; 3],
    pub visible: bool,
}

impl AssemblySketchData {
    /// Placement of sketch `source_sketch_id` of Part Studio `source_tab_id` at the assembly
    /// origin (identity pose), visible, with id 0 (the server allocates one).
    pub fn new(name: String, source_tab_id: u64, source_sketch_id: FeatureId) -> Self {
        Self { id: 0, name, source_tab_id, source_sketch_id, translation_mm: [0.0; 3], rotation_deg: [0.0; 3], visible: true }
    }

    /// `frame` (source Part Studio space) moved by this placement's pose into assembly space.
    pub fn world_frame(&self, frame: PlaneFrame3) -> PlaneFrame3 {
        let [rx, ry, rz] = self.rotation_deg.map(f64::to_radians);
        let r = glam::DMat3::from_euler(glam::EulerRot::XYZ, rx, ry, rz);
        PlaneFrame3 {
            origin: r * frame.origin + DVec3::from_array(self.translation_mm),
            u_axis: r * frame.u_axis,
            v_axis: r * frame.v_axis,
            normal: r * frame.normal,
        }
    }

    /// The source sketch positioned in assembly space, ready for display: `id`, `name` and
    /// `visible` are the placement's, `plane` is
    /// `SketchPlaneRef::CustomPlane { plane_id: self.id, frame: <world frame> }`, and
    /// constraints / reference bindings are dropped (the copy is not editable).
    pub fn place(&self, source: &SketchData) -> SketchData {
        let mut s = source.clone();
        s.id = self.id;
        s.name = self.name.clone();
        s.visible = self.visible;
        s.plane = SketchPlaneRef::CustomPlane { plane_id: self.id, frame: self.world_frame(source.plane.frame()) };
        s.constraints.clear();
        s.external_bindings.clear();
        s
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomScriptParamDef {
    pub name: String,
    pub label: String,
    pub default_val: f64,
    pub min_val: f64,
    pub max_val: f64,
    pub unit: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomScriptManifest {
    pub uuid: String,
    pub name: String,
    pub description: String,
    pub author_email: String,
    pub script_py: String,
    pub params: Vec<CustomScriptParamDef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CustomScriptData {
    pub id: FeatureId,
    pub name: String,
    pub script_uuid: String,
    pub script_name: String,
    pub script_py: String,
    pub param_values: Vec<(String, f64)>,
    pub plane: SketchPlaneRef,
    pub mode: ExtrudeMode,
    #[serde(default)]
    pub target_parts: Vec<PartId>,
    #[serde(default = "default_true")]
    pub merge_all: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SweepData {
    pub id: FeatureId,
    pub name: String,
    pub profile_sketch_id: FeatureId,
    pub selected_regions: Vec<RegionRef>,
    #[serde(default)]
    pub selected_faces: Vec<FaceRef>,
    pub path_sketch_id: FeatureId,
    #[serde(default)]
    pub path_curve_ids: Vec<u32>,
    #[serde(default)]
    pub path_edges: Vec<EdgeRef>,
    pub mode: ExtrudeMode,
    #[serde(default)]
    pub target_parts: Vec<PartId>,
    #[serde(default = "default_true")]
    pub merge_all: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FeatureNode {
    Plane(PlaneData),
    Sketch(SketchData),
    Extrude(ExtrudeData),
    Revolve(RevolveData),
    Sweep(SweepData),
    Fillet(FilletData),
    Chamfer(ChamferData),
    Mirror(MirrorData),
    Boolean(BooleanData),
    ImportStep(ImportStepData),
    Derived(DerivedData),
    CustomScript(CustomScriptData),
    /// Assembly tabs only: a Part Studio sketch placed as a display reference.
    AssemblySketch(AssemblySketchData),
    Hole(HoleData),
    Loft(LoftData),
    Surface(SurfaceData),
    SheetMetal(SheetMetalData),
    Frame(FrameData),
    Body(BodyData),
}

impl FeatureNode {
    /// Sketches the feature is made from.
    pub fn used_sketches(&self) -> Vec<FeatureId> {
        let mut out: Vec<FeatureId> = Vec::new();
        match self {
            Self::Extrude(e) => {
                out.push(e.sketch_id);
                out.extend(e.selected_regions.iter().map(|r| r.sketch_id));
            }
            Self::Revolve(r) => {
                out.push(r.sketch_id);
                out.extend(r.selected_regions.iter().map(|r| r.sketch_id));
                if let RevolveAxis::SketchLine { sketch_id, .. } = r.axis {
                    out.push(sketch_id);
                }
            }
            Self::Sweep(s) => {
                out.extend([s.profile_sketch_id, s.path_sketch_id]);
                out.extend(s.selected_regions.iter().map(|r| r.sketch_id));
            }
            Self::Hole(h) => {
                if let HolePlacement::Sketch { sketch_id, .. } = h.placement {
                    out.push(sketch_id);
                }
            }
            Self::Loft(l) => out.extend(l.sections.iter().filter_map(|s| match s {
                LoftSection::Sketch { sketch_id, .. } | LoftSection::Point { sketch_id, .. } => Some(*sketch_id),
                LoftSection::Face(_) | LoftSection::Edges(_) => None,
            })),
            Self::Surface(s) => match &s.op {
                SurfaceOp::Extrude { curves, .. } | SurfaceOp::Fill { curves } => out.push(curves.sketch_id),
                SurfaceOp::Revolve { curves, axis, .. } => {
                    out.push(curves.sketch_id);
                    if let RevolveAxis::SketchLine { sketch_id, .. } = axis {
                        out.push(*sketch_id);
                    }
                }
                SurfaceOp::Sweep { curves, path } => out.extend([curves.sketch_id, path.sketch_id]),
                SurfaceOp::Offset { .. } | SurfaceOp::Cut { .. } | SurfaceOp::Thicken { .. } | SurfaceOp::Sew { .. } => {}
            },
            Self::SheetMetal(s) => match &s.op {
                SheetMetalOp::Base { sketch_id, .. } | SheetMetalOp::Contour { sketch_id, .. } => out.push(*sketch_id),
                SheetMetalOp::Flange { .. } | SheetMetalOp::FlatPattern { .. } => {}
            },
            Self::Frame(f) => out.extend(f.paths.iter().map(|p| p.sketch_id)),
            Self::Body(b) => out.extend(b.op.axes().iter().filter_map(|a| if let RevolveAxis::SketchLine { sketch_id, .. } = a { Some(*sketch_id) } else { None })),
            Self::Plane(_) | Self::Sketch(_) | Self::Fillet(_) | Self::Chamfer(_) | Self::Mirror(_) | Self::Boolean(_) | Self::ImportStep(_)
            | Self::Derived(_) | Self::CustomScript(_) | Self::AssemblySketch(_) => {}
        }
        out.retain(|id| *id != 0);
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Earlier features it repeats.
    pub fn used_features(&self) -> &[FeatureId] {
        if let Self::Body(b) = self { b.op.features() } else { &[] }
    }

    /// Parts a feature works on that adds nothing of its own without them.
    pub fn works_on(&self) -> Vec<PartId> {
        match self {
            Self::Fillet(f) => f.edges.iter().map(|e| e.part_id).collect(),
            Self::Chamfer(c) => c.edges.iter().map(|e| e.part_id).collect(),
            Self::Mirror(m) => m.target_parts.clone(),
            Self::Boolean(b) => b.targets.iter().chain(&b.tools).copied().collect(),
            Self::Surface(s) => match &s.op {
                SurfaceOp::Offset { faces, .. } => faces.iter().map(|f| f.part_id).collect(),
                SurfaceOp::Cut { targets, .. } => targets.clone(),
                SurfaceOp::Thicken { part_id, .. } => vec![*part_id],
                SurfaceOp::Sew { parts, .. } => parts.clone(),
                _ => Vec::new(),
            },
            Self::SheetMetal(s) => match &s.op {
                SheetMetalOp::Flange { edges, .. } => edges.iter().map(|e| e.part_id).collect(),
                SheetMetalOp::FlatPattern { part_id, .. } => vec![*part_id],
                _ => Vec::new(),
            },
            Self::Body(b) if b.op.features().is_empty() => b.op.parts(),
            _ => Vec::new(),
        }
    }

    /// The plane feature this one stands on.
    pub fn used_plane(&self) -> Option<FeatureId> {
        let plane = match self {
            Self::Plane(p) => &p.base,
            Self::Sketch(s) => &s.plane,
            Self::Mirror(m) => &m.mirror_plane,
            Self::CustomScript(s) => &s.plane,
            Self::Hole(HoleData { placement: HolePlacement::Plane { plane, .. }, .. }) => plane,
            Self::Surface(SurfaceData { op: SurfaceOp::Cut { tool: CutTool::Plane(plane), .. }, .. }) => plane,
            _ => return None,
        };
        if let SketchPlaneRef::CustomPlane { plane_id, .. } = plane { Some(*plane_id) } else { None }
    }

    /// How the feature's solid meets the parts that are there; `None`: it only changes parts, or
    /// always makes new ones.
    pub fn mode(&self) -> Option<ExtrudeMode> {
        match self {
            Self::Extrude(e) => Some(e.mode),
            Self::Revolve(r) => Some(r.mode),
            Self::Sweep(s) => Some(s.mode),
            Self::CustomScript(s) => Some(s.mode),
            Self::Loft(l) if !l.surface => Some(l.mode),
            Self::Surface(SurfaceData { op: SurfaceOp::Thicken { mode, .. }, .. }) => Some(*mode),
            Self::Hole(_) => Some(ExtrudeMode::Remove),
            _ => None,
        }
    }

    /// May change how many parts there are.
    pub fn changes_part_count(&self) -> bool {
        self.mode() == Some(ExtrudeMode::New)
            || matches!(self, Self::Mirror(_) | Self::Boolean(_) | Self::Loft(LoftData { surface: true, .. }) | Self::Surface(_) | Self::Frame(_))
            || matches!(self, Self::Body(b) if !matches!(b.op, BodyOp::Shell { .. }))
            || matches!(self, Self::SheetMetal(s) if !matches!(s.op, SheetMetalOp::Flange { .. }))
    }

    pub fn id(&self) -> FeatureId {
        match self {
            Self::Plane(p) => p.id,
            Self::Sketch(s) => s.id,
            Self::Extrude(e) => e.id,
            Self::Revolve(r) => r.id,
            Self::Sweep(s) => s.id,
            Self::Fillet(f) => f.id,
            Self::Chamfer(c) => c.id,
            Self::Mirror(m) => m.id,
            Self::Boolean(b) => b.id,
            Self::ImportStep(s) => s.id,
            Self::Derived(d) => d.id,
            Self::CustomScript(fs) => fs.id,
            Self::AssemblySketch(a) => a.id,
            Self::Hole(f) => f.id,
            Self::Loft(f) => f.id,
            Self::Surface(f) => f.id,
            Self::SheetMetal(f) => f.id,
            Self::Frame(f) => f.id,
            Self::Body(f) => f.id,
        }
    }

    pub fn set_id(&mut self, id: FeatureId) {
        match self {
            Self::Plane(p) => p.id = id,
            Self::Sketch(s) => s.id = id,
            Self::Extrude(e) => e.id = id,
            Self::Revolve(r) => r.id = id,
            Self::Sweep(s) => s.id = id,
            Self::Fillet(f) => f.id = id,
            Self::Chamfer(c) => c.id = id,
            Self::Mirror(m) => m.id = id,
            Self::Boolean(b) => b.id = id,
            Self::ImportStep(s) => s.id = id,
            Self::Derived(d) => d.id = id,
            Self::CustomScript(fs) => fs.id = id,
            Self::AssemblySketch(a) => a.id = id,
            Self::Hole(f) => f.id = id,
            Self::Loft(f) => f.id = id,
            Self::Surface(f) => f.id = id,
            Self::SheetMetal(f) => f.id = id,
            Self::Frame(f) => f.id = id,
            Self::Body(f) => f.id = id,
        }
    }

    /// "<kind> <n>" for a new feature, one above the highest number in use: deleting features or
    /// switching tabs never leads to two of the same name.
    pub fn new_name(features: &[FeatureNode], kind: &str) -> String {
        let used = features.iter().filter_map(|f| f.name().strip_prefix(kind)?.trim().parse::<u32>().ok()).max();
        format!("{kind} {}", used.unwrap_or(0).saturating_add(1))
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Plane(p) => &p.name,
            Self::Sketch(s) => &s.name,
            Self::Extrude(e) => &e.name,
            Self::Revolve(r) => &r.name,
            Self::Sweep(s) => &s.name,
            Self::Fillet(f) => &f.name,
            Self::Chamfer(c) => &c.name,
            Self::Mirror(m) => &m.name,
            Self::Boolean(b) => &b.name,
            Self::ImportStep(s) => &s.name,
            Self::Derived(d) => &d.name,
            Self::CustomScript(fs) => &fs.name,
            Self::AssemblySketch(a) => &a.name,
            Self::Hole(f) => &f.name,
            Self::Loft(f) => &f.name,
            Self::Surface(f) => &f.name,
            Self::SheetMetal(f) => &f.name,
            Self::Frame(f) => &f.name,
            Self::Body(f) => &f.name,
        }
    }

    pub fn name_mut(&mut self) -> &mut String {
        match self {
            Self::Plane(p) => &mut p.name,
            Self::Sketch(s) => &mut s.name,
            Self::Extrude(e) => &mut e.name,
            Self::Revolve(r) => &mut r.name,
            Self::Sweep(s) => &mut s.name,
            Self::Fillet(f) => &mut f.name,
            Self::Chamfer(c) => &mut c.name,
            Self::Mirror(m) => &mut m.name,
            Self::Boolean(b) => &mut b.name,
            Self::ImportStep(s) => &mut s.name,
            Self::Derived(d) => &mut d.name,
            Self::CustomScript(fs) => &mut fs.name,
            Self::AssemblySketch(a) => &mut a.name,
            Self::Hole(f) => &mut f.name,
            Self::Loft(f) => &mut f.name,
            Self::Surface(f) => &mut f.name,
            Self::SheetMetal(f) => &mut f.name,
            Self::Frame(f) => &mut f.name,
            Self::Body(f) => &mut f.name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_feature_never_gets_a_name_in_use() {
        let named = |n: &str| FeatureNode::Sketch(SketchData::new(1, n.into(), SketchPlaneRef::Datum(DatumPlane::Top)));
        assert_eq!(FeatureNode::new_name(&[], "Sketch"), "Sketch 1");
        let left = [named("Sketch 3"), named("Base"), named("Sketch 1")];
        assert_eq!(FeatureNode::new_name(&left, "Sketch"), "Sketch 4", "Sketch 2 was deleted");
        assert_eq!(FeatureNode::new_name(&left, "Extrude"), "Extrude 1");
    }

    #[test]
    fn test_sketch_imprint_face_sentinel() {
        let mut sk = SketchData::new(1, "Test".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
        assert!(sk.imprint_face());

        sk.set_imprint_face(false);
        assert!(!sk.imprint_face());
        assert!(sk.construction_curves.contains(&IMPRINT_DISABLED_SENTINEL));

        sk.set_imprint_face(true);
        assert!(sk.imprint_face());
        assert!(!sk.construction_curves.contains(&IMPRINT_DISABLED_SENTINEL));
    }

    #[test]
    fn test_external_ref_identity_and_sanitize() {
        let e = |p0: [f64; 3], p1: [f64; 3]| ExternalRefSource::PartEdge { part_id: 1, edge_id: 7, p0_mm: p0, p1_mm: p1 };
        // A refreshed (moved) straight edge is the same entity; another segment of a curve is not.
        assert!(e([0.0, 0.0, 0.0], [10.0, 0.0, 0.0]).same_entity(&e([0.0, 5.0, 0.0], [30.0, 5.0, 0.0])));
        assert!(!e([0.0, 0.0, 0.0], [10.0, 0.0, 0.0]).same_entity(&e([10.0, 0.0, 0.0], [15.0, 5.0, 0.0])));
        assert!(!e([0.0, 0.0, 0.0], [10.0, 0.0, 0.0])
            .same_entity(&ExternalRefSource::PartEdge { part_id: 2, edge_id: 7, p0_mm: [0.0; 3], p1_mm: [10.0, 0.0, 0.0] }));

        let mut sk = SketchData::new(5, "S".into(), SketchPlaneRef::Datum(DatumPlane::Top));
        sk.points = vec![DVec2::ZERO, DVec2::new(10.0, 0.0)];
        sk.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        let b = |source, pts: Vec<usize>, cid| ExternalRefBinding { source, local_pt_indices: pts, local_curve_id: cid, dangling: false };
        sk.external_bindings = vec![
            b(e([0.0; 3], [10.0, 0.0, 0.0]), vec![0, 1], Some(1)),
            b(e([0.0; 3], [10.0, 0.0, 0.0]), vec![0, 1], Some(1)), // duplicate
            b(ExternalRefSource::SketchPoint { sketch_id: 5, pt_idx: 0 }, vec![0], None), // self reference
            b(ExternalRefSource::SketchPoint { sketch_id: 2, pt_idx: 0 }, vec![9], None), // stale index
            b(ExternalRefSource::SketchCurve { sketch_id: 2, curve_id: 3 }, vec![0, 1], Some(42)), // stale curve
        ];
        assert_eq!(sk.sanitize_references(), 4);
        assert_eq!(sk.external_bindings.len(), 1);
        assert!(sk.is_reference_curve(1) && sk.is_reference_point(0) && sk.is_reference_point(1));
        assert_eq!(sk.profile_excluded_curves(), vec![1]);
    }
}
