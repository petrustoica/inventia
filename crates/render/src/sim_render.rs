//! Simulation result display: colour-mapped (optionally deformed) result meshes and
//! fixture / load glyphs, built as a [`BuiltGpuGeometry`] for the existing overlay pipelines.
//!
//! No new GPU layouts: result triangles are ordinary `GpuMeshVertex` (48 B) opaque overlay
//! triangles whose `color` carries the colour map, glyphs are `GpuLineVertex` (32 B) lines and
//! `GpuPointSprite` markers. Upload the geometry with
//! [`crate::CadViewportRenderer::upload_dynamic_overlay`] (merge it into the rest of the
//! overlay with [`BuiltGpuGeometry::append`]).
//!
//! Coordinates are the study's source coordinates (Part Studio part space / assembly world),
//! which is world space in the viewport: no transform is applied.

use inventia_math::{Aabb3, GpuMeshVertex, Vec3};
use inventia_protocol::{
    SimBodyResult, SimFaceRef, SimFixtureKind, SimForceDirection, SimLoadKind, SimMeshPreview, SimulationDef,
};

use crate::scene_builder::{BuiltGpuGeometry, point_sprite, push_line};

/// Overlay `face_id` of result triangles: lit, section-clipped (`< 900_000`), never a real
/// sketch / preview id (section caps use `899_999`).
pub const SIM_RESULT_FACE_ID: u32 = 899_998;

/// Fixture glyph colour (green).
pub const SIM_FIXTURE_COLOR: [f32; 4] = [0.10, 0.78, 0.32, 1.0];
/// Force / pressure / gravity arrow colour (magenta: distinct from every colour-map hue).
pub const SIM_LOAD_COLOR: [f32; 4] = [0.92, 0.18, 0.86, 1.0];
/// Mesh edge colour when [`SimDisplay::show_mesh_edges`] is on.
pub const SIM_MESH_EDGE_COLOR: [f32; 4] = [0.08, 0.09, 0.11, 1.0];

/// The scalar shown by the colour map.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SimQuantity {
    /// Von Mises stress averaged to the nodes (smooth), MPa.
    #[default]
    VonMises,
    /// Von Mises stress per volume element (one colour per surface triangle), MPa.
    VonMisesElement,
    /// Displacement magnitude, mm.
    Displacement,
}

impl SimQuantity {
    pub fn unit(self) -> &'static str {
        match self {
            Self::VonMises | Self::VonMisesElement => "MPa",
            Self::Displacement => "mm",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::VonMises => "Von Mises stress",
            Self::VonMisesElement => "Von Mises stress (element)",
            Self::Displacement => "Displacement",
        }
    }
}

/// Colour map `t in [0, 1]` (clamped; NaN = 0): blue -> cyan -> green -> yellow -> red.
pub fn sim_colormap(t: f32) -> [f32; 4] {
    const STOPS: [[f32; 3]; 5] = [[0.0, 0.0, 1.0], [0.0, 1.0, 1.0], [0.0, 1.0, 0.0], [1.0, 1.0, 0.0], [1.0, 0.0, 0.0]];
    let t = if t.is_nan() { 0.0 } else { t.clamp(0.0, 1.0) };
    let x = t * (STOPS.len() - 1) as f32;
    let i = (x.floor() as usize).min(STOPS.len() - 2);
    let f = x - i as f32;
    let (a, b) = (STOPS[i], STOPS[i + 1]);
    [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, a[2] + (b[2] - a[2]) * f, 1.0]
}

/// Value range of the colour map, for the client's legend.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimLegend {
    pub quantity: SimQuantity,
    pub min: f32,
    pub max: f32,
}

impl SimLegend {
    pub fn unit(&self) -> &'static str {
        self.quantity.unit()
    }

    /// `value` mapped to `[0, 1]` (clamped; 0 when the range is empty).
    pub fn normalized(&self, value: f32) -> f32 {
        let span = self.max - self.min;
        if !(span > 0.0) || !value.is_finite() {
            return 0.0;
        }
        ((value - self.min) / span).clamp(0.0, 1.0)
    }

    pub fn color_at(&self, value: f32) -> [f32; 4] {
        sim_colormap(self.normalized(value))
    }

    /// `n >= 2` evenly spaced `(value, colour)` legend stops from `min` to `max`.
    pub fn ticks(&self, n: usize) -> Vec<(f32, [f32; 4])> {
        let n = n.max(2);
        (0..n)
            .map(|i| {
                let t = i as f32 / (n - 1) as f32;
                (self.min + (self.max - self.min) * t, sim_colormap(t))
            })
            .collect()
    }
}

