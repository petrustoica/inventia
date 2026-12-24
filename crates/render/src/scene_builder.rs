use inventia_math::{
    DVec2, DVec3, DatumPlane, GpuLineVertex, GpuMeshVertex, GpuPointSprite, Mat4, MateFrame, PlaneFrame3, Vec3,
};
use inventia_protocol::datum::{datum_plane_bounds, datum_visible};
use inventia_protocol::{
    AssemblyInstance, BRepSceneMesh, DatumDisplay, DatumKind, EdgeId, FeatureId, PartBody, PartId, PlaneData,
    RegionRef, SketchData,
};

use crate::picking::DATUM_EXTENT_MM;
use crate::sketch_render::{append_active_sketch_grid, append_sketch, append_uv_dot};

#[derive(Clone, Debug)]
pub struct SketchOverlayInput<'a> {
    pub active_sketch: Option<&'a SketchData>,
    /// Live rubber-band preview segments `(uv_start, uv_end)` in active sketch space.
    pub preview_segments: &'a [(DVec2, DVec2)],
    /// Snapped cursor `(u, v)` + `is_snapped_to_feature` flag.
    pub cursor_uv: Option<(DVec2, bool)>,
    /// Global "Planes" view toggle (datum plane cards only; axes / origin follow `datum_display`).
    pub show_datums: bool,
    /// Per-tab datum names / visibility / plane sizes (sparse; absent = default).
    pub datum_display: &'a [DatumDisplay],
    pub hovered_datum: Option<DatumPlane>,
    pub selected_datum: Option<DatumPlane>,

    // Multi-body parts & preview
    pub parts: &'a [PartBody],
    pub selected_part_id: Option<PartId>,
    pub selected_face_ids: &'a [u32],
    pub preview_mesh: Option<&'a BRepSceneMesh>,
    pub preview_is_cut: bool,

    // Custom construction planes
    pub custom_planes: &'a [&'a PlaneData],
    pub hovered_custom_plane: Option<FeatureId>,
    pub selected_custom_plane: Option<FeatureId>,

    // Selectable sketch regions
    pub hovered_region: Option<RegionRef>,
    pub selected_regions: &'a [RegionRef],

    // Sketch constraints & smart dimensions
    pub selected_curves: &'a [u32],
    pub selected_points: &'a [usize],
    pub inference_lines: &'a [(DVec2, DVec2)],
    pub hovered_constraint_idx: Option<usize>,
    pub selected_constraint_indices: &'a [usize],

    // Hover, selection & section overlays
    pub hovered_edge_id: Option<EdgeId>,
    pub selected_edge_ids: &'a [EdgeId],
    pub hovered_sketch_curve: Option<u32>,
    pub hovered_sketch_point: Option<usize>,
    pub external_preview_lines: &'a [(DVec2, DVec2)],
    pub section_plane_card: Option<PlaneFrame3>,

    /// 3D Measure tool closest-point segment `(p0_mm, p1_mm)` in world space.
    pub measure_line_mm: Option<([f32; 3], [f32; 3])>,
    /// 3D Center-of-Mass marker position in world space (`mm`).
    /// Assembly mode instances `(instance, source_part_body)`.
    pub assembly_instances: &'a [(AssemblyInstance, &'a PartBody)],
    pub selected_instance_id: Option<u64>,
    /// 3D XYZ Triad Gizmo origin & scale (`(origin_mm, arrow_len_mm)`) for moving selected assembly instance.
    pub gizmo_state: Option<([f32; 3], f32, Option<u8>)>, // (origin_mm, arrow_len_mm, hovered_axis: 0=X,1=Y,2=Z)

    pub hovered_vertex_mm: Option<[f32; 3]>,
    pub selected_vertices_mm: &'a [[f32; 3]],
    pub mate_references_3d: &'a [inventia_math::MateFrame],
    pub hovered_mate_reference: Option<inventia_math::MateFrame>,
    /// Selected mate references (world frames), drawn highlighted.
    pub selected_mate_references: &'a [inventia_math::MateFrame],
    pub candidate_mate_points: Vec<[f32; 3]>,
    pub candidate_mate_squares: Vec<[f32; 3]>,
    pub camera_distance_mm: f32,
    pub show_all_sketch_constraints: bool,
    pub hovered_sketch_curve_id: Option<u32>,
    pub hovered_sketch_point_idx: Option<usize>,
    pub preview_is_construction: bool,
}

pub type OverlayBuildParams<'a> = SketchOverlayInput<'a>;

impl<'a> Default for SketchOverlayInput<'a> {
    fn default() -> Self {
        Self {
            active_sketch: None,
            preview_segments: &[],
            cursor_uv: None,
            show_datums: false,
            datum_display: &[],
            hovered_datum: None,
            selected_datum: None,
            parts: &[],
            selected_part_id: None,
            selected_face_ids: &[],
            preview_mesh: None,
            preview_is_cut: false,
            custom_planes: &[],
            hovered_custom_plane: None,
            selected_custom_plane: None,
            hovered_region: None,
            selected_regions: &[],
            selected_curves: &[],
            selected_points: &[],
            inference_lines: &[],
            hovered_constraint_idx: None,
            selected_constraint_indices: &[],
            hovered_edge_id: None,
            selected_edge_ids: &[],
            hovered_sketch_curve: None,
            hovered_sketch_point: None,
            external_preview_lines: &[],
            section_plane_card: None,
            measure_line_mm: None,
            assembly_instances: &[],
            selected_instance_id: None,
            gizmo_state: None,
            hovered_vertex_mm: None,
            selected_vertices_mm: &[],
            mate_references_3d: &[],
            hovered_mate_reference: None,
            selected_mate_references: &[],
            candidate_mate_points: Vec::new(),
            candidate_mate_squares: Vec::new(),
            camera_distance_mm: 180.0,
            show_all_sketch_constraints: false,
            hovered_sketch_curve_id: None,
            hovered_sketch_point_idx: None,
            preview_is_construction: false,
        }
    }
}

#[derive(Default)]
pub struct BuiltGpuGeometry {
    pub opaque_verts: Vec<GpuMeshVertex>,
    pub opaque_indices: Vec<u32>,
    pub alpha_verts: Vec<GpuMeshVertex>,
    pub alpha_indices: Vec<u32>,
    pub line_verts: Vec<GpuLineVertex>,
    /// Screen-space point markers (constant pixel size).
    pub points: Vec<GpuPointSprite>,
    /// Ranges of `line_verts` drawn without depth test, on top of parts (sketches stay
    /// visible through solids). Sorted, non-overlapping.
    pub xray_line_ranges: Vec<std::ops::Range<u32>>,
    /// Ranges of `points` drawn without depth test. Sorted, non-overlapping.
    pub xray_point_ranges: Vec<std::ops::Range<u32>>,
}

