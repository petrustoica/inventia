use std::collections::HashMap;

use inventia_math::{DVec2, DVec3, MateFrame, PlaneFrame3};
use inventia_protocol::{
    BooleanData, BooleanOp, ChamferData, EdgeRef, ExtrudeData, ExtrudeMode, FaceSurfaceKind, FeatureId,
    CustomScriptData, FilletData, MateReferenceDef, MirrorData, PartBody, PartId, RegionRef, RevolveAxis,
    RevolveData, SketchData, SketchPlaneRef, SweepData,
};

use crate::KernelError;
use crate::memo::PartIds;
use crate::occt_ffi::{OcctShape, ProfileNaming};
use crate::sketch_loops::{build_exact_wire_for_regions, profile_segment_tags};

/// Part id, name, colour, shape.
pub type Body = (PartId, String, [f32; 4], OcctShape);

pub const PART_COLORS: [[f32; 4]; 4] = [
    [0.72, 0.78, 0.86, 1.0], // Steel Blue
    [0.85, 0.68, 0.55, 1.0], // Warm Copper
    [0.62, 0.80, 0.74, 1.0], // Sage Teal
    [0.84, 0.79, 0.58, 1.0], // Slate Gold
];

/// Face id of a tessellated face once its part has the id `part_id`.
pub fn stamped_face_id(face_id: u32, part_id: PartId) -> u32 {
    part_id * 10_000 + face_id % 10_000
}

pub fn stamp_part_id_on_mesh(mesh: &mut inventia_protocol::BRepSceneMesh, part_id: PartId) {
    let base = part_id * 10_000;
    for face in &mut mesh.faces {
        let local = if face.face_id >= 10_000 { face.face_id % 10_000 } else { face.face_id };
        face.face_id = base + local;
    }
    for fid in &mut mesh.vertex_face_ids {
        if *fid != 0 {
            let local = if *fid >= 10_000 { *fid % 10_000 } else { *fid };
            *fid = base + local;
        }
    }
    // `local_edge_index` is the stable local edge id from tessellation; stamping only adds
    // the part base, so it is idempotent.
    for edge in &mut mesh.edges {
        edge.edge_id = base + edge.local_edge_index;
        edge.part_id = part_id;
    }
}

pub fn generate_deterministic_mate_references(part: &mut PartBody) {
    let existing_connectors = std::mem::take(&mut part.mate_references);

    let make_ortho_x = |z: DVec3| -> DVec3 {
        let mut x = if z.x.abs() < 0.9 { DVec3::X } else { DVec3::Y };
        x = (x - z * z.dot(x)).normalize_or_zero();
        if x.length_squared() < 1e-12 { DVec3::X } else { x }
    };

    let mut planar_connectors: Vec<MateReferenceDef> = Vec::new();
    let mut cyl_connectors: Vec<MateReferenceDef> = Vec::new();

    let mut cyl_idx = 0usize;
    let mut planar_idx = 0usize;

    for f in &part.mesh.faces {
        match f.kind {
            FaceSurfaceKind::Plane { origin, normal } => {
                let face_n = normal.normalize_or_zero();
                let face_n = if face_n.length_squared() < 1e-12 { DVec3::Z } else { face_n };

                let mut sum_p = DVec3::ZERO;
                let mut count = 0usize;
                for (v_idx, &fid) in part.mesh.vertex_face_ids.iter().enumerate() {
                    if fid == f.face_id && v_idx < part.mesh.positions_mm.len() {
                        sum_p += DVec3::new(
                            part.mesh.positions_mm[v_idx][0] as f64,
                            part.mesh.positions_mm[v_idx][1] as f64,
                            part.mesh.positions_mm[v_idx][2] as f64,
                        );
                        count += 1;
                    }
                }
                let centroid = if count > 0 { sum_p / (count as f64) } else { origin };
                let x_axis = make_ortho_x(face_n);
                let id = (part.part_id as u64) * 1_000_000 + 500_000 + (planar_idx as u64);
                let name = format!("{} Planar Face {}", part.name, planar_idx + 1);

                planar_connectors.push(MateReferenceDef::new(
                    id,
                    name,
                    part.part_id,
                    MateFrame {
                        origin_local_mm: centroid.to_array(),
                        z_axis_local: face_n.to_array(),
                        x_axis_local: x_axis.to_array(),
                    },
                ));
                planar_idx += 1;
            }
            FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm: _ } => {
                let mut axis_z = axis_dir.normalize_or_zero();
                if axis_z.length_squared() < 1e-12 {
                    axis_z = DVec3::Z;
                }

                let mut t_min = f64::INFINITY;
                let mut t_max = f64::NEG_INFINITY;
                for (v_idx, &fid) in part.mesh.vertex_face_ids.iter().enumerate() {
                    if fid == f.face_id && v_idx < part.mesh.positions_mm.len() {
                        let p = DVec3::new(
                            part.mesh.positions_mm[v_idx][0] as f64,
                            part.mesh.positions_mm[v_idx][1] as f64,
                            part.mesh.positions_mm[v_idx][2] as f64,
                        );
                        let t = (p - axis_origin).dot(axis_z);
                        t_min = t_min.min(t);
                        t_max = t_max.max(t);
                    }
                }

                if t_min.is_infinite() || t_max.is_infinite() || t_max <= t_min + 1e-4 {
                    if let Some(bounds) = part.mesh.bounds {
                        let b_min = bounds.min.as_dvec3();
                        let b_max = bounds.max.as_dvec3();
                        let t0 = (b_min - axis_origin).dot(axis_z);
                        let t1 = (b_max - axis_origin).dot(axis_z);
                        t_min = t0.min(t1);
                        t_max = t0.max(t1);
                    } else {
                        t_min = -10.0;
                        t_max = 10.0;
                    }
                }

                let base_id = (part.part_id as u64) * 1_000_000 + (cyl_idx as u64) * 10;

                // 0: Bottom end (t = 0.0), z pointing outward (-axis_z)
                let p_bot = axis_origin + axis_z * t_min;
                let z_bot = -axis_z;
                let x_bot = make_ortho_x(z_bot);
                cyl_connectors.push(MateReferenceDef::new(
                    base_id,
                    format!("{} Cylinder {} Bottom", part.name, cyl_idx + 1),
                    part.part_id,
                    MateFrame {
                        origin_local_mm: p_bot.to_array(),
                        z_axis_local: z_bot.to_array(),
                        x_axis_local: x_bot.to_array(),
                    },
                ));

                // 1: Midpoint (t = 0.5), z pointing along axis_z
                let t_mid = (t_min + t_max) * 0.5;
                let p_mid = axis_origin + axis_z * t_mid;
                let z_mid = axis_z;
                let x_mid = make_ortho_x(z_mid);
                cyl_connectors.push(MateReferenceDef::new(
                    base_id + 1,
                    format!("{} Cylinder {} Mid", part.name, cyl_idx + 1),
                    part.part_id,
                    MateFrame {
                        origin_local_mm: p_mid.to_array(),
                        z_axis_local: z_mid.to_array(),
                        x_axis_local: x_mid.to_array(),
                    },
                ));

                // 2: Top end (t = 1.0), z pointing outward (+axis_z)
                let p_top = axis_origin + axis_z * t_max;
                let z_top = axis_z;
                let x_top = make_ortho_x(z_top);
                cyl_connectors.push(MateReferenceDef::new(
                    base_id + 2,
                    format!("{} Cylinder {} Top", part.name, cyl_idx + 1),
                    part.part_id,
                    MateFrame {
                        origin_local_mm: p_top.to_array(),
                        z_axis_local: z_top.to_array(),
                        x_axis_local: x_top.to_array(),
                    },
                ));

                cyl_idx += 1;
            }
            FaceSurfaceKind::Other => {}
        }
    }

    let mut deduped: Vec<MateReferenceDef> = Vec::new();
    // 1. User-authored explicit mate references first
    for existing in existing_connectors {
        deduped.push(existing);
    }

    let is_duplicate = |conn: &MateReferenceDef, list: &[MateReferenceDef]| -> bool {
        let f = conn.resolved_frame();
        let p = DVec3::from_array(f.origin_local_mm);
        let z = DVec3::from_array(f.z_axis_local);
        list.iter().any(|item| {
            let itf = item.resolved_frame();
            let ip = DVec3::from_array(itf.origin_local_mm);
            let iz = DVec3::from_array(itf.z_axis_local);
            (p - ip).length() < 1e-3 && (z.dot(iz).abs() > 0.999)
        })
    };

    // 2. Planar face connectors (primary end faces)
    for p_conn in planar_connectors {
        if !is_duplicate(&p_conn, &deduped) {
            deduped.push(p_conn);
        }
    }

    // 3. Cylinder axial connectors (coaxial duplicates on end faces will be skipped, midpoints kept)
    for c_conn in cyl_connectors {
        if !is_duplicate(&c_conn, &deduped) {
            deduped.push(c_conn);
        }
    }

    part.mate_references = deduped;
}