/// How to draw results.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimDisplay {
    pub quantity: SimQuantity,
    /// Positions drawn at `node + deformation_scale * displacement` (0 = undeformed, 1 = true
    /// scale; see [`auto_deformation_scale`]).
    pub deformation_scale: f32,
    /// Fixed legend range `(min, max)`; `None` = the range of the values ([`sim_legend`]).
    pub range: Option<(f32, f32)>,
    /// Draw the surface triangle edges of the mesh.
    pub show_mesh_edges: bool,
}

impl Default for SimDisplay {
    fn default() -> Self {
        Self { quantity: SimQuantity::VonMises, deformation_scale: 0.0, range: None, show_mesh_edges: false }
    }
}

fn disp_len(d: &[f32; 3]) -> f32 {
    Vec3::from_array(*d).length()
}

/// Per-node value of a nodal quantity (`None` for per-element quantities).
fn node_value(body: &SimBodyResult, q: SimQuantity, node: usize) -> Option<f32> {
    match q {
        SimQuantity::VonMises => body.node_von_mises_mpa.get(node).copied(),
        SimQuantity::Displacement => body.node_displacements_mm.get(node).map(disp_len),
        SimQuantity::VonMisesElement => None,
    }
}

/// The values shown by the colour map of one body (only those on drawn surface triangles for
/// the element quantity).
fn shown_values(body: &SimBodyResult, q: SimQuantity) -> Box<dyn Iterator<Item = f32> + '_> {
    match q {
        SimQuantity::VonMises => Box::new(body.node_von_mises_mpa.iter().copied()),
        SimQuantity::Displacement => Box::new(body.node_displacements_mm.iter().map(disp_len)),
        SimQuantity::VonMisesElement => {
            Box::new(body.surface_triangle_elements.iter().filter_map(|&e| body.element_von_mises_mpa.get(e as usize).copied()))
        }
    }
}

/// Auto legend: min / max of the quantity over every body (finite values only; `0..0` when
/// there are none).
pub fn sim_legend(bodies: &[SimBodyResult], quantity: SimQuantity) -> SimLegend {
    let (mut min, mut max) = (f32::INFINITY, f32::NEG_INFINITY);
    for v in bodies.iter().flat_map(|b| shown_values(b, quantity)).filter(|v| v.is_finite()) {
        min = min.min(v);
        max = max.max(v);
    }
    if min > max {
        (min, max) = (0.0, 0.0);
    }
    SimLegend { quantity, min, max }
}

fn deformed(body: &SimBodyResult, node: usize, scale: f32) -> Vec3 {
    let p = body.node_positions_mm.get(node).map_or(Vec3::ZERO, |p| Vec3::from_array(*p));
    let d = body.node_displacements_mm.get(node).map_or(Vec3::ZERO, |d| Vec3::from_array(*d));
    if scale == 0.0 { p } else { p + d * scale }
}

/// World bounds of the (deformed) result nodes of every body.
pub fn sim_results_bounds(bodies: &[SimBodyResult], deformation_scale: f32) -> Option<Aabb3> {
    let b = Aabb3::from_points(
        bodies.iter().flat_map(|body| (0..body.node_positions_mm.len()).map(move |i| deformed(body, i, deformation_scale))).filter(|p| p.is_finite()),
    );
    b.is_valid().then_some(b)
}

/// Deformation scale that shows the largest displacement at 5 % of the undeformed model's
/// diagonal (1.0 when nothing moves or there is no model).
pub fn auto_deformation_scale(bodies: &[SimBodyResult]) -> f32 {
    let max_disp = bodies.iter().flat_map(|b| b.node_displacements_mm.iter().map(disp_len)).filter(|d| d.is_finite()).fold(0.0f32, f32::max);
    let diag = sim_results_bounds(bodies, 0.0).map_or(0.0, |b| b.extents().length());
    if max_disp > 0.0 && diag > 0.0 { 0.05 * diag / max_disp } else { 1.0 }
}