impl BuiltGpuGeometry {
    /// Appends `other` after `self` (indices and x-ray ranges re-based), e.g. to merge
    /// simulation results / glyphs (`sim_render`) into the dynamic overlay.
    pub fn append(&mut self, other: &BuiltGpuGeometry) {
        let ob = self.opaque_verts.len() as u32;
        self.opaque_verts.extend_from_slice(&other.opaque_verts);
        self.opaque_indices.extend(other.opaque_indices.iter().map(|i| i + ob));
        let ab = self.alpha_verts.len() as u32;
        self.alpha_verts.extend_from_slice(&other.alpha_verts);
        self.alpha_indices.extend(other.alpha_indices.iter().map(|i| i + ab));
        let lb = self.line_verts.len() as u32;
        self.line_verts.extend_from_slice(&other.line_verts);
        self.xray_line_ranges.extend(other.xray_line_ranges.iter().map(|r| r.start + lb..r.end + lb));
        let pb = self.points.len() as u32;
        self.points.extend_from_slice(&other.points);
        self.xray_point_ranges.extend(other.xray_point_ranges.iter().map(|r| r.start + pb..r.end + pb));
    }
}

pub fn assembly_instance_matrix(inst: &AssemblyInstance) -> Mat4 {
    let t = Vec3::new(
        inst.translation_mm[0] as f32,
        inst.translation_mm[1] as f32,
        inst.translation_mm[2] as f32,
    );
    let (rx, ry, rz) = (
        (inst.rotation_deg[0] as f32).to_radians(),
        (inst.rotation_deg[1] as f32).to_radians(),
        (inst.rotation_deg[2] as f32).to_radians(),
    );
    Mat4::from_translation(t) * Mat4::from_euler(glam::EulerRot::XYZ, rx, ry, rz)
}

/// Dynamic overlay: everything except part meshes and B-rep edges (those are drawn
/// instanced by `scene_gpu`). `overlay.parts` and `overlay.assembly_instances` are ignored. Section caps are passed in pre-built (they are
/// cached by the caller and only recomputed when the plane or the scene changes).
pub fn build_dynamic_overlay(
    saved_sketches: &[&SketchData],
    overlay: &SketchOverlayInput<'_>,
    section_caps: Option<&BuiltGpuGeometry>,
) -> BuiltGpuGeometry {
    let mut out = BuiltGpuGeometry::default();
    if let Some(caps) = section_caps {
        out.opaque_verts.extend_from_slice(&caps.opaque_verts);
        out.opaque_indices.extend_from_slice(&caps.opaque_indices);
        out.line_verts.extend_from_slice(&caps.line_verts);
    }
    append_overlay_elements(&mut out, saved_sketches, overlay);
    out
}

fn append_overlay_elements(
    out: &mut BuiltGpuGeometry,
    saved_sketches: &[&SketchData],
    overlay: &SketchOverlayInput<'_>,
) {
    // 2. Translucent live 3D feature preview
    if let Some(pm) = overlay.preview_mesh {
        let preview_col = if overlay.preview_is_cut {
            [0.96, 0.32, 0.28, 0.45]
        } else {
            [0.20, 0.78, 0.95, 0.42]
        };
        let base_idx = out.alpha_verts.len() as u32;
        out.alpha_verts.reserve(pm.positions_mm.len());
        for i in 0..pm.positions_mm.len() {
            let p = pm.positions_mm[i];
            let n = pm.normals.get(i).copied().unwrap_or([0.0, 0.0, 1.0]);
            let fid = pm.vertex_face_ids.get(i).copied().unwrap_or(0);
            out.alpha_verts.push(GpuMeshVertex {
                pos_field: [p[0], p[1], p[2], 0.0],
                normal_face: [n[0], n[1], n[2], f32::from_bits(fid)],
                color: preview_col,
            });
        }
        out.alpha_indices.reserve(pm.indices.len());
        for &idx in &pm.indices {
            out.alpha_indices.push(base_idx + idx);
        }

        let edge_col = if overlay.preview_is_cut {
            [0.96, 0.32, 0.28, 0.95]
        } else {
            [0.20, 0.78, 0.95, 0.95]
        };
        for edge in &pm.edges {
            for pair in edge.points_mm.windows(2) {
                push_line(&mut out.line_verts, pair[0], pair[1], edge.edge_id, edge_col);
            }
        }
    }

    // 3. RGB (+X, +Y, +Z) origin triad
    append_origin_axes(out, overlay.datum_display);

    // 4. Datum planes (Top, Front, Right)
    if overlay.show_datums {
        for kind in DatumKind::PLANES {
            let Some(datum) = kind.plane() else { continue };
            if !datum_visible(overlay.datum_display, kind) {
                continue;
            }
            let is_sel = overlay.selected_datum == Some(datum);
            let is_hov = overlay.hovered_datum == Some(datum);
            append_datum_card(out, datum, datum_plane_bounds(overlay.datum_display, kind), is_sel, is_hov);
        }
    }

    // 5. Custom Construction Planes
    for plane in overlay.custom_planes {
        if !plane.visible {
            continue;
        }
        let is_sel = overlay.selected_custom_plane == Some(plane.id);
        let is_hov = overlay.hovered_custom_plane == Some(plane.id);
        append_custom_plane_card(out, plane, is_sel, is_hov);
    }

    // Section plane outline card
    if let Some(sec_frame) = overlay.section_plane_card {
        append_section_plane_card(out, sec_frame);
    }

    // 6. Committed visible sketches (6 + 7 are x-ray: drawn on top of parts)
    let (xray_line_start, xray_point_start) = (out.line_verts.len() as u32, out.points.len() as u32);
    let mut active_frame = None;
    let active_id = overlay.active_sketch.map(|s| s.id);
    for sk in saved_sketches {
        if Some(sk.id) == active_id || !sk.visible {
            continue;
        }
        append_sketch(out, sk, false, overlay);
    }

    // 7. Active sketch being edited
    if let Some(active) = overlay.active_sketch {
        append_sketch(out, active, true, overlay);
        let frame = active.plane.frame();
        active_frame = Some(frame);

        if overlay.preview_is_construction {
            let dashed_col = [0.48, 0.52, 0.62, 0.85];
            let lift = frame.normal * 0.01;
            for &(a, b) in overlay.preview_segments {
                crate::sketch_render::push_dashed_line(&mut out.line_verts, frame, lift, a, b, 0, dashed_col);
            }
        } else {
            let preview_col = [0.22, 0.72, 1.0, 0.95];
            for &(a, b) in overlay.preview_segments {
                let pa = frame.to_world(a).as_vec3().to_array();
                let pb = frame.to_world(b).as_vec3().to_array();
                push_line(&mut out.line_verts, pa, pb, 0, preview_col);
            }
        }

        let guide_col = [1.0, 0.65, 0.18, 0.75];
        let lift = frame.normal * 0.01;
        for &(a, b) in overlay.inference_lines {
            let pa = (frame.to_world(a) + lift).as_vec3().to_array();
            let pb = (frame.to_world(b) + lift).as_vec3().to_array();
            push_line(&mut out.line_verts, pa, pb, 0, guide_col);
        }

        let ext_col = [0.78, 0.28, 0.96, 0.95];
        for &(a, b) in overlay.external_preview_lines {
            let pa = (frame.to_world(a) + lift).as_vec3().to_array();
            let pb = (frame.to_world(b) + lift).as_vec3().to_array();
            push_line(&mut out.line_verts, pa, pb, 0, ext_col);
        }

        if let Some((c_uv, snapped)) = overlay.cursor_uv
            && snapped {
                let col = [1.0, 0.58, 0.10, 1.0];
                append_uv_dot(&mut out.points, frame, c_uv, crate::sketch_render::POINT_RADIUS_PX, col);
            }
    }
    let (xray_line_end, xray_point_end) = (out.line_verts.len() as u32, out.points.len() as u32);
    if xray_line_end > xray_line_start {
        out.xray_line_ranges.push(xray_line_start..xray_line_end);
    }
    if xray_point_end > xray_point_start {
        out.xray_point_ranges.push(xray_point_start..xray_point_end);
    }
    // The active sketch's axis guides stay depth-tested.
    if let Some(frame) = active_frame {
        append_active_sketch_grid(&mut out.line_verts, frame);
    }

    // 8. 3D Measure tool closest-point segment & delta legs
    if let Some((p0, p1)) = overlay.measure_line_mm {
        append_measure_overlay(&mut out.line_verts, p0, p1);
    }

    // 10. 3D XYZ Triad Gizmo for moving assembly instances
    if let Some((orig, len, hov_axis)) = overlay.gizmo_state {
        append_assembly_gizmo(&mut out.line_verts, orig, len, hov_axis);
    }

    // 11. 3D Vertex markers (hovered & selected)
    for &pt in overlay.selected_vertices_mm {
        out.points.push(point_sprite(pt, VERTEX_MARKER_RADIUS_PX, [1.0, 0.58, 0.10, 1.0]));
    }
    if let Some(hov_pt) = overlay.hovered_vertex_mm {
        out.points.push(point_sprite(hov_pt, VERTEX_MARKER_RADIUS_PX, [0.20, 0.85, 1.0, 1.0]));
    }

    let cam_dist = if overlay.camera_distance_mm > 0.0 {
        overlay.camera_distance_mm
    } else if let Some((_, scale, _)) = overlay.gizmo_state {
        scale * 4.5
    } else {
        180.0
    };
    // Proportional to the camera distance (so constant on screen), never capped from above:
    // connectors keep their screen size however far the view is zoomed out.
    let pt_scale = mate_marker_scale(cam_dist);

    // 12 + 13 are x-ray (drawn after parts, depth compare `Always`): mate references and
    // candidate markers stay visible through solids.
    let (xray_line_start, xray_point_start) = (out.line_verts.len() as u32, out.points.len() as u32);

    // 12. 3D Mate References (explicit and implicit)
    for mc in overlay.mate_references_3d {
        append_mate_reference_puck(out, mc, false, pt_scale);
    }
    for mc in overlay.selected_mate_references {
        append_mate_reference_puck(out, mc, true, pt_scale);
    }
    if let Some(ref hov_mc) = overlay.hovered_mate_reference {
        append_mate_reference_puck(out, hov_mc, true, pt_scale);
    }

    // 13. Candidate mate reference snap markers
    for &pt in &overlay.candidate_mate_points {
        append_candidate_mate_marker(&mut out.line_verts, pt, pt_scale, false);
    }
    for &pt in &overlay.candidate_mate_squares {
        append_candidate_mate_marker(&mut out.line_verts, pt, pt_scale, true);
    }
    let (xray_line_end, xray_point_end) = (out.line_verts.len() as u32, out.points.len() as u32);
    if xray_line_end > xray_line_start {
        out.xray_line_ranges.push(xray_line_start..xray_line_end);
    }
    if xray_point_end > xray_point_start {
        out.xray_point_ranges.push(xray_point_start..xray_point_end);
    }
}