pub fn resolve_revolve_axis(
    axis: &RevolveAxis,
    frame: &PlaneFrame3,
    sketch_cache: &HashMap<FeatureId, SketchData>,
) -> Result<(DVec3, DVec3), KernelError> {
    match axis {
        RevolveAxis::SketchU => Ok((frame.origin, frame.u_axis)),
        RevolveAxis::SketchV => Ok((frame.origin, frame.v_axis)),
        RevolveAxis::WorldX => Ok((DVec3::ZERO, DVec3::X)),
        RevolveAxis::WorldY => Ok((DVec3::ZERO, DVec3::Y)),
        RevolveAxis::WorldZ => Ok((DVec3::ZERO, DVec3::Z)),
        RevolveAxis::Custom { origin_mm, dir } => {
            let origin = DVec3::from_array(*origin_mm);
            let d = DVec3::from_array(*dir);
            let dir = if d.length_squared() > 1e-12 {
                d.normalize()
            } else {
                DVec3::Z
            };
            Ok((origin, dir))
        }
        RevolveAxis::SketchLine { sketch_id, curve_id } => {
            let sk = sketch_cache
                .get(sketch_id)
                .ok_or(KernelError::MissingSketch(*sketch_id))?;
            let (s_idx, e_idx) = sk
                .curves
                .iter()
                .find_map(|c| match c {
                    inventia_math::SketchCurve::Line { id, start_idx, end_idx } if id == curve_id => {
                        Some((*start_idx, *end_idx))
                    }
                    _ => None,
                })
                .ok_or_else(|| {
                    KernelError::Occt(format!(
                        "Revolve axis line #{curve_id} not found in sketch #{sketch_id}"
                    ))
                })?;
            let p0 = sk.points.get(s_idx).copied().unwrap_or(DVec2::ZERO);
            let p1 = sk.points.get(e_idx).copied().unwrap_or(DVec2::ZERO);
            let sk_frame = sk.plane.frame();
            let w0 = sk_frame.to_world(p0);
            let w1 = sk_frame.to_world(p1);
            let dir = w1 - w0;
            let len = dir.length();
            if len < 1e-6 {
                return Err(KernelError::Occt(
                    "Revolve axis sketch line is degenerate (zero length)".into(),
                ));
            }
            Ok((w0, dir / len))
        }
    }
}

fn group_selected_regions(
    fallback_sketch_id: FeatureId,
    selected_regions: &[RegionRef],
) -> Result<Vec<(FeatureId, Vec<RegionRef>)>, KernelError> {
    let mut groups: Vec<(FeatureId, Vec<RegionRef>)> = Vec::new();
    if !selected_regions.is_empty() {
        for reg in selected_regions {
            if let Some(g) = groups.iter_mut().find(|(sk_id, _)| *sk_id == reg.sketch_id) {
                g.1.push(*reg);
            } else {
                groups.push((reg.sketch_id, vec![*reg]));
            }
        }
    } else if fallback_sketch_id != 0 {
        groups.push((fallback_sketch_id, Vec::new()));
    } else {
        return Err(KernelError::NoClosedLoops("No sketch regions selected".into()));
    }
    Ok(groups)
}

pub fn push_new_parts(
    bodies: &mut Vec<Body>,
    solids: Vec<OcctShape>,
    part_ids: &mut PartIds,
) {
    for solid in solids {
        let part_id = part_ids.next();
        let name = format!("Part {part_id}");
        let color = PART_COLORS[(part_id as usize - 1) % PART_COLORS.len()];
        bodies.push((part_id, name, color, solid));
    }
}

/// Why `regions` of `sketch` give no profile.
fn no_profile(sketch: &SketchData, regions: &[RegionRef]) -> KernelError {
    match regions.iter().find(|r| !sketch.regions.iter().any(|x| x.index == r.region_index)) {
        Some(r) if !sketch.regions.is_empty() => {
            let have: Vec<String> = sketch.regions.iter().map(|x| x.index.to_string()).collect();
            KernelError::Occt(format!("sketch '{}' has no region {} (any more); it has {}", sketch.name, r.region_index, have.join(", ")))
        }
        _ => KernelError::NoClosedLoops(sketch.name.clone()),
    }
}

/// Whether the chosen regions (all when empty) have points on both sides of the axis.
fn crosses_axis(sketch: &SketchData, regions: &[RegionRef], origin: DVec3, dir: DVec3) -> bool {
    let frame = sketch.plane.frame();
    let side = frame.normal.cross(dir);
    let (mut lo, mut hi) = (0.0_f64, 0.0_f64);
    for r in sketch.regions.iter().filter(|x| regions.is_empty() || regions.iter().any(|r| r.region_index == x.index)) {
        for p in &r.outer_ccw {
            let d = (frame.origin + frame.u_axis * p.x + frame.v_axis * p.y - origin).dot(side);
            (lo, hi) = (lo.min(d), hi.max(d));
        }
    }
    lo < -1e-6 && hi > 1e-6
}