fn triangle_normal(a: Vec3, b: Vec3, c: Vec3) -> Vec3 {
    let n = (b - a).cross(c - a);
    if n.length_squared() > 0.0 { n.normalize() } else { Vec3::Z }
}

/// Colour-mapped result mesh of every body (flat-shaded triangles, per-vertex colours) and the
/// legend it was coloured with. Triangles with an out-of-range index are skipped.
pub fn build_sim_result_geometry(bodies: &[SimBodyResult], display: &SimDisplay) -> (BuiltGpuGeometry, SimLegend) {
    let legend = match display.range {
        Some((min, max)) => SimLegend { quantity: display.quantity, min, max },
        None => sim_legend(bodies, display.quantity),
    };
    let mut out = BuiltGpuGeometry::default();
    let face_bits = f32::from_bits(SIM_RESULT_FACE_ID);
    for body in bodies {
        let n_nodes = body.node_positions_mm.len();
        let mut edges: Vec<(u32, u32)> = Vec::new();
        for (ti, tri) in body.surface_triangles.iter().enumerate() {
            if tri.iter().any(|&i| i as usize >= n_nodes) {
                continue;
            }
            let p = tri.map(|i| deformed(body, i as usize, display.deformation_scale));
            let n = triangle_normal(p[0], p[1], p[2]);
            let values = corner_values(body, ti, *tri, display.quantity);
            let base = out.opaque_verts.len() as u32;
            for k in 0..3 {
                let t = legend.normalized(values[k]);
                out.opaque_verts.push(GpuMeshVertex {
                    pos_field: [p[k].x, p[k].y, p[k].z, t],
                    normal_face: [n.x, n.y, n.z, face_bits],
                    color: sim_colormap(t),
                });
            }
            out.opaque_indices.extend_from_slice(&[base, base + 1, base + 2]);
            if display.show_mesh_edges {
                for (a, b) in [(tri[0], tri[1]), (tri[1], tri[2]), (tri[2], tri[0])] {
                    edges.push((a.min(b), a.max(b)));
                }
            }
        }
        edges.sort_unstable();
        edges.dedup();
        for (a, b) in edges {
            let (pa, pb) = (deformed(body, a as usize, display.deformation_scale), deformed(body, b as usize, display.deformation_scale));
            push_line(&mut out.line_verts, pa.to_array(), pb.to_array(), 0, SIM_MESH_EDGE_COLOR);
        }
    }
    (out, legend)
}

/// The colour-mapped value at the three corners of surface triangle `ti` (`tri` = its node
/// indices): nodal quantities per node, element von Mises the triangle's element value at
/// every corner (also the fallback for a missing node value; 0 without an element).
fn corner_values(body: &SimBodyResult, ti: usize, tri: [u32; 3], q: SimQuantity) -> [f32; 3] {
    let element_value =
        body.surface_triangle_elements.get(ti).and_then(|&e| body.element_von_mises_mpa.get(e as usize)).copied().unwrap_or(0.0);
    tri.map(|i| node_value(body, q, i as usize).unwrap_or(element_value))
}

/// Value of `quantity` at a point of surface triangle `triangle` of `body` given by its
/// `barycentrics` (weights of the triangle's three nodes, in `surface_triangles` order; they
/// are normalised to sum 1). Nodal quantities (von Mises, displacement magnitude) are
/// interpolated between the node values; element von Mises is constant over the triangle.
/// Exactly the values [`build_sim_result_geometry`] colours at the vertices. `None` for an
/// out-of-range triangle / node or degenerate weights.
pub fn sim_value_at(body: &SimBodyResult, triangle: usize, barycentrics: [f32; 3], quantity: SimQuantity) -> Option<f32> {
    let tri = *body.surface_triangles.get(triangle)?;
    if tri.iter().any(|&i| i as usize >= body.node_positions_mm.len()) {
        return None;
    }
    let sum: f32 = barycentrics.iter().sum();
    if !(sum.abs() > 1e-12) || !sum.is_finite() {
        return None;
    }
    let values = corner_values(body, triangle, tri, quantity);
    if quantity == SimQuantity::VonMisesElement {
        return Some(values[0]);
    }
    Some((0..3).map(|k| values[k] * barycentrics[k] / sum).sum())
}