/// World size scale of mate reference pucks / candidate markers (overlay units -> mm) at a
/// camera distance: proportional to the distance with a lower bound only, so the markers
/// keep a constant screen size when zoomed out.
pub fn mate_marker_scale(camera_distance_mm: f32) -> f32 {
    (camera_distance_mm.max(1.0) / 180.0).max(0.015)
}

/// Screen radius (physical px) of the dot drawn at every mate reference origin: a
/// screen-space minimum size, readable at any zoom.
pub const MATE_REFERENCE_DOT_RADIUS_PX: f32 = 4.0;

fn append_measure_overlay(
    lines: &mut Vec<GpuLineVertex>,
    p0: [f32; 3],
    p1: [f32; 3],
) {
    let meas_col = [1.0, 0.35, 0.85, 1.0];
    push_line(lines, p0, p1, 0, meas_col);

    // End crosshairs
    let r_cross = 2.5_f32;
    for pt in [p0, p1] {
        push_line(lines, [pt[0] - r_cross, pt[1], pt[2]], [pt[0] + r_cross, pt[1], pt[2]], 0, meas_col);
        push_line(lines, [pt[0], pt[1] - r_cross, pt[2]], [pt[0], pt[1] + r_cross, pt[2]], 0, meas_col);
        push_line(lines, [pt[0], pt[1], pt[2] - r_cross], [pt[0], pt[1], pt[2] + r_cross], 0, meas_col);
    }

    let dx = (p1[0] - p0[0]).abs();
    let dy = (p1[1] - p0[1]).abs();
    let dz = (p1[2] - p0[2]).abs();
    let non_zero_count = (if dx > 1e-4 { 1 } else { 0 })
        + (if dy > 1e-4 { 1 } else { 0 })
        + (if dz > 1e-4 { 1 } else { 0 });

    if non_zero_count > 1 {
        let c1 = [p1[0], p0[1], p0[2]];
        let c2 = [p1[0], p1[1], p0[2]];
        let red = [0.92, 0.25, 0.25, 0.85];
        let green = [0.25, 0.85, 0.35, 0.85];
        let blue = [0.25, 0.55, 0.95, 0.85];

        if dx > 1e-4 {
            push_dashed_line_3d(lines, Vec3::from_array(p0), Vec3::from_array(c1), 0, red);
        }
        if dy > 1e-4 {
            push_dashed_line_3d(lines, Vec3::from_array(c1), Vec3::from_array(c2), 0, green);
        }
        if dz > 1e-4 {
            push_dashed_line_3d(lines, Vec3::from_array(c2), Vec3::from_array(p1), 0, blue);
        }
    }
}