pub fn build_extrude_tool_shapes(
    ext: &ExtrudeData,
    sketch_cache: &HashMap<FeatureId, SketchData>,
    bodies: &[Body],
) -> Result<Vec<OcctShape>, KernelError> {
    let mut tool_shapes = Vec::new();

    // 1. Sketch regions
    if !ext.selected_regions.is_empty() {
        let groups = group_selected_regions(ext.sketch_id, &ext.selected_regions)?;
        for (sk_id, regions) in groups {
            let sketch = sketch_cache.get(&sk_id).ok_or(KernelError::MissingSketch(sk_id))?;
            let exact_wire = build_exact_wire_for_regions(sketch, &regions);
            if exact_wire.is_empty() {
                return Err(no_profile(sketch, &regions));
            }
            let frame = sketch.plane.frame();
            let start_frame = if ext.offset_mm.abs() > 1e-9 {
                PlaneFrame3 { origin: frame.origin + frame.normal * ext.offset_mm, ..frame }
            } else {
                frame
            };
            let tags = profile_segment_tags(sketch, &exact_wire);
            let naming = ProfileNaming { feature_id: ext.id, seg_tags: &tags };
            let shape = OcctShape::extrude_wire_named(start_frame, &exact_wire, ext.depth_mm, ext.symmetric, naming)?;
            tool_shapes.push(shape);
        }
    } else if ext.selected_faces.is_empty() && ext.sketch_id != 0 {
        // Fallback to all regions of ext.sketch_id ONLY when BOTH selected_regions AND selected_faces are empty!
        let sketch = sketch_cache.get(&ext.sketch_id).ok_or(KernelError::MissingSketch(ext.sketch_id))?;
        let exact_wire = build_exact_wire_for_regions(sketch, &[]);
        if exact_wire.is_empty() {
            return Err(KernelError::NoClosedLoops(sketch.name.clone()));
        }
        let frame = sketch.plane.frame();
        let start_frame = if ext.offset_mm.abs() > 1e-9 {
            PlaneFrame3 { origin: frame.origin + frame.normal * ext.offset_mm, ..frame }
        } else {
            frame
        };
        let tags = profile_segment_tags(sketch, &exact_wire);
        let naming = ProfileNaming { feature_id: ext.id, seg_tags: &tags };
        let shape = OcctShape::extrude_wire_named(start_frame, &exact_wire, ext.depth_mm, ext.symmetric, naming)?;
        tool_shapes.push(shape);
    }

    // 2. Selected faces
    for fref in &ext.selected_faces {
        let body = bodies
            .iter()
            .find(|b| b.0 == fref.part_id)
            .ok_or_else(|| KernelError::Occt(format!("Part #{} referenced by face not found", fref.part_id)))?;
        let mut tool = body.3.extrude_face_ref(
            fref.face_id,
            fref.centroid_mm,
            fref.normal,
            ext.depth_mm,
            ext.symmetric,
            ext.id,
        )?;
        if ext.offset_mm.abs() > 1e-9 {
            let n = DVec3::from_array(fref.normal);
            tool = tool.translate(n * ext.offset_mm)?;
        }
        tool_shapes.push(tool);
    }

    if tool_shapes.is_empty() {
        return Err(KernelError::NoClosedLoops("No profile loops or planar faces to extrude".into()));
    }

    Ok(tool_shapes)
}

pub fn build_multi_sketch_extrude_shapes(
    ext: &ExtrudeData,
    sketch_cache: &HashMap<FeatureId, SketchData>,
) -> Result<Vec<OcctShape>, KernelError> {
    build_extrude_tool_shapes(ext, sketch_cache, &[])
}

pub fn build_multi_sketch_revolve_shapes(
    rev: &RevolveData,
    sketch_cache: &HashMap<FeatureId, SketchData>,
) -> Result<Vec<OcctShape>, KernelError> {
    let groups = group_selected_regions(rev.sketch_id, &rev.selected_regions)?;
    let mut tool_shapes = Vec::with_capacity(groups.len());
    for (sk_id, regions) in groups {
        let sketch = sketch_cache.get(&sk_id).ok_or(KernelError::MissingSketch(sk_id))?;
        let exact_wire = build_exact_wire_for_regions(sketch, &regions);
        if exact_wire.is_empty() {
            return Err(no_profile(sketch, &regions));
        }
        let (ax_org, ax_d) = resolve_revolve_axis(&rev.axis, &sketch.plane.frame(), sketch_cache)?;
        let tags = profile_segment_tags(sketch, &exact_wire);
        let naming = ProfileNaming { feature_id: rev.id, seg_tags: &tags };
        let shape = OcctShape::revolve_wire_named(sketch.plane.frame(), &exact_wire, ax_org, ax_d, rev.angle_deg.to_radians(), rev.symmetric, naming)
            .map_err(|e| if crosses_axis(sketch, &regions, ax_org, ax_d) { KernelError::Occt(format!("sketch '{}' lies on both sides of the axis; keep it on one side", sketch.name)) } else { e })?;
        tool_shapes.push(shape);
    }
    Ok(tool_shapes)
}

pub fn extract_path_segments_from_sketch(
    sketch: &SketchData,
    curve_ids: &[u32],
) -> Vec<crate::occt_ffi::OcctWireSegC> {
    let mut segs = Vec::new();
    let curves: Vec<&inventia_math::SketchCurve> = if curve_ids.is_empty() {
        sketch.curves.iter().collect()
    } else {
        sketch.curves.iter().filter(|c| curve_ids.contains(&c.id())).collect()
    };

    for curve in curves {
        match curve {
            inventia_math::SketchCurve::Line { start_idx, end_idx, .. } => {
                let p0 = sketch.points.get(*start_idx).copied().unwrap_or(DVec2::ZERO);
                let p1 = sketch.points.get(*end_idx).copied().unwrap_or(DVec2::ZERO);
                segs.push(crate::occt_ffi::OcctWireSegC {
                    kind: 0,
                    p0: [p0.x, p0.y],
                    pmid: [0.0, 0.0],
                    p1: [p1.x, p1.y],
                    c2: [0.0; 2],
                });
            }
            inventia_math::SketchCurve::Arc { center_idx, start_idx, end_idx, ccw, .. } => {
                let center = sketch.points.get(*center_idx).copied().unwrap_or(DVec2::ZERO);
                let p0 = sketch.points.get(*start_idx).copied().unwrap_or(DVec2::ZERO);
                let p1 = sketch.points.get(*end_idx).copied().unwrap_or(DVec2::ZERO);
                let r0 = (p0 - center).length();
                let r1 = (p1 - center).length();
                let r = (r0 + r1) * 0.5;
                let a0 = (p0.y - center.y).atan2(p0.x - center.x);
                let mut a1 = (p1.y - center.y).atan2(p1.x - center.x);
                if *ccw {
                    if a1 <= a0 { a1 += core::f64::consts::TAU; }
                } else {
                    if a1 >= a0 { a1 -= core::f64::consts::TAU; }
                }
                let amid = 0.5 * (a0 + a1);
                let pmid = center + DVec2::new(r * amid.cos(), r * amid.sin());
                segs.push(crate::occt_ffi::OcctWireSegC {
                    kind: 1,
                    p0: [p0.x, p0.y],
                    pmid: [pmid.x, pmid.y],
                    p1: [p1.x, p1.y],
                    c2: [0.0; 2],
                });
            }
            inventia_math::SketchCurve::Spline { .. } => {
                if let Some([a, b, c, d]) = curve.bezier(&sketch.points) {
                    segs.push(crate::occt_ffi::OcctWireSegC { kind: 3, p0: a.to_array(), pmid: b.to_array(), p1: d.to_array(), c2: c.to_array() });
                }
            }
            inventia_math::SketchCurve::Circle { center_idx, radius_mm, .. } => {
                let center = sketch.points.get(*center_idx).copied().unwrap_or(DVec2::ZERO);
                segs.push(crate::occt_ffi::OcctWireSegC {
                    kind: 2,
                    p0: [center.x, center.y],
                    pmid: [*radius_mm, 0.0],
                    p1: [center.x, center.y],
                    c2: [0.0; 2],
                });
            }
        }
    }
    segs
}

