#![forbid(unsafe_code)]
//! Large multi-solid STEP fixtures with KNOWN placements (scale tests / `examples/scale_bench`).
//!
//! Solid `i` is one of three shapes (box, cylinder, square plate with a centered hole) centered
//! at `(x, y)` of a 40-column grid, sitting on `z0 = (i % 7) * 5`. Each solid has a distinct size
//! so the parts of an imported file can be matched to their source without relying on order.

use std::path::Path;

use inventia_kernel::occt_ffi::{OcctShape, OcctWireSegC};
use inventia_kernel::sketch_loops::ExactClassifiedWire;
use inventia_math::{DVec2, DVec3, PlaneFrame3};

/// Ground truth of one generated solid (axis-aligned bounds, mm).
#[derive(Clone, Copy, Debug)]
pub struct ExpectedSolid {
    pub index: usize,
    pub min: DVec3,
    pub max: DVec3,
}

impl ExpectedSolid {
    pub fn center(&self) -> DVec3 {
        (self.min + self.max) * 0.5
    }
    pub fn size(&self) -> DVec3 {
        self.max - self.min
    }
}

const PITCH_MM: f64 = 60.0;

fn rect(half_x: f64, half_y: f64) -> Vec<DVec2> {
    vec![
        DVec2::new(-half_x, -half_y),
        DVec2::new(half_x, -half_y),
        DVec2::new(half_x, half_y),
        DVec2::new(-half_x, half_y),
    ]
}

fn circle_wire(r: f64) -> ExactClassifiedWire {
    ExactClassifiedWire {
        segs: vec![OcctWireSegC { kind: 2, p0: [0.0, 0.0], pmid: [r, 0.0], p1: [0.0, 0.0], c2: [0.0; 2] }],
        wire_seg_offsets: vec![0, 1],
        parent_loop: vec![-1],
    }
}

/// Build solid `i` and its expected bounds.
pub fn make_solid(i: usize) -> Result<(OcctShape, ExpectedSolid), String> {
    make_solid_at(i, DVec3::new((i % 40) as f64 * PITCH_MM, (i / 40) as f64 * PITCH_MM, (i % 7) as f64 * 5.0))
}

/// Solid of kind / size `i` centered at `(o.x, o.y)` standing on `z = o.z`.
pub fn make_solid_at(i: usize, o: DVec3) -> Result<(OcctShape, ExpectedSolid), String> {
    let (x, y, z0) = (o.x, o.y, o.z);
    // Distinct sizes: 0.01 mm steps keep every solid unique (matching by size + position).
    let s = 10.0 + (i % 97) as f64 * 0.2 + (i / 97) as f64 * 0.01;
    let h = 6.0 + (i % 11) as f64;
    let frame = PlaneFrame3 { origin: DVec3::new(x, y, z0), u_axis: DVec3::X, v_axis: DVec3::Y, normal: DVec3::Z };
    let (wire, half) = match i % 3 {
        0 => (inventia_kernel::solid_ops::build_wire_from_polygon_loops(&[rect(s, s * 0.6)]), DVec2::new(s, s * 0.6)),
        1 => (circle_wire(s * 0.8), DVec2::new(s * 0.8, s * 0.8)),
        _ => (inventia_kernel::solid_ops::build_wire_with_circle_hole(&rect(s, s), s * 0.35), DVec2::new(s, s)),
    };
    let shape = OcctShape::extrude_wire(frame, &wire, h, false).map_err(|e| format!("solid {i}: {e}"))?;
    Ok((
        shape,
        ExpectedSolid { index: i, min: DVec3::new(x - half.x, y - half.y, z0), max: DVec3::new(x + half.x, y + half.y, z0 + h) },
    ))
}

/// Write `n` solids as one STEP compound to `path`.
pub fn write_step(path: &Path, n: usize) -> Result<Vec<ExpectedSolid>, String> {
    let mut shapes = Vec::with_capacity(n);
    let mut expected = Vec::with_capacity(n);
    for i in 0..n {
        let (s, e) = make_solid(i)?;
        shapes.push(s);
        expected.push(e);
    }
    let refs: Vec<&OcctShape> = shapes.iter().collect();
    let compound = OcctShape::make_compound(&refs).map_err(|e| e.to_string())?;
    compound.export_step(path).map_err(|e| e.to_string())?;
    Ok(expected)
}