fn push_dashed_line_3d(
    lines: &mut Vec<GpuLineVertex>,
    a: Vec3,
    b: Vec3,
    id: u32,
    color: [f32; 4],
) {
    let diff = b - a;
    let len = diff.length();
    if len < 1e-4 {
        return;
    }
    let dir = diff / len;
    let dash = 2.5_f32;
    let gap = 1.5_f32;
    let period = dash + gap;
    let mut cur = 0.0_f32;
    while cur < len {
        let seg_end = (cur + dash).min(len);
        let p_start = a + dir * cur;
        let p_end = a + dir * seg_end;
        push_line(lines, p_start.to_array(), p_end.to_array(), id, color);
        cur += period;
    }
}

fn append_candidate_mate_marker(
    lines: &mut Vec<GpuLineVertex>,
    pt: [f32; 3],
    pt_scale: f32,
    is_square: bool,
) {
    let o = Vec3::from_array(pt);
    let r = (0.75 * pt_scale).max(0.15);
    let white_col = [0.96, 0.98, 1.0, 0.95];
    let cyan_col = [0.20, 0.90, 1.0, 0.95];

    if is_square {
        let pts = [
            o + Vec3::new(-r, -r, -r),
            o + Vec3::new( r, -r, -r),
            o + Vec3::new( r,  r, -r),
            o + Vec3::new(-r,  r, -r),
            o + Vec3::new(-r, -r,  r),
            o + Vec3::new( r, -r,  r),
            o + Vec3::new( r,  r,  r),
            o + Vec3::new(-r,  r,  r),
        ];
        let edges = [
            (0, 1), (1, 2), (2, 3), (3, 0),
            (4, 5), (5, 6), (6, 7), (7, 4),
            (0, 4), (1, 5), (2, 6), (3, 7),
        ];
        for (i, j) in edges {
            push_line(lines, pts[i].to_array(), pts[j].to_array(), 0, white_col);
        }
    } else {
        let segs = 12;
        for i in 0..segs {
            let th0 = (i as f32) * std::f32::consts::TAU / (segs as f32);
            let th1 = ((i + 1) as f32) * std::f32::consts::TAU / (segs as f32);
            push_line(lines, (o + Vec3::new(th0.cos() * r, th0.sin() * r, 0.0)).to_array(), (o + Vec3::new(th1.cos() * r, th1.sin() * r, 0.0)).to_array(), 0, white_col);
            push_line(lines, (o + Vec3::new(th0.cos() * r, 0.0, th0.sin() * r)).to_array(), (o + Vec3::new(th1.cos() * r, 0.0, th1.sin() * r)).to_array(), 0, white_col);
            push_line(lines, (o + Vec3::new(0.0, th0.cos() * r, th0.sin() * r)).to_array(), (o + Vec3::new(0.0, th1.cos() * r, th1.sin() * r)).to_array(), 0, white_col);
        }
        let r_inner = r * 0.4;
        push_line(lines, (o - Vec3::X * r_inner).to_array(), (o + Vec3::X * r_inner).to_array(), 0, cyan_col);
        push_line(lines, (o - Vec3::Y * r_inner).to_array(), (o + Vec3::Y * r_inner).to_array(), 0, cyan_col);
    }
}

fn append_assembly_gizmo(
    lines: &mut Vec<GpuLineVertex>,
    orig: [f32; 3],
    len: f32,
    hov_axis: Option<u8>,
) {
    let o = Vec3::from_array(orig);
    let is_pivot_hov = hov_axis == Some(6);
    let r_oct = if is_pivot_hov {
        (len * 0.08).max(1.5)
    } else {
        (len * 0.05).max(1.0)
    };
    // Center octahedron (highlighted in bright yellow/cyan when axis 6 is hovered)
    let oct_col = if is_pivot_hov {
        [1.0, 0.92, 0.20, 1.0]
    } else {
        [0.90, 0.90, 0.92, 1.0]
    };
    let pts = [
        o + Vec3::X * r_oct,
        o - Vec3::X * r_oct,
        o + Vec3::Y * r_oct,
        o - Vec3::Y * r_oct,
        o + Vec3::Z * r_oct,
        o - Vec3::Z * r_oct,
    ];
    for z_pt in [pts[4], pts[5]] {
        for eq_pt in [pts[0], pts[2], pts[1], pts[3]] {
            push_line(lines, z_pt.to_array(), eq_pt.to_array(), 0, oct_col);
        }
    }
    let eq = [pts[0], pts[2], pts[1], pts[3]];
    for i in 0..4 {
        push_line(lines, eq[i].to_array(), eq[(i + 1) % 4].to_array(), 0, oct_col);
    }

    // 3 axes: +X (Red), +Y (Green), +Z (Blue)
    let axes = [
        (0u8, Vec3::X, Vec3::Y, Vec3::Z, [0.95, 0.22, 0.22, 1.0]),
        (1u8, Vec3::Y, Vec3::Z, Vec3::X, [0.22, 0.85, 0.35, 1.0]),
        (2u8, Vec3::Z, Vec3::X, Vec3::Y, [0.25, 0.55, 0.98, 1.0]),
    ];

    let cone_len = (len * 0.22).max(3.0);
    let cone_r = (len * 0.06).max(1.0);

    for (idx, dir, perp1, perp2, base_col) in axes {
        let is_hov = hov_axis == Some(idx);
        let col = if is_hov {
            [1.0, 0.92, 0.20, 1.0] // Brightened to yellow when hovered
        } else {
            base_col
        };

        let tip = o + dir * len;
        let base = o + dir * (len - cone_len);

        // Main shaft
        push_line(lines, o.to_array(), base.to_array(), 0, col);

        // 4 fins on the cone
        let f0 = base + perp1 * cone_r;
        let f1 = base + perp2 * cone_r;
        let f2 = base - perp1 * cone_r;
        let f3 = base - perp2 * cone_r;

        // Lines to tip
        push_line(lines, f0.to_array(), tip.to_array(), 0, col);
        push_line(lines, f1.to_array(), tip.to_array(), 0, col);
        push_line(lines, f2.to_array(), tip.to_array(), 0, col);
        push_line(lines, f3.to_array(), tip.to_array(), 0, col);

        // Base ring
        push_line(lines, f0.to_array(), f1.to_array(), 0, col);
        push_line(lines, f1.to_array(), f2.to_array(), 0, col);
        push_line(lines, f2.to_array(), f3.to_array(), 0, col);
        push_line(lines, f3.to_array(), f0.to_array(), 0, col);

        // Spokes from base center to fins
        push_line(lines, base.to_array(), f0.to_array(), 0, col);
        push_line(lines, base.to_array(), f1.to_array(), 0, col);
        push_line(lines, base.to_array(), f2.to_array(), 0, col);
        push_line(lines, base.to_array(), f3.to_array(), 0, col);
    }

    // 3 quarter-circle rotation arcs at radius r = scale * 0.68 (16 segments each):
    // axis = 3 (Rotate around X, in YZ plane from +Y to +Z)
    // axis = 4 (Rotate around Y, in XZ plane from +X to +Z)
    // axis = 5 (Rotate around Z, in XY plane from +X to +Y)
    let r_arc = len * 0.68;
    let arc_segs = 16;
    let rot_axes = [
        (3u8, [0.95, 0.25, 0.25, 1.0], 0), // Rotate around X (Red, brighter yellow if hovered)
        (4u8, [0.25, 0.90, 0.35, 1.0], 1), // Rotate around Y (Green, brighter yellow if hovered)
        (5u8, [0.25, 0.55, 0.98, 1.0], 2), // Rotate around Z (Blue, brighter yellow if hovered)
    ];
    for (axis_idx, base_col, plane_type) in rot_axes {
        let is_hov = hov_axis == Some(axis_idx);
        let col = if is_hov {
            [1.0, 0.9, 0.2, 1.0]
        } else {
            base_col
        };
        for i in 0..arc_segs {
            let th0 = (i as f32) * std::f32::consts::FRAC_PI_2 / (arc_segs as f32);
            let th1 = ((i + 1) as f32) * std::f32::consts::FRAC_PI_2 / (arc_segs as f32);
            let (p0, p1) = match plane_type {
                0 => (
                    o + Vec3::new(0.0, r_arc * th0.cos(), r_arc * th0.sin()),
                    o + Vec3::new(0.0, r_arc * th1.cos(), r_arc * th1.sin()),
                ),
                1 => (
                    o + Vec3::new(r_arc * th0.cos(), 0.0, r_arc * th0.sin()),
                    o + Vec3::new(r_arc * th1.cos(), 0.0, r_arc * th1.sin()),
                ),
                _ => (
                    o + Vec3::new(r_arc * th0.cos(), r_arc * th0.sin(), 0.0),
                    o + Vec3::new(r_arc * th1.cos(), r_arc * th1.sin(), 0.0),
                ),
            };
            push_line(lines, p0.to_array(), p1.to_array(), 0, col);
        }
    }
}