pub fn build_sweep_tool_shapes(
    sweep: &SweepData,
    sketch_cache: &HashMap<FeatureId, SketchData>,
    bodies: &[Body],
) -> Result<Vec<OcctShape>, KernelError> {
    let mut tool_shapes = Vec::new();
    let profile_sk = sketch_cache
        .get(&sweep.profile_sketch_id)
        .ok_or(KernelError::MissingSketch(sweep.profile_sketch_id))?;
    let exact_wire = build_exact_wire_for_regions(profile_sk, &sweep.selected_regions);
    if exact_wire.is_empty() {
        return Err(no_profile(profile_sk, &sweep.selected_regions));
    }
    let tags = profile_segment_tags(profile_sk, &exact_wire);
    let naming = ProfileNaming { feature_id: sweep.id, seg_tags: &tags };

    if sweep.path_sketch_id != 0 {
        let path_sk = sketch_cache
            .get(&sweep.path_sketch_id)
            .ok_or(KernelError::MissingSketch(sweep.path_sketch_id))?;
        let path_segs = extract_path_segments_from_sketch(path_sk, &sweep.path_curve_ids);
        if path_segs.is_empty() {
            return Err(KernelError::Occt("Path sketch has no curves for sweep".into()));
        }
        let shape = OcctShape::sweep_wire_2d_named(
            profile_sk.plane.frame(),
            &exact_wire,
            path_sk.plane.frame(),
            &path_segs,
            naming,
        )?;
        tool_shapes.push(shape);
    } else if !sweep.path_edges.is_empty() {
        let mut refs = sweep.path_edges.clone();
        let edges = crate::refs::resolve_edges(bodies, &mut refs)?.edges;
        let mut spine_segs = Vec::new();
        for e in &edges {
            let Some(body) = bodies.iter().find(|b| b.0 == e.part_id) else { continue };
            let mesh = body.3.tessellate_shared(0.1, 0.5)?;
            let Some(line) = mesh.edges.iter().find(|m| m.local_edge_index == e.local_edge_index) else { continue };
            let at = |i: usize| line.points_mm[i].map(f64::from);
            let n = line.points_mm.len();
            spine_segs.push(crate::occt_ffi::OcctSpineSeg3DC { p0: at(0), p1: at(n - 1), is_arc: i32::from(n > 2), mid: at(n / 2) });
        }
        if spine_segs.is_empty() {
            return Err(KernelError::Occt("the edges of its path no longer exist; edit the feature and pick them again".into()));
        }
        tool_shapes.push(OcctShape::sweep_wire_along_3d_spine_named(profile_sk.plane.frame(), &exact_wire, &spine_segs, naming)?);
    } else {
        return Err(KernelError::Occt("Sweep requires either path_sketch_id or path_edges".into()));
    }

    Ok(tool_shapes)
}

/// Bodies an `Add` / `Remove` tool may combine with. `merge_all` always wins: a stale
/// `target_parts` selection left over from before "Merge with all bodies" was re-checked is ignored.
pub(crate) fn merge_candidate_ids(
    bodies: &[Body],
    tool_shape: &OcctShape,
    target_parts: &[PartId],
    merge_all: bool,
) -> Vec<PartId> {
    if merge_all {
        bodies.iter().filter(|b| b.3.has_solid() && b.3.may_touch(tool_shape)).map(|b| b.0).collect()
    } else {
        bodies.iter().filter(|b| b.3.has_solid() && target_parts.contains(&b.0)).map(|b| b.0).collect()
    }
}

/// Applies one feature tool to `bodies`.
///
/// `hidden` names the parts the user has hidden. Hidden parts are never excluded from
/// "Merge with all bodies": an `Add` merges with every touching body, hidden or not. The
/// merged body is always visible: it keeps the id of the first touching *visible* body; when every
/// touching body is hidden, the merged body takes a fresh part id (with the first hidden body's
/// name and colour), so no hide override applies to it and the user can still hide it again.
pub fn apply_solid_feature(
    bodies: &mut Vec<Body>,
    tool_shape: OcctShape,
    mode: ExtrudeMode,
    target_parts: &[PartId],
    merge_all: bool,
    hidden: &dyn Fn(PartId) -> bool,
    part_ids: &mut PartIds,
) -> Result<(), KernelError> {
    match mode {
        ExtrudeMode::New => {
            let tool_solids = tool_shape.explode_solids()?;
            let solids = if tool_solids.is_empty() { vec![tool_shape] } else { tool_solids };
            push_new_parts(bodies, solids, part_ids);
        }
        ExtrudeMode::Add => {
            if bodies.is_empty() {
                let tool_solids = tool_shape.explode_solids()?;
                let solids = if tool_solids.is_empty() { vec![tool_shape] } else { tool_solids };
                push_new_parts(bodies, solids, part_ids);
                return Ok(());
            }

            let candidate_ids = merge_candidate_ids(bodies, &tool_shape, target_parts, merge_all);
            let tool_solids = tool_shape.explode_solids()?;
            let solids = if tool_solids.is_empty() { vec![tool_shape] } else { tool_solids };
            add_solids(bodies, solids, &candidate_ids, hidden, part_ids)?;
        }
        ExtrudeMode::Remove => {
            if bodies.is_empty() {
                return Err(KernelError::NoBaseBodyForBoolean);
            }
            cut_tools(bodies, &[tool_shape], target_parts, merge_all, part_ids)?;
        }
    }
    Ok(())
}