/// Neutral colour of the mesh preview faces.
pub const SIM_MESH_PREVIEW_COLOR: [f32; 4] = [0.70, 0.73, 0.77, 1.0];

/// The study mesh before solving: every body's boundary triangles as neutral
/// ([`SIM_MESH_PREVIEW_COLOR`]), lit, section-clipped opaque overlay triangles
/// (`face_id = SIM_RESULT_FACE_ID`) and its element edges as [`SIM_MESH_EDGE_COLOR`] lines,
/// at the undeformed node positions. Triangles / edges with out-of-range indices are skipped.
pub fn build_sim_mesh_preview_geometry(preview: &SimMeshPreview) -> BuiltGpuGeometry {
    let mut out = BuiltGpuGeometry::default();
    let face_bits = f32::from_bits(SIM_RESULT_FACE_ID);
    for body in &preview.bodies {
        let nodes = &body.node_positions_mm;
        let node = |i: u32| nodes.get(i as usize).map(|p| Vec3::from_array(*p));
        for tri in &body.display_triangles {
            let (Some(a), Some(b), Some(c)) = (node(tri[0]), node(tri[1]), node(tri[2])) else { continue };
            let n = triangle_normal(a, b, c);
            let base = out.opaque_verts.len() as u32;
            for p in [a, b, c] {
                out.opaque_verts.push(GpuMeshVertex {
                    pos_field: [p.x, p.y, p.z, 0.0],
                    normal_face: [n.x, n.y, n.z, face_bits],
                    color: SIM_MESH_PREVIEW_COLOR,
                });
            }
            out.opaque_indices.extend_from_slice(&[base, base + 1, base + 2]);
        }
        for e in &body.element_edges {
            if let (Some(a), Some(b)) = (node(e[0]), node(e[1])) {
                push_line(&mut out.line_verts, a.to_array(), b.to_array(), 0, SIM_MESH_EDGE_COLOR);
            }
        }
    }
    out
}

/// Triangles of one study face, outward winding (`(b - a) x (c - a)` points out of the body).
pub type SimFaceTriangles = Vec<[Vec3; 3]>;

/// Face lookup over result meshes (via `surface_triangle_face_ids`), deformed like the result
/// mesh so glyphs stay on the drawn surface.
pub fn sim_result_face_triangles(bodies: &[SimBodyResult], deformation_scale: f32) -> impl Fn(&SimFaceRef) -> SimFaceTriangles + '_ {
    move |face: &SimFaceRef| {
        let mut out = Vec::new();
        for body in bodies.iter().filter(|b| b.body == face.body) {
            let n = body.node_positions_mm.len();
            for (tri, fid) in body.surface_triangles.iter().zip(&body.surface_triangle_face_ids) {
                if *fid == face.face_id && tri.iter().all(|&i| (i as usize) < n) {
                    out.push(tri.map(|i| deformed(body, i as usize, deformation_scale)));
                }
            }
        }
        out
    }
}

/// Glyph sizing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimGlyphParams {
    /// Arrow / anchor length, mm (e.g. 6 % of the model diagonal).
    pub glyph_size_mm: f32,
    /// At most this many glyphs per face (spread over the face, at least one glyph size apart).
    pub max_glyphs_per_face: usize,
    /// Where the gravity arrow starts (e.g. the model centre); `None` = no gravity glyph.
    pub gravity_anchor: Option<Vec3>,
}

impl SimGlyphParams {
    /// Sized from the model bounds: 6 % of the diagonal, 12 glyphs per face, gravity at the centre.
    pub fn for_bounds(bounds: Aabb3) -> Self {
        Self { glyph_size_mm: (0.06 * bounds.extents().length()).max(1e-3), max_glyphs_per_face: 12, gravity_anchor: Some(bounds.center()) }
    }
}