/// Radius of a hovered / selected B-rep vertex marker (physical px).
pub const VERTEX_MARKER_RADIUS_PX: f32 = 5.0;

/// A filled screen-space dot with a dark outline (constant pixel size at any zoom).
pub fn point_sprite(pt: [f32; 3], radius_px: f32, fill: [f32; 4]) -> GpuPointSprite {
    GpuPointSprite {
        pos_radius: [pt[0], pt[1], pt[2], radius_px],
        fill,
        outline: [0.06, 0.07, 0.09, 1.25],
    }
}

fn append_mate_reference_puck(
    out: &mut BuiltGpuGeometry,
    frame: &MateFrame,
    is_hovered: bool,
    pt_scale: f32,
) {
    let lines = &mut out.line_verts;
    let o = Vec3::new(
        frame.origin_local_mm[0] as f32,
        frame.origin_local_mm[1] as f32,
        frame.origin_local_mm[2] as f32,
    );
    let mut z = Vec3::new(
        frame.z_axis_local[0] as f32,
        frame.z_axis_local[1] as f32,
        frame.z_axis_local[2] as f32,
    )
    .normalize_or_zero();
    if z.length_squared() < 1e-6 {
        z = Vec3::Z;
    }

    let mut x = Vec3::new(
        frame.x_axis_local[0] as f32,
        frame.x_axis_local[1] as f32,
        frame.x_axis_local[2] as f32,
    )
    .normalize_or_zero();
    if x.length_squared() < 1e-6 || x.dot(z).abs() > 0.99 {
        x = if z.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
    }
    x = (x - z * z.dot(x)).normalize_or_zero();
    let y = z.cross(x).normalize_or_zero();

    let circle_col = if is_hovered {
        [1.0, 0.72, 0.15, 1.0]
    } else {
        [0.85, 0.88, 0.92, 0.95]
    };

    let r_puck = ((if is_hovered { 4.0 } else { 3.5 }) * pt_scale).max(0.8);
    let segs = 16;
    for i in 0..segs {
        let th0 = (i as f32) * std::f32::consts::TAU / (segs as f32);
        let th1 = ((i + 1) as f32) * std::f32::consts::TAU / (segs as f32);
        let p0 = o + (x * th0.cos() + y * th0.sin()) * r_puck;
        let p1 = o + (x * th1.cos() + y * th1.sin()) * r_puck;
        push_line(lines, p0.to_array(), p1.to_array(), 0, circle_col);
    }

    // Short RGB local axes ticks (scaled by pt_scale)
    let axis_len = (6.0 * pt_scale).max(1.2);
    push_line(lines, o.to_array(), (o + x * axis_len).to_array(), 0, [0.95, 0.22, 0.22, 1.0]);
    push_line(lines, o.to_array(), (o + y * axis_len).to_array(), 0, [0.22, 0.85, 0.35, 1.0]);
    push_line(lines, o.to_array(), (o + z * axis_len).to_array(), 0, [0.25, 0.55, 0.98, 1.0]);

    // Constant-pixel centre dot: readable however small the puck gets on screen.
    out.points.push(point_sprite(o.to_array(), MATE_REFERENCE_DOT_RADIUS_PX, circle_col));
}