/// Cuts all `tools` from the parts in one operation each. Returns whether that changed any part.
fn cut_tools(bodies: &mut Vec<Body>, tools: &[OcctShape], target_parts: &[PartId], merge_all: bool, part_ids: &mut PartIds) -> Result<bool, KernelError> {
    let jobs: Vec<(PartId, (OcctShape, Vec<&OcctShape>))> = bodies
        .iter()
        .filter(|b| b.3.has_solid() && (merge_all || target_parts.contains(&b.0)))
        .map(|b| (b.0, (b.3.clone(), tools.iter().filter(|t| b.3.may_touch(t)).collect::<Vec<_>>())))
        .filter(|(_, (_, near))| !near.is_empty())
        .collect();
    let (ids, jobs): (Vec<PartId>, Vec<_>) = jobs.into_iter().unzip();
    let mut changed = false;
    for ((id, cut), (whole, _)) in ids.into_iter().zip(OcctShape::cut_each(&jobs)).zip(&jobs) {
        let cut = cut?;
        let before = whole.volume()?;
        let gone = before - cut.volume()?;
        let pieces = cut.explode_solids()?;
        // Untouched: keep the shape and everything known about it. (A cut may also take out
        // nearly nothing and still part the body in two.)
        if gone.abs() <= 1e-9 * before + 1e-9 && pieces.len() == whole.explode_solids()?.len() {
            continue;
        }
        changed = true;
        let Some(idx) = bodies.iter().position(|b| b.0 == id) else { continue };
        let mut pieces = pieces.into_iter();
        // Cutting a part away completely is a way to delete it.
        let Some(first) = pieces.next() else {
            bodies.remove(idx);
            continue;
        };
        bodies[idx].3 = first;
        push_new_parts(bodies, pieces.collect(), part_ids);
    }
    Ok(changed)
}

/// Joins `solids` to the candidate bodies they touch, everything that belongs together in one
/// operation (a row of rivets is one join, not one per rivet). Solids that touch none of them
/// become parts of their own.
fn add_solids(
    bodies: &mut Vec<Body>,
    solids: Vec<OcctShape>,
    candidates: &[PartId],
    hidden: &dyn Fn(PartId) -> bool,
    part_ids: &mut PartIds,
) -> Result<(), KernelError> {
    struct Group {
        bodies: Vec<PartId>,
        solids: Vec<OcctShape>,
    }
    let mut groups: Vec<Group> = Vec::new();
    let mut alone: Vec<OcctShape> = Vec::new();
    let mut near: Vec<Vec<PartId>> = solids.iter().map(|s| bodies.iter().filter(|b| candidates.contains(&b.0) && b.3.may_touch(s)).map(|b| b.0).collect()).collect();
    // With one body near, the join itself shows whether they touch: if not, the solid is left as
    // a piece of its own. Else each body is asked once about all solids that need to know.
    let ask: Vec<bool> = near.iter().map(|n| n.len() > 1 || n.iter().any(|&id| hidden(id))).collect();
    for b in bodies.iter() {
        let these: Vec<usize> = (0..solids.len()).filter(|&i| ask[i] && near[i].contains(&b.0)).collect();
        let touches = b.3.touching(&these.iter().map(|&i| &solids[i]).collect::<Vec<_>>());
        for (&i, _) in these.iter().zip(&touches).filter(|(_, t)| !**t) {
            near[i].retain(|id| *id != b.0);
        }
    }
    for (solid, touched) in solids.into_iter().zip(near) {
        if touched.is_empty() {
            alone.push(solid);
            continue;
        }
        // One solid may connect bodies (and groups) that were apart.
        let (mine, rest): (Vec<Group>, Vec<Group>) = groups.into_iter().partition(|g| g.bodies.iter().any(|id| touched.contains(id)));
        groups = rest;
        let mut group = Group { bodies: touched, solids: Vec::new() };
        for g in mine {
            group.bodies.extend(g.bodies);
            group.solids.extend(g.solids);
        }
        group.solids.push(solid);
        groups.push(group);
    }
    // Solids that only touch an added one belong to it too.
    while let Some((i, g)) = alone.iter().enumerate().find_map(|(i, s)| groups.iter().position(|g| g.solids.iter().any(|t| t.intersects_or_touches(s))).map(|g| (i, g))) {
        let solid = alone.remove(i);
        groups[g].solids.push(solid);
    }
    for g in groups {
        // In body order; the merged body keeps the id of the first visible one, so it stays visible.
        let members: Vec<PartId> = bodies.iter().map(|b| b.0).filter(|id| g.bodies.contains(id)).collect();
        let primary = members.iter().copied().find(|&id| !hidden(id)).unwrap_or(members[0]);
        let shape_of = |id: PartId| bodies.iter().find(|b| b.0 == id).map(|b| b.3.clone());
        let base = shape_of(primary).ok_or(KernelError::EmptyScene)?;
        let others: Vec<OcctShape> = members.iter().filter(|&&id| id != primary).filter_map(|&id| shape_of(id)).chain(g.solids).collect();
        let joined = base.join_all(&others.iter().collect::<Vec<_>>())?;
        let mut pieces = joined.explode_solids()?.into_iter();
        bodies.retain(|b| b.0 == primary || !members.contains(&b.0));
        let Some(body) = bodies.iter_mut().find(|b| b.0 == primary) else { continue };
        if hidden(primary) {
            // Every touching body is hidden: the merged result is a new, visible part.
            body.0 = part_ids.next();
        }
        body.3 = pieces.next().unwrap_or(joined);
        push_new_parts(bodies, pieces.collect(), part_ids);
    }
    push_new_parts(bodies, alone, part_ids);
    Ok(())
}

/// Runs `op` on the wanted edges of each part. `Ok(Some(..))`: built, but not on every edge.
fn on_edges(
    bodies: &mut [Body],
    wanted: &[EdgeRef],
    op: impl Fn(&OcctShape, &[EdgeRef]) -> Result<(OcctShape, Option<KernelError>), KernelError>,
) -> Result<Option<KernelError>, KernelError> {
    let mut refs = wanted.to_vec();
    let hits = crate::refs::resolve_edges(bodies, &mut refs)?;
    if hits.edges.is_empty() {
        return Err(KernelError::Occt("None of its edges exist any more; edit the feature and pick them again".into()));
    }
    let mut note = (hits.gone > 0)
        .then(|| KernelError::Occt(format!("{} of its {} edges no longer exist; edit the feature and pick them again", hits.gone, wanted.len())));
    for body in bodies.iter_mut() {
        let edges: Vec<EdgeRef> = hits.edges.iter().filter(|e| e.part_id == body.0).copied().collect();
        if !edges.is_empty() {
            let (shape, refused) = op(&body.3, &edges)?;
            body.3 = shape;
            note = note.or(refused);
        }
    }
    Ok(note)
}

pub fn apply_fillet_feature(bodies: &mut [Body], fillet: &FilletData) -> Result<Option<KernelError>, KernelError> {
    on_edges(bodies, &fillet.edges, |s, edges| s.fillet_edges(edges, fillet.radius_mm, fillet.id))
}

pub fn apply_chamfer_feature(bodies: &mut [Body], c: &ChamferData) -> Result<Option<KernelError>, KernelError> {
    on_edges(bodies, &c.edges, |s, edges| s.chamfer_edges(edges, c.mode, c.dist1_mm, c.dist2_mm, c.flip_direction, c.id))
}