/// Glyph sites on the faces: triangle centroids with outward normals, greedily thinned to be
/// at least `spacing` apart, at most `max` sites.
fn glyph_sites(tris: &[[Vec3; 3]], spacing: f32, max: usize) -> Vec<(Vec3, Vec3)> {
    let mut sites: Vec<(Vec3, Vec3)> = Vec::new();
    let spacing2 = spacing * spacing;
    for t in tris {
        if sites.len() >= max {
            break;
        }
        let area2 = (t[1] - t[0]).cross(t[2] - t[0]).length_squared();
        if !(area2 > 0.0) {
            continue;
        }
        let c = (t[0] + t[1] + t[2]) / 3.0;
        if !c.is_finite() || sites.iter().any(|(s, _)| s.distance_squared(c) < spacing2) {
            continue;
        }
        sites.push((c, triangle_normal(t[0], t[1], t[2])));
    }
    if sites.is_empty() {
        // Faces smaller than the spacing still get one glyph.
        if let Some(t) = tris.iter().find(|t| (t[1] - t[0]).cross(t[2] - t[0]).length_squared() > 0.0) {
            sites.push(((t[0] + t[1] + t[2]) / 3.0, triangle_normal(t[0], t[1], t[2])));
        }
    }
    sites
}

/// A unit vector perpendicular to `n`.
fn perpendicular(n: Vec3) -> Vec3 {
    let helper = if n.x.abs() < 0.9 { Vec3::X } else { Vec3::Y };
    n.cross(helper).normalize_or_zero()
}

fn line(out: &mut BuiltGpuGeometry, a: Vec3, b: Vec3, color: [f32; 4]) {
    push_line(&mut out.line_verts, a.to_array(), b.to_array(), 0, color);
}

/// Arrow from `tail` to `tip` (shaft + four head barbs).
fn arrow(out: &mut BuiltGpuGeometry, tail: Vec3, tip: Vec3, color: [f32; 4]) {
    let d = tip - tail;
    let len = d.length();
    if !(len > 0.0) {
        return;
    }
    let dir = d / len;
    let (u, v) = {
        let u = perpendicular(dir);
        (u, dir.cross(u))
    };
    line(out, tail, tip, color);
    let head = len * 0.3;
    let back = tip - dir * head;
    for side in [u, -u, v, -v] {
        line(out, tip, back + side * head * 0.4, color);
    }
}

fn circle(out: &mut BuiltGpuGeometry, center: Vec3, u: Vec3, v: Vec3, r: f32, color: [f32; 4]) {
    const SEG: usize = 12;
    let at = |i: usize| {
        let a = i as f32 / SEG as f32 * std::f32::consts::TAU;
        center + (u * a.cos() + v * a.sin()) * r
    };
    for i in 0..SEG {
        line(out, at(i), at(i + 1), color);
    }
}

/// Ground symbol on a fixed face: stem along the outward normal, a base bar and hatch ticks.
fn anchor_glyph(out: &mut BuiltGpuGeometry, p: Vec3, n: Vec3, s: f32, color: [f32; 4]) {
    let t = perpendicular(n);
    let top = p + n * (0.6 * s);
    line(out, p, top, color);
    line(out, top - t * (0.35 * s), top + t * (0.35 * s), color);
    for k in [-0.3f32, -0.1, 0.1, 0.3] {
        let a = top + t * (k * s);
        line(out, a, a + n * (0.2 * s) + t * (0.12 * s), color);
    }
}