pub(crate) fn append_section_cap_for_triangles(
    world_positions: &[[f64; 3]],
    indices: &[u32],
    base_color: [f32; 4],
    sec_frame: &PlaneFrame3,
    mesh_vertices: &mut Vec<GpuMeshVertex>,
    mesh_indices: &mut Vec<u32>,
    line_vertices: &mut Vec<GpuLineVertex>,
) {
    if world_positions.is_empty() || indices.len() < 3 {
        return;
    }

    let cut_line_col = [0.98, 0.68, 0.18, 1.0];
    let mut segments_2d: Vec<(DVec2, DVec2)> = Vec::new();

    // Slicing each triangle
    for chunk in indices.as_chunks::<3>().0 {
        let i0 = chunk[0] as usize;
        let i1 = chunk[1] as usize;
        let i2 = chunk[2] as usize;
        if i0 >= world_positions.len() || i1 >= world_positions.len() || i2 >= world_positions.len() {
            continue;
        }

        let p0 = DVec3::from_array(world_positions[i0]);
        let p1 = DVec3::from_array(world_positions[i1]);
        let p2 = DVec3::from_array(world_positions[i2]);

        let d0 = (p0 - sec_frame.origin).dot(sec_frame.normal);
        let d1 = (p1 - sec_frame.origin).dot(sec_frame.normal);
        let d2 = (p2 - sec_frame.origin).dot(sec_frame.normal);

        // Skip triangles that do not straddle the plane
        if (d0 > 1e-6 && d1 > 1e-6 && d2 > 1e-6) || (d0 < -1e-6 && d1 < -1e-6 && d2 < -1e-6) {
            continue;
        }
        if d0.abs() < 1e-6 && d1.abs() < 1e-6 && d2.abs() < 1e-6 {
            continue;
        }

        let mut pts = Vec::with_capacity(3);
        let edges = [(p0, p1, d0, d1), (p1, p2, d1, d2), (p2, p0, d2, d0)];
        for (a, b, da, db) in edges {
            if (da > 0.0 && db <= 0.0) || (da <= 0.0 && db > 0.0) {
                let denom = da - db;
                if denom.abs() > 1e-12 {
                    let t = (da / denom).clamp(0.0, 1.0);
                    pts.push(a + (b - a) * t);
                }
            }
        }

        if pts.len() == 2 && (pts[0] - pts[1]).length_squared() > 1e-8 {
            let mut q0 = pts[0];
            let mut q1 = pts[1];
            let tri_n = (p1 - p0).cross(p2 - p0);
            let edge_dir = q1 - q0;
            if tri_n.dot(edge_dir.cross(sec_frame.normal)) < 0.0 {
                std::mem::swap(&mut q0, &mut q1);
            }

            // Crisp cut contour line on the section plane
            push_line(
                line_vertices,
                q0.as_vec3().to_array(),
                q1.as_vec3().to_array(),
                0,
                cut_line_col,
            );

            // Project to 2D
            let diff0 = q0 - sec_frame.origin;
            let diff1 = q1 - sec_frame.origin;
            let uv0 = DVec2::new(diff0.dot(sec_frame.u_axis), diff0.dot(sec_frame.v_axis));
            let uv1 = DVec2::new(diff1.dot(sec_frame.u_axis), diff1.dot(sec_frame.v_axis));
            segments_2d.push((uv0, uv1));
        }
    }

    if segments_2d.is_empty() {
        return;
    }

    // Stitch 2D segments into closed loops with quantized grid snapping (tol = 0.02 mm)
    let tol = 0.02;
    let grid_key = |pt: DVec2| -> (i64, i64) {
        ((pt.x / tol).round() as i64, (pt.y / tol).round() as i64)
    };

    let mut outgoing: std::collections::HashMap<(i64, i64), Vec<usize>> = std::collections::HashMap::new();
    for (idx, &(p0, _)) in segments_2d.iter().enumerate() {
        outgoing.entry(grid_key(p0)).or_default().push(idx);
    }

    let mut visited = vec![false; segments_2d.len()];
    let mut closed_loops: Vec<Vec<DVec2>> = Vec::new();

    for start_idx in 0..segments_2d.len() {
        if visited[start_idx] {
            continue;
        }
        visited[start_idx] = true;
        let mut loop_pts = vec![segments_2d[start_idx].0, segments_2d[start_idx].1];
        let start_key = grid_key(loop_pts[0]);
        let mut cur_pt = loop_pts[loop_pts.len() - 1];

        loop {
            let cur_key = grid_key(cur_pt);
            if cur_key == start_key && loop_pts.len() > 2 {
                loop_pts.pop();
                closed_loops.push(loop_pts);
                break;
            }

            let mut next_seg_idx = None;
            if let Some(cands) = outgoing.get(&cur_key) {
                for &cand in cands {
                    if !visited[cand] {
                        next_seg_idx = Some(cand);
                        break;
                    }
                }
            }
            if next_seg_idx.is_none() {
                'nbr: for dx in -1..=1 {
                    for dy in -1..=1 {
                        if dx == 0 && dy == 0 {
                            continue;
                        }
                        let neighbor_key = (cur_key.0 + dx, cur_key.1 + dy);
                        if let Some(cands) = outgoing.get(&neighbor_key) {
                            for &cand in cands {
                                if !visited[cand] {
                                    next_seg_idx = Some(cand);
                                    break 'nbr;
                                }
                            }
                        }
                    }
                }
            }

            if let Some(nxt) = next_seg_idx {
                visited[nxt] = true;
                cur_pt = segments_2d[nxt].1;
                loop_pts.push(cur_pt);
                if loop_pts.len() > 4000 {
                    break;
                }
            } else {
                if (cur_pt - loop_pts[0]).length() < tol * 2.5 && loop_pts.len() > 3 {
                    loop_pts.pop();
                    closed_loops.push(loop_pts);
                }
                break;
            }
        }
    }

    // Simplify loops (skip vertices closer than 0.35 mm unless turning angle > 8 deg)
    let min_dist = 0.35;
    let max_angle = 8.0_f64.to_radians();
    let mut simplified_loops = Vec::with_capacity(closed_loops.len());
    for lp in closed_loops {
        if lp.len() < 3 {
            continue;
        }
        let mut simp = Vec::with_capacity(lp.len());
        simp.push(lp[0]);
        for i in 1..lp.len() {
            let prev = *simp.last().unwrap();
            let cur = lp[i];
            let next = lp[(i + 1) % lp.len()];
            let d = (cur - prev).length();
            if d < min_dist {
                let v1 = (cur - prev).normalize_or_zero();
                let v2 = (next - cur).normalize_or_zero();
                let angle = (v1.dot(v2)).clamp(-1.0, 1.0).acos();
                if angle < max_angle {
                    continue;
                }
            }
            simp.push(cur);
        }
        if simp.len() >= 3 {
            simplified_loops.push(simp);
        }
    }

    // Separate into outers (signed area > 0) and holes (signed area < 0)
    let mut outers = Vec::new();
    let mut holes = Vec::new();
    for lp in simplified_loops {
        let mut area = 0.0;
        let n = lp.len();
        for i in 0..n {
            let j = (i + 1) % n;
            area += lp[i].x * lp[j].y - lp[j].x * lp[i].y;
        }
        if area > 1e-4 {
            outers.push(lp);
        } else if area < -1e-4 {
            holes.push(lp);
        }
    }

    let triangulatable_loops = if holes.is_empty() {
        outers
    } else {
        bridge_holes(outers, holes)
    };

    let cap_color = [
        base_color[0] * 0.88 + 0.08,
        base_color[1] * 0.85 + 0.06,
        base_color[2] * 0.82 + 0.04,
        1.0,
    ];
    let n_world = sec_frame.normal.as_vec3().to_array();
    let shift = sec_frame.normal * 0.002;

    for loop_pts in triangulatable_loops {
        let tris = triangulate_polygon_earclip(&loop_pts);
        for tri in tris {
            let base_idx = mesh_vertices.len() as u32;
            for uv in tri {
                let p_world = sec_frame.to_world(uv) - shift;
                mesh_vertices.push(GpuMeshVertex {
                    pos_field: [p_world.x as f32, p_world.y as f32, p_world.z as f32, 0.0],
                    normal_face: [n_world[0], n_world[1], n_world[2], f32::from_bits(899_999)],
                    color: cap_color,
                });
            }
            mesh_indices.extend_from_slice(&[base_idx, base_idx + 1, base_idx + 2]);
        }
    }
}