/// Where a sketch plane is.
pub(crate) fn plane_frame(plane: &SketchPlaneRef, planes: &HashMap<FeatureId, PlaneFrame3>) -> PlaneFrame3 {
    match plane {
        SketchPlaneRef::CustomPlane { plane_id, frame } => planes.get(plane_id).copied().unwrap_or(*frame),
        other => other.frame(),
    }
}

pub fn apply_mirror_feature(
    bodies: &mut Vec<Body>,
    mirror: &MirrorData,
    plane_frames: &HashMap<FeatureId, PlaneFrame3>,
    part_ids: &mut PartIds,
    copies: &mut HashMap<PartId, PartId>,
) -> Result<(), KernelError> {
    let frame = plane_frame(&mirror.mirror_plane, plane_frames);

    let target_ids: Vec<PartId> = if mirror.target_parts.is_empty() {
        bodies.iter().map(|b| b.0).collect()
    } else {
        mirror.target_parts.clone()
    };

    for target_id in target_ids {
        let Some(idx) = bodies.iter().position(|b| b.0 == target_id) else { continue; };
        let already = part_ids.made().len();
        let mirrored_shape = bodies[idx].3.mirror(frame)?;
        if mirror.merge {
            let fused = bodies[idx].3.combine(&mirrored_shape, ExtrudeMode::Add)?;
            let exploded = fused.explode_solids()?;
            if exploded.is_empty() {
                bodies[idx].3 = fused;
            } else {
                bodies[idx].3 = exploded[0].clone();
                for extra in exploded.into_iter().skip(1) {
                    let new_id = part_ids.next();
                    let new_name = format!("Part {new_id}");
                    let new_color = PART_COLORS[(new_id as usize - 1) % PART_COLORS.len()];
                    bodies.push((new_id, new_name, new_color, extra));
                }
            }
        } else {
            let exploded = mirrored_shape.explode_solids()?;
            let pieces = if exploded.is_empty() { vec![mirrored_shape] } else { exploded };
            push_new_parts(bodies, pieces, part_ids);
        }
        copies.extend(part_ids.made()[already..].iter().map(|new| (*new, target_id)));
    }
    Ok(())
}

pub fn apply_boolean_feature(
    bodies: &mut Vec<Body>,
    bool_data: &BooleanData,
    part_ids: &mut PartIds,
) -> Result<(), KernelError> {
    match bool_data.op {
        BooleanOp::Union => {
            let mut all_ids = bool_data.targets.clone();
            all_ids.extend(&bool_data.tools);
            let eligible_indices: Vec<usize> = bodies
                .iter()
                .enumerate()
                .filter(|(_, b)| all_ids.contains(&b.0))
                .map(|(i, _)| i)
                .collect();
            if eligible_indices.is_empty() {
                return Ok(());
            }

            let primary_idx = eligible_indices[0];
            let primary_id = bodies[primary_idx].0;
            let others: Vec<&OcctShape> = eligible_indices[1..].iter().map(|&i| &bodies[i].3).collect();
            let fused = bodies[primary_idx].3.join_all(&others)?;

            let to_remove: Vec<PartId> = eligible_indices[1..]
                .iter()
                .map(|&i| bodies[i].0)
                .filter(|id| !bool_data.keep_tools || !bool_data.tools.contains(id))
                .collect();
            bodies.retain(|b| !to_remove.contains(&b.0));

            let exploded = fused.explode_solids()?;
            if let Some(p_idx) = bodies.iter().position(|b| b.0 == primary_id) {
                if exploded.is_empty() {
                    bodies[p_idx].3 = fused;
                } else {
                    bodies[p_idx].3 = exploded[0].clone();
                    push_new_parts(bodies, exploded.into_iter().skip(1).collect(), part_ids);
                }
            }
        }
        BooleanOp::Subtract | BooleanOp::Intersect => {
            let tool_shapes: Vec<OcctShape> = bodies
                .iter()
                .filter(|b| bool_data.tools.contains(&b.0))
                .map(|b| b.3.clone())
                .collect();

            if tool_shapes.is_empty() {
                return Ok(());
            }

            if bool_data.op == BooleanOp::Subtract {
                if !cut_tools(bodies, &tool_shapes, &bool_data.targets, false, part_ids)? {
                    return Err(KernelError::Occt("the tool parts do not cut into any of the target parts".into()));
                }
            } else {
                for target_id in &bool_data.targets {
                    let Some(idx) = bodies.iter().position(|b| b.0 == *target_id) else { continue };
                    let mut current = bodies[idx].3.clone();
                    for tool in &tool_shapes {
                        current = current.combine_op(tool, bool_data.op)?;
                    }
                    let mut pieces = current.explode_solids()?.into_iter();
                    let Some(first) = pieces.next() else {
                        return Err(KernelError::Occt(format!("'{}' shares no volume with the tool parts", bodies[idx].1)));
                    };
                    bodies[idx].3 = first;
                    push_new_parts(bodies, pieces.collect(), part_ids);
                }
            }

            if !bool_data.keep_tools {
                bodies.retain(|b| !bool_data.tools.contains(&b.0));
            }
        }
    }
    Ok(())
}

pub fn build_wire_from_polygon_loops(loops: &[Vec<DVec2>]) -> crate::sketch_loops::ExactClassifiedWire {
    let mut segs = Vec::new();
    let mut wire_seg_offsets = Vec::with_capacity(loops.len() + 1);
    wire_seg_offsets.push(0u32);
    let mut parent_loop = Vec::with_capacity(loops.len());

    for (idx, poly) in loops.iter().enumerate() {
        let n = poly.len();
        if n < 3 {
            continue;
        }
        let parent = if idx == 0 { -1 } else { 0 };
        parent_loop.push(parent);

        for k in 0..n {
            let p0 = poly[k];
            let p1 = poly[(k + 1) % n];
            segs.push(crate::occt_ffi::OcctWireSegC {
                kind: 0,
                p0: [p0.x, p0.y],
                pmid: [0.0, 0.0],
                p1: [p1.x, p1.y],
                c2: [0.0; 2],
            });
        }
        wire_seg_offsets.push(segs.len() as u32);
    }

    crate::sketch_loops::ExactClassifiedWire {
        segs,
        wire_seg_offsets,
        parent_loop,
    }
}

pub fn build_wire_with_circle_hole(outer_poly: &[DVec2], hole_radius: f64) -> crate::sketch_loops::ExactClassifiedWire {
    let mut segs = Vec::new();
    let mut wire_seg_offsets = vec![0u32];
    let mut parent_loop = Vec::new();

    let n = outer_poly.len();
    parent_loop.push(-1);
    for k in 0..n {
        let p0 = outer_poly[k];
        let p1 = outer_poly[(k + 1) % n];
        segs.push(crate::occt_ffi::OcctWireSegC {
            kind: 0,
            p0: [p0.x, p0.y],
            pmid: [0.0, 0.0],
            p1: [p1.x, p1.y],
            c2: [0.0; 2],
        });
    }
    wire_seg_offsets.push(segs.len() as u32);

    if hole_radius > 0.05 {
        parent_loop.push(0);
        segs.push(crate::occt_ffi::OcctWireSegC {
            kind: 2,
            p0: [0.0, 0.0],
            pmid: [hole_radius, 1.0], // cw for hole
            p1: [0.0, 0.0],
            c2: [0.0; 2],
        });
        wire_seg_offsets.push(segs.len() as u32);
    }

    crate::sketch_loops::ExactClassifiedWire {
        segs,
        wire_seg_offsets,
        parent_loop,
    }
}