/// Placement error of one imported part against its matched source solid.
#[derive(Clone, Copy, Debug)]
pub struct PlacementError {
    /// Order of the part in the import.
    pub part_index: usize,
    pub source_index: usize,
    /// |center(part) - center(source)| (mm).
    pub center_err_mm: f64,
    /// max |size(part) - size(source)| over the axes (mm).
    pub size_err_mm: f64,
}

/// Match parts (by bounds) to the expected solids: for each part the expected solid with the
/// closest center (grid pitch 60 mm, so any real shift shows up as a center error and, past
/// half a pitch, as a size mismatch). Returns one error per part (part order).
pub fn placement_errors(part_bounds: &[(DVec3, DVec3)], expected: &[ExpectedSolid]) -> Vec<PlacementError> {
    part_bounds
        .iter()
        .enumerate()
        .map(|(pi, (mn, mx))| {
            let c = (*mn + *mx) * 0.5;
            let sz = *mx - *mn;
            let best = expected
                .iter()
                .map(|e| {
                    let ds = (sz - e.size()).abs().max_element();
                    let dc = (c - e.center()).length();
                    (ds, dc, e.index)
                })
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .unwrap_or((f64::INFINITY, f64::INFINITY, usize::MAX));
            PlacementError { part_index: pi, source_index: best.2, center_err_mm: best.1, size_err_mm: best.0 }
        })
        .collect()
}

/// `R = Rz * Ry * Rx` (radians), then translation: the convention of `OcctShape::located`.
fn xform(t: DVec3, r: DVec3, p: DVec3) -> DVec3 {
    let m = glam::DMat3::from_rotation_z(r.z) * glam::DMat3::from_rotation_y(r.y) * glam::DMat3::from_rotation_x(r.x);
    t + m * p
}

/// Assembly-structured STEP: `groups` sub-assemblies (located compounds), each holding
/// `per_group` located occurrences of one of three shared base solids (nested transforms,
/// shared geometry). Returns the expected world center of every occurrence (all solids are
/// centrally symmetric, so center = centroid = AABB center).
pub fn write_step_assembly(path: &Path, groups: usize, per_group: usize) -> Result<Vec<DVec3>, String> {
    let e = |x: inventia_kernel::KernelError| x.to_string();
    let mut bases = Vec::new();
    for k in 0..3 {
        let (s, ex) = make_solid_at(k, DVec3::ZERO)?;
        bases.push((s, ex.center()));
    }
    let mut group_shapes = Vec::new();
    let mut centers = Vec::new();
    for g in 0..groups {
        let outer_t = DVec3::new(g as f64 * 210.0, (g % 3) as f64 * 170.0, (g % 5) as f64 * 12.0);
        let outer_r = DVec3::new(if g % 2 == 1 { std::f64::consts::FRAC_PI_2 } else { 0.0 }, 0.0, (g as f64 * 10.0).to_radians());
        let mut occ = Vec::new();
        for k in 0..per_group {
            let (base, c) = &bases[(g + k) % 3];
            let inner_t = DVec3::new(k as f64 * 45.0, (k % 2) as f64 * 30.0, 0.0);
            let inner_r = DVec3::new(0.0, 0.0, (k as f64 * 30.0).to_radians());
            occ.push(base.located(inner_t, inner_r).map_err(e)?);
            centers.push(xform(outer_t, outer_r, xform(inner_t, inner_r, *c)));
        }
        let refs: Vec<&OcctShape> = occ.iter().collect();
        let sub = OcctShape::make_compound(&refs).map_err(e)?;
        group_shapes.push(sub.located(outer_t, outer_r).map_err(e)?);
    }
    let refs: Vec<&OcctShape> = group_shapes.iter().collect();
    OcctShape::make_compound(&refs).map_err(e)?.export_step(path).map_err(e)?;
    Ok(centers)
}