fn bridge_holes(mut outers: Vec<Vec<DVec2>>, holes: Vec<Vec<DVec2>>) -> Vec<Vec<DVec2>> {
    if outers.is_empty() {
        return holes
            .into_iter()
            .map(|mut h| {
                h.reverse();
                h
            })
            .collect();
    }
    for hole in holes {
        if hole.len() < 3 {
            continue;
        }
        let mut best_outer_idx = 0;
        let mut best_dist_sq = f64::INFINITY;
        let mut best_outer_v = 0;
        let mut best_hole_v = 0;

        for (oi, outer) in outers.iter().enumerate() {
            for (ovi, &op) in outer.iter().enumerate() {
                for (hvi, &hp) in hole.iter().enumerate() {
                    let d_sq = (op - hp).length_squared();
                    if d_sq < best_dist_sq {
                        best_dist_sq = d_sq;
                        best_outer_idx = oi;
                        best_outer_v = ovi;
                        best_hole_v = hvi;
                    }
                }
            }
        }

        let outer = &outers[best_outer_idx];
        let mut merged = Vec::with_capacity(outer.len() + hole.len() + 2);
        merged.extend_from_slice(&outer[..=best_outer_v]);
        for k in 0..hole.len() {
            let h_idx = (best_hole_v + k) % hole.len();
            merged.push(hole[h_idx]);
        }
        merged.push(hole[best_hole_v]);
        merged.extend_from_slice(&outer[best_outer_v..]);
        outers[best_outer_idx] = merged;
    }
    outers
}

fn triangulate_polygon_earclip(pts: &[DVec2]) -> Vec<[DVec2; 3]> {
    let tris = inventia_math::triangulate_ccw_polygon(pts);
    if !tris.is_empty() {
        return tris;
    }
    let mut fallback = Vec::new();
    if pts.len() >= 3 {
        for i in 1..pts.len() - 1 {
            fallback.push([pts[0], pts[i], pts[i + 1]]);
        }
    }
    fallback
}

pub(crate) fn brighten_color(c: [f32; 4]) -> [f32; 4] {
    [
        (c[0] * 1.25 + 0.08).min(1.0),
        (c[1] * 1.25 + 0.08).min(1.0),
        (c[2] * 1.25 + 0.08).min(1.0),
        c[3],
    ]
}

/// Corners (`[min-u min-v, max-u min-v, max-u max-v, min-u max-v]`, plane-local) of a plane
/// card with bounds `[u_min, v_min, u_max, v_max]` (mm).
pub fn plane_card_corners_uv(bounds_mm: [f64; 4]) -> [DVec2; 4] {
    let [u0, v0, u1, v1] = bounds_mm;
    [DVec2::new(u0, v0), DVec2::new(u1, v0), DVec2::new(u1, v1), DVec2::new(u0, v1)]
}

fn append_datum_card(
    out: &mut BuiltGpuGeometry,
    datum: DatumPlane,
    bounds_mm: [f64; 4],
    selected: bool,
    hovered: bool,
) {
    let frame = PlaneFrame3::from_datum(datum);
    let corners_w: [[f32; 3]; 4] = plane_card_corners_uv(bounds_mm).map(|uv| frame.to_world(uv).as_vec3().to_array());

    let fill_alpha = if selected { 0.14 } else if hovered { 0.09 } else { 0.035 };
    let border_col = if selected {
        [0.98, 0.64, 0.15, 0.95]
    } else if hovered {
        [0.35, 0.68, 1.0, 0.85]
    } else {
        [0.45, 0.56, 0.68, 0.42]
    };
    let fill_col = [border_col[0], border_col[1], border_col[2], fill_alpha];

    let base = out.alpha_verts.len() as u32;
    let n = frame.normal.as_vec3().to_array();
    for c in corners_w {
        out.alpha_verts.push(GpuMeshVertex {
            pos_field: [c[0], c[1], c[2], 0.0],
            normal_face: [n[0], n[1], n[2], 0.0],
            color: fill_col,
        });
    }
    out.alpha_indices
        .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);

    for i in 0..4 {
        push_line(&mut out.line_verts, corners_w[i], corners_w[(i + 1) % 4], 0, border_col);
    }
}

fn append_custom_plane_card(
    out: &mut BuiltGpuGeometry,
    plane: &PlaneData,
    selected: bool,
    hovered: bool,
) {
    let frame = plane.frame;
    let corners_w: [[f32; 3]; 4] =
        plane_card_corners_uv(plane.display_bounds()).map(|uv| frame.to_world(uv).as_vec3().to_array());


    let fill_alpha = if selected { 0.16 } else if hovered { 0.10 } else { 0.045 };
    let border_col = if selected {
        [0.98, 0.64, 0.15, 0.95]
    } else if hovered {
        [0.20, 0.82, 0.88, 0.90]
    } else {
        [0.15, 0.65, 0.72, 0.55]
    };
    let fill_col = [border_col[0], border_col[1], border_col[2], fill_alpha];

    let base = out.alpha_verts.len() as u32;
    let n = frame.normal.as_vec3().to_array();
    for c in corners_w {
        out.alpha_verts.push(GpuMeshVertex {
            pos_field: [c[0], c[1], c[2], 0.0],
            normal_face: [n[0], n[1], n[2], 0.0],
            color: fill_col,
        });
    }
    out.alpha_indices
        .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);

    for i in 0..4 {
        push_line(&mut out.line_verts, corners_w[i], corners_w[(i + 1) % 4], 0, border_col);
    }
}