pub fn build_custom_script_tool_shapes(
    custom: &CustomScriptData,
    plane_frames: &HashMap<FeatureId, PlaneFrame3>,
) -> Result<Vec<OcctShape>, KernelError> {
    Ok(build_custom_script_bodies(custom, plane_frames)?.into_iter().map(|b| b.shape).collect())
}

/// Script bodies with the part metadata (name, appearance, density) the script assigned.
pub fn build_custom_script_bodies(
    custom: &CustomScriptData,
    plane_frames: &HashMap<FeatureId, PlaneFrame3>,
) -> Result<Vec<crate::script_ops::ScriptBody>, KernelError> {
    // Script runtime v2 (inventia_py op-list) is the only path: no
    // built-in templates, no v1 output, no placeholder geometry.
    crate::script_ops::build_bodies(custom, script_frame(custom, plane_frames))
}

/// The plane a script draws on.
pub fn script_frame(custom: &CustomScriptData, plane_frames: &HashMap<FeatureId, PlaneFrame3>) -> PlaneFrame3 {
    plane_frame(&custom.plane, plane_frames)
}

/// Applies the tools of one feature in turn.
pub(crate) fn apply_tools(
    bodies: &mut Vec<Body>,
    tools: Vec<OcctShape>,
    (mode, target_parts, merge_all): (ExtrudeMode, &[PartId], bool),
    hidden: &dyn Fn(PartId) -> bool,
    part_ids: &mut PartIds,
) -> Result<(), KernelError> {
    if mode == ExtrudeMode::Remove {
        if bodies.is_empty() {
            return Err(KernelError::NoBaseBodyForBoolean);
        }
        return if cut_tools(bodies, &tools, target_parts, merge_all, part_ids)? { Ok(()) } else { Err(KernelError::Occt(CUT_MISSES.into())) };
    }
    for tool in tools {
        apply_solid_feature(bodies, tool, mode, target_parts, merge_all, hidden, part_ids)?;
    }
    Ok(())
}

pub(crate) const CUT_MISSES: &str = "the cut does not meet any part; check its direction, its depth and the parts it applies to";

/// The tools of a hole feature; an error when they meet no part.
pub(crate) const HOLE_MISSES: &str = "the holes do not meet any part; flip the direction or check the parts they apply to";

pub(crate) fn hole_tools(
    hole: &inventia_protocol::HoleData,
    sketches: &HashMap<FeatureId, SketchData>,
    planes: &HashMap<FeatureId, PlaneFrame3>,
    bodies: &[Body],
) -> Result<Vec<OcctShape>, KernelError> {
    let targets: Vec<&Body> = bodies.iter().filter(|b| b.3.has_solid() && (hole.merge_all || hole.target_parts.contains(&b.0))).collect();
    let tools = crate::hole::batch(hole, crate::hole::tools(hole, sketches, planes, &targets)?)?;
    if !tools.iter().any(|t| targets.iter().any(|b| b.3.may_touch(t))) {
        return Err(KernelError::Occt(HOLE_MISSES.into()));
    }
    Ok(tools)
}

/// Adds surfaces as parts of their own.
pub(crate) fn push_surfaces(bodies: &mut Vec<Body>, shape: &OcctShape, part_ids: &mut PartIds) -> Result<(), KernelError> {
    for s in shape.explode_bodies()? {
        let id = part_ids.next();
        let kind = if s.has_solid() { "Part" } else { "Surface" };
        bodies.push((id, format!("{kind} {id}"), PART_COLORS[(id as usize - 1) % PART_COLORS.len()], s));
    }
    Ok(())
}

pub(crate) fn position(bodies: &[Body], id: PartId) -> Result<usize, KernelError> {
    bodies.iter().position(|b| b.0 == id).ok_or_else(|| KernelError::Occt(format!("part {id} it works on no longer exists")))
}

pub(crate) fn apply_surface(
    bodies: &mut Vec<Body>,
    s: &inventia_protocol::SurfaceData,
    sketches: &HashMap<FeatureId, SketchData>,
    planes: &HashMap<FeatureId, PlaneFrame3>,
    hidden: &dyn Fn(PartId) -> bool,
    part_ids: &mut PartIds,
    copies: &mut HashMap<PartId, PartId>,
) -> Result<(), KernelError> {
    use inventia_protocol::{CutTool, SurfaceOp};
    if let Some(shape) = crate::surfacing::surface(&s.op, s.id, sketches, bodies)? {
        return push_surfaces(bodies, &shape, part_ids);
    }
    match &s.op {
        SurfaceOp::Cut { targets, tool, keep, keep_tool } => {
            if targets.is_empty() {
                return Err(KernelError::Occt("pick the parts to split".into()));
            }
            for &t in targets {
                let i = position(bodies, t)?;
                let tool = match tool {
                    CutTool::Part(p) if *p == t => return Err(KernelError::Occt("a part cannot split itself".into())),
                    CutTool::Part(p) => bodies[position(bodies, *p)?].3.clone(),
                    CutTool::Plane(p) => {
                        let frame = plane_frame(p, planes);
                        let (lo, hi) = bodies[i].3.bounds().unwrap_or_default();
                        let reach = (hi - lo).length() + ((lo + hi) * 0.5 - frame.origin).length();
                        OcctShape::plane_face(&frame, reach + 10.0, s.id)?
                    }
                };
                let mut pieces = bodies[i].3.split(&tool, *keep, s.id)?.explode_bodies()?;
                bodies[i].3 = pieces.remove(0);
                let (name, color) = (bodies[i].1.clone(), bodies[i].2);
                for p in pieces {
                    let id = part_ids.next();
                    copies.insert(id, t);
                    bodies.push((id, format!("{name} ({id})"), color, p));
                }
            }
            if let (CutTool::Part(p), false) = (tool, keep_tool) {
                bodies.retain(|b| b.0 != *p);
            }
        }
        SurfaceOp::Thicken { part_id, thickness_mm, symmetric, mode, target_parts, merge_all } => {
            let i = position(bodies, *part_id)?;
            if bodies[i].3.has_solid() {
                return Err(KernelError::Occt("only a surface can be thickened".into()));
            }
            if thickness_mm.abs() < 1e-6 {
                return Err(KernelError::Occt("the thickness must not be 0".into()));
            }
            let solid = bodies.remove(i).3.thicken(*thickness_mm, *symmetric, s.id)?;
            apply_solid_feature(bodies, solid, *mode, target_parts, *merge_all, hidden, part_ids)?;
        }
        SurfaceOp::Sew { parts, tolerance_mm } => {
            if parts.len() < 2 {
                return Err(KernelError::Occt("pick at least two surfaces to sew".into()));
            }
            let shapes = parts.iter().map(|p| Ok(bodies[position(bodies, *p)?].3.clone())).collect::<Result<Vec<_>, KernelError>>()?;
            if shapes.iter().any(OcctShape::has_solid) {
                return Err(KernelError::Occt("only surfaces can be sewn; join solids with a Boolean".into()));
            }
            let sewn = OcctShape::sew(&shapes.iter().collect::<Vec<_>>(), *tolerance_mm)?;
            let keep = position(bodies, parts[0])?;
            bodies[keep].3 = sewn;
            bodies.retain(|b| b.0 == parts[0] || !parts.contains(&b.0));
        }
        _ => {}
    }
    Ok(())
}