/// Fixture and load glyphs of a study, as overlay lines / point markers.
///
/// - Fixed: ground symbols (stem, base bar, hatch). Pinned: stem + hinge circle. Roller:
///   stem + two wheels on a base bar. Prescribed displacement: arrows along the displacement
///   (free components = 0; a fully zero displacement is drawn as Fixed).
/// - Force / pressure: arrows on each face site; a push (into the body) ends on the surface,
///   a pull starts on it. Gravity: one arrow of twice the glyph size from
///   [`SimGlyphParams::gravity_anchor`] plus a marker.
///
/// `face_triangles` returns the triangles of a study face with outward winding
/// ([`sim_result_face_triangles`] after a run, or B-rep triangles during setup).
pub fn build_sim_boundary_glyphs(def: &SimulationDef, face_triangles: &dyn Fn(&SimFaceRef) -> SimFaceTriangles, params: &SimGlyphParams) -> BuiltGpuGeometry {
    let mut out = BuiltGpuGeometry::default();
    let s = params.glyph_size_mm.max(1e-6);
    let max = params.max_glyphs_per_face.max(1);
    let sites_of = |faces: &[SimFaceRef]| -> Vec<(Vec3, Vec3)> { faces.iter().flat_map(|f| glyph_sites(&face_triangles(f), s, max)).collect() };

    for fixture in &def.fixtures {
        let c = SIM_FIXTURE_COLOR;
        for (p, n) in sites_of(&fixture.faces) {
            match fixture.kind {
                SimFixtureKind::Fixed => anchor_glyph(&mut out, p, n, s, c),
                SimFixtureKind::Pinned => {
                    let t = perpendicular(n);
                    let top = p + n * (0.45 * s);
                    line(&mut out, p, top, c);
                    circle(&mut out, top + n * (0.15 * s), t, n, 0.15 * s, c);
                }
                SimFixtureKind::Roller => {
                    let t = perpendicular(n);
                    let r = 0.12 * s;
                    for k in [-0.18f32, 0.18] {
                        circle(&mut out, p + n * r + t * (k * s), t, n, r, c);
                    }
                    let base = p + n * (2.0 * r);
                    line(&mut out, base - t * (0.35 * s), base + t * (0.35 * s), c);
                }
                SimFixtureKind::PrescribedDisplacement { displacement_mm } => {
                    let d = Vec3::new(
                        displacement_mm[0].unwrap_or(0.0) as f32,
                        displacement_mm[1].unwrap_or(0.0) as f32,
                        displacement_mm[2].unwrap_or(0.0) as f32,
                    );
                    match d.try_normalize() {
                        Some(dir) => arrow(&mut out, p, p + dir * s, c),
                        None => anchor_glyph(&mut out, p, n, s, c),
                    }
                }
            }
        }
    }

    for load in &def.loads {
        let c = SIM_LOAD_COLOR;
        match &load.kind {
            SimLoadKind::Force { faces, direction, magnitude_n } => {
                let sign = if *magnitude_n < 0.0 { -1.0 } else { 1.0 };
                for (p, n) in sites_of(faces) {
                    let dir = match direction {
                        SimForceDirection::Vector { dir } => Vec3::new(dir[0] as f32, dir[1] as f32, dir[2] as f32).normalize_or_zero(),
                        SimForceDirection::Normal => -n,
                    } * sign;
                    face_arrow(&mut out, p, n, dir, s, c);
                }
            }
            SimLoadKind::Pressure { faces, pressure_mpa } => {
                let sign = if *pressure_mpa < 0.0 { -1.0 } else { 1.0 };
                for (p, n) in sites_of(faces) {
                    face_arrow(&mut out, p, n, -n * sign, s, c);
                }
            }
            SimLoadKind::Gravity { acceleration_mm_s2 } => {
                let g = Vec3::new(acceleration_mm_s2[0] as f32, acceleration_mm_s2[1] as f32, acceleration_mm_s2[2] as f32);
                if let (Some(anchor), Some(dir)) = (params.gravity_anchor, g.try_normalize()) {
                    arrow(&mut out, anchor, anchor + dir * (2.0 * s), c);
                    out.points.push(point_sprite(anchor.to_array(), 4.0, c));
                }
            }
        }
    }
    out
}

/// Load arrow on a face site: a push (into the body, `dir . n <= 0`) ends on the surface, a
/// pull starts on it.
fn face_arrow(out: &mut BuiltGpuGeometry, p: Vec3, n: Vec3, dir: Vec3, s: f32, color: [f32; 4]) {
    if dir == Vec3::ZERO {
        return;
    }
    if dir.dot(n) <= 0.0 {
        arrow(out, p - dir * s, p, color);
    } else {
        arrow(out, p, p + dir * s, color);
    }
}