fn append_section_plane_card(out: &mut BuiltGpuGeometry, frame: PlaneFrame3) {
    let e = DATUM_EXTENT_MM * 1.35;
    let corners_uv = [DVec2::new(-e, -e), DVec2::new(e, -e), DVec2::new(e, e), DVec2::new(-e, e)];
    let corners_w: [[f32; 3]; 4] = corners_uv.map(|uv| frame.to_world(uv).as_vec3().to_array());
    let fill_col = [0.92, 0.42, 0.32, 0.08];
    let border_col = [0.92, 0.42, 0.32, 0.85];

    let base = out.alpha_verts.len() as u32;
    let n = frame.normal.as_vec3().to_array();
    for c in corners_w {
        out.alpha_verts.push(GpuMeshVertex {
            pos_field: [c[0], c[1], c[2], 0.0],
            normal_face: [n[0], n[1], n[2], 0.0],
            color: fill_col,
        });
    }
    out.alpha_indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    for i in 0..4 {
        push_line(&mut out.line_verts, corners_w[i], corners_w[(i + 1) % 4], 0, border_col);
    }

    // Prominent 3D interactive bi-directional Offset Arrow along frame.normal
    let arrow_col = [0.20, 0.85, 1.0, 1.0];
    let orig = frame.origin;
    let norm = frame.normal;
    let u_ax = frame.u_axis;
    let v_ax = frame.v_axis;

    let tip = orig + norm * 28.0;
    let cone_base = orig + norm * 21.0;

    // Center shaft
    push_line(&mut out.line_verts, orig.as_vec3().to_array(), tip.as_vec3().to_array(), 0, arrow_col);

    // 4 parallel offset lines at 0.4 mm radius to create a thick shaft
    let r_shaft = 0.4;
    for &off in &[u_ax * r_shaft, -u_ax * r_shaft, v_ax * r_shaft, -v_ax * r_shaft] {
        push_line(
            &mut out.line_verts,
            (orig + off).as_vec3().to_array(),
            (tip + off).as_vec3().to_array(),
            0,
            arrow_col,
        );
    }

    // 3D arrowhead cone at tip (base at orig + norm * 21.0, radius 2.8 mm, 8 base segments + 8 ribs)
    let cone_r = 2.8;
    let segs = 8;
    let mut base_pts = Vec::with_capacity(segs);
    for i in 0..segs {
        let th = (i as f64) * std::f64::consts::TAU / (segs as f64);
        let pt = cone_base + (u_ax * th.cos() + v_ax * th.sin()) * cone_r;
        base_pts.push(pt);
    }
    for i in 0..segs {
        let p0 = base_pts[i];
        let p1 = base_pts[(i + 1) % segs];
        push_line(&mut out.line_verts, p0.as_vec3().to_array(), p1.as_vec3().to_array(), 0, arrow_col);
        push_line(&mut out.line_verts, p0.as_vec3().to_array(), tip.as_vec3().to_array(), 0, arrow_col);
    }

    // Reverse mini-arrowhead at orig - norm * 6.0
    let rev_tip = orig - norm * 6.0;
    let rev_base = orig - norm * 2.0;
    let rev_r = 1.6;
    let rev_segs = 6;
    let mut rev_base_pts = Vec::with_capacity(rev_segs);
    for i in 0..rev_segs {
        let th = (i as f64) * std::f64::consts::TAU / (rev_segs as f64);
        let pt = rev_base + (u_ax * th.cos() + v_ax * th.sin()) * rev_r;
        rev_base_pts.push(pt);
    }
    for i in 0..rev_segs {
        let p0 = rev_base_pts[i];
        let p1 = rev_base_pts[(i + 1) % rev_segs];
        push_line(&mut out.line_verts, p0.as_vec3().to_array(), p1.as_vec3().to_array(), 0, arrow_col);
        push_line(&mut out.line_verts, p0.as_vec3().to_array(), rev_tip.as_vec3().to_array(), 0, arrow_col);
    }
    push_line(&mut out.line_verts, orig.as_vec3().to_array(), rev_tip.as_vec3().to_array(), 0, arrow_col);
}

/// Origin triad and point. There is no ground grid: nothing but the (hideable) origin datums
/// is drawn at the world origin.
fn append_origin_axes(out: &mut BuiltGpuGeometry, datums: &[DatumDisplay]) {
    let lines = &mut out.line_verts;
    // +X (Red), +Y (Green), +Z (Blue — Up!): each a hideable / renamable origin datum.
    let axes = [
        (DatumKind::AxisX, [30.0, 0.0, 0.0], [0.90, 0.22, 0.22, 0.90]),
        (DatumKind::AxisY, [0.0, 30.0, 0.0], [0.20, 0.78, 0.32, 0.90]),
        (DatumKind::AxisZ, [0.0, 0.0, 30.0], [0.24, 0.52, 0.96, 0.95]),
    ];
    for (kind, tip, col) in axes {
        if datum_visible(datums, kind) {
            push_line(lines, [0.0, 0.0, 0.0], tip, 0, col);
        }
    }
    if datum_visible(datums, DatumKind::Origin) {
        out.points.push(point_sprite([0.0, 0.0, 0.0], 3.5, [0.82, 0.84, 0.88, 1.0]));
    }
}

#[inline]
pub(crate) fn push_line(lines: &mut Vec<GpuLineVertex>, a: [f32; 3], b: [f32; 3], id: u32, color: [f32; 4]) {
    let id_bits = f32::from_bits(id);
    lines.push(GpuLineVertex {
        pos_id: [a[0], a[1], a[2], id_bits],
        color,
    });
    lines.push(GpuLineVertex {
        pos_id: [b[0], b[1], b[2], id_bits],
        color,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cursor_snap_indicator_filtering() {
        let sk = SketchData::new(1, "SnapTest".to_string(), inventia_protocol::SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
        // 1. snapped = false -> should NOT render cursor circle
        let overlay_unsnapped = SketchOverlayInput {
            active_sketch: Some(&sk),
            cursor_uv: Some((inventia_math::DVec2::new(10.0, 10.0), false)),
            ..Default::default()
        };
        let geom_unsnapped = build_dynamic_overlay(&[], &overlay_unsnapped, None);
        let snap_dot_lines: Vec<_> = geom_unsnapped
            .points
            .iter()
            .filter(|v| (v.fill[0] - 1.0).abs() < 1e-2 && (v.fill[1] - 0.58).abs() < 1e-2)
            .collect();
        assert!(snap_dot_lines.is_empty(), "Unsnapped cursor must NOT render a snap circle");

        // 2. snapped = true -> MUST render snap circle
        let overlay_snapped = SketchOverlayInput {
            active_sketch: Some(&sk),
            cursor_uv: Some((inventia_math::DVec2::new(10.0, 10.0), true)),
            ..Default::default()
        };
        let geom_snapped = build_dynamic_overlay(&[], &overlay_snapped, None);
        let snap_dot_lines_2: Vec<_> = geom_snapped
            .points
            .iter()
            .filter(|v| (v.fill[0] - 1.0).abs() < 1e-2 && (v.fill[1] - 0.58).abs() < 1e-2)
            .collect();
        assert_eq!(snap_dot_lines_2.len(), 1);
        assert_eq!(snap_dot_lines_2[0].pos_radius[3], crate::sketch_render::POINT_RADIUS_PX, "constant pixel radius");
        assert!(!snap_dot_lines_2.is_empty(), "Snapped cursor MUST render the snap dot indicator");
    }

    /// No ground grid in Part Studios or assemblies; with the origin datums hidden the
    /// empty overlay draws no lines at all.
    #[test]
    fn test_no_ground_grid() {
        let mut t = Vec::new();
        for k in [DatumKind::Origin, DatumKind::AxisX, DatumKind::AxisY, DatumKind::AxisZ, DatumKind::Top, DatumKind::Front, DatumKind::Right] {
            inventia_protocol::datum::apply_datum_display(&mut t, k, None, Some(false), None);
        }
        let overlay = SketchOverlayInput { show_datums: false, datum_display: &t, ..Default::default() };
        let geom = build_dynamic_overlay(&[], &overlay, None);
        assert_eq!(geom.line_verts.len(), 0, "no ground grid lines: {}", geom.line_verts.len());

        // Default view: only the 3 origin axes (2 vertices each), nothing in the ground plane.
        let geom = build_dynamic_overlay(&[], &SketchOverlayInput::default(), None);
        assert_eq!(geom.line_verts.len(), 6);
    }
}