/// Answers the solid or skin it made.
pub(crate) fn apply_loft(
    bodies: &mut Vec<Body>,
    l: &inventia_protocol::LoftData,
    sketches: &HashMap<FeatureId, SketchData>,
    hidden: &dyn Fn(PartId) -> bool,
    part_ids: &mut PartIds,
) -> Result<OcctShape, KernelError> {
    let shape = crate::surfacing::loft(l, sketches, bodies)?;
    if l.surface {
        push_surfaces(bodies, &shape, part_ids)?;
    } else {
        apply_solid_feature(bodies, shape.clone(), l.mode, &l.target_parts, l.merge_all, hidden, part_ids)?;
    }
    Ok(shape)
}

/// Sheet parts and flat patterns also get their data in `info`.
pub(crate) fn apply_sheet_metal(
    bodies: &mut Vec<Body>,
    s: &inventia_protocol::SheetMetalData,
    sketches: &HashMap<FeatureId, SketchData>,
    info: &mut HashMap<PartId, inventia_protocol::PartInfo>,
    part_ids: &mut PartIds,
) -> Result<(), KernelError> {
    use crate::sheet_metal as sheet;
    use inventia_protocol::{BendLine, PartInfo, SheetMetalOp, SheetParams};
    let mut new_sheet = |bodies: &mut Vec<Body>, shape: OcctShape, params: SheetParams| -> Result<(), KernelError> {
        let first = bodies.len();
        push_surfaces(bodies, &shape, part_ids)?;
        for b in &mut bodies[first..] {
            b.1 = format!("Sheet {}", b.0);
            info.insert(b.0, PartInfo { sheet: Some(params), ..Default::default() });
        }
        Ok(())
    };
    match &s.op {
        SheetMetalOp::Base { sketch_id, selected_regions, flip, params } => {
            sheet::check(params)?;
            let sk = sheet::sketch(sketches, *sketch_id)?;
            let wire = build_exact_wire_for_regions(sk, selected_regions);
            if wire.is_empty() {
                return Err(no_profile(sk, selected_regions));
            }
            let tags = profile_segment_tags(sk, &wire);
            let depth = if *flip { -params.thickness_mm } else { params.thickness_mm };
            let shape = OcctShape::extrude_wire_named(sk.plane.frame(), &wire, depth, false, ProfileNaming { feature_id: s.id, seg_tags: &tags })?;
            new_sheet(bodies, shape, *params)
        }
        SheetMetalOp::Contour { sketch_id, curve_ids, width_mm, symmetric, flip, params } => {
            let sk = sheet::sketch(sketches, *sketch_id)?;
            let ids = crate::surfacing::sketch_curve_ids(sk, curve_ids)?;
            let shape = sheet::contour(sk, &ids, *width_mm, *symmetric, *flip, params, s.id)?;
            new_sheet(bodies, shape, *params)
        }
        SheetMetalOp::Flange { edges, length_mm, angle_deg, radius_mm, gap_start_mm, gap_end_mm, inside, flip } => {
            let mut refs = edges.clone();
            let hits = crate::refs::resolve_edges(bodies, &mut refs)?.edges;
            if hits.is_empty() {
                return Err(KernelError::Occt("pick the edges to fold walls from".into()));
            }
            for body in bodies.iter_mut() {
                let mine: Vec<&EdgeRef> = hits.iter().filter(|e| e.part_id == body.0).collect();
                if mine.is_empty() {
                    continue;
                }
                let list = mine.iter().map(|e| body.3.sheet_edge(e.local_edge_index)).collect::<Result<Vec<_>, _>>()?;
                let own = info.get(&body.0).and_then(|i| i.sheet);
                let radius_mm = radius_mm.or(own.map(|p| p.radius_mm)).unwrap_or(list[0].thickness_mm);
                let tags: Vec<u64> = mine.iter().map(|e| e.pin.key).collect();
                let wall = sheet::Wall {
                    length_mm: *length_mm, angle_deg: *angle_deg, radius_mm, gaps_mm: [*gap_start_mm, *gap_end_mm], inside: *inside, flip: *flip, id: s.id, tags: &tags,
                };
                let (cuts, adds) = sheet::walls(&list, &wall)?;
                for c in &cuts {
                    body.3 = body.3.combine(c, ExtrudeMode::Remove)?;
                }
                for a in &adds {
                    body.3 = body.3.combine(a, ExtrudeMode::Add)?;
                }
                if let Some(one) = body.3.explode_solids()?.into_iter().next() {
                    body.3 = one;
                }
                let params = SheetParams { thickness_mm: list[0].thickness_mm, radius_mm, k_factor: own.map_or(SheetParams::default().k_factor, |p| p.k_factor) };
                info.entry(body.0).or_default().sheet = Some(params);
            }
            Ok(())
        }
        SheetMetalOp::FlatPattern { part_id, face, k_factor } => {
            // The part the face is on now, if the parts were joined or renumbered.
            let mut face = *face;
            let body = match &mut face {
                Some(f) => crate::refs::resolve_face(bodies, f)?,
                None => &bodies[position(bodies, *part_id)?],
            };
            let own = info.get(&body.0).and_then(|i| i.sheet);
            let k = k_factor.or(own.map(|p| p.k_factor)).unwrap_or(SheetParams::default().k_factor);
            let (flat, bends, thickness_mm) = body.3.unfold(face.map_or(0, |f| f.face_id % 10_000), own.map_or(0.0, |p| p.thickness_mm), k, s.id)?;
            let move_by = sheet::beside(&body.3, &flat);
            let (flat, name, color) = (flat.translate(move_by)?, format!("{} flat pattern", body.1), body.2);
            let id = part_ids.next();
            let shift = |p: [f64; 3]| (DVec3::from_array(p) + move_by).to_array();
            let bends = bends.iter().map(|b| BendLine { start_mm: shift(b.start_mm), end_mm: shift(b.end_mm), ..*b }).collect();
            let params = SheetParams { thickness_mm, radius_mm: own.map_or(0.0, |p| p.radius_mm), k_factor: k };
            info.insert(id, PartInfo { sheet: Some(params), bends, ..Default::default() });
            bodies.push((id, name, color, flat));
            Ok(())
        }
    }
}
