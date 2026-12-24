#![forbid(unsafe_code)]

use egui::{Align2, Area, Color32, FontId, Pos2, Sense, Stroke, Vec2 as EVec2, vec2};
use inventia_math::{Aabb3, Vec2, Vec3};
use inventia_render::OrbitCamera;

struct CubeFace {
    normal: Vec3,
    verts: Vec<Vec3>,
    label: Option<&'static str>,
}

#[inline(always)]
fn v(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3::new(x, y, z)
}

fn build_chamfered_cube() -> Vec<CubeFace> {
    let s = 0.60_f32;
    let mut faces = Vec::with_capacity(26);

    // 6 Main square faces
    faces.push(CubeFace { normal: v(0.0, 0.0, 1.0), verts: vec![v(-s, -s, 1.0), v(s, -s, 1.0), v(s, s, 1.0), v(-s, s, 1.0)], label: Some("TOP") });
    faces.push(CubeFace { normal: v(0.0, 0.0, -1.0), verts: vec![v(-s, s, -1.0), v(s, s, -1.0), v(s, -s, -1.0), v(-s, -s, -1.0)], label: Some("BTM") });
    faces.push(CubeFace { normal: v(0.0, -1.0, 0.0), verts: vec![v(-s, -1.0, -s), v(s, -1.0, -s), v(s, -1.0, s), v(-s, -1.0, s)], label: Some("FRONT") });
    faces.push(CubeFace { normal: v(0.0, 1.0, 0.0), verts: vec![v(s, 1.0, -s), v(-s, 1.0, -s), v(-s, 1.0, s), v(s, 1.0, s)], label: Some("BACK") });
    faces.push(CubeFace { normal: v(1.0, 0.0, 0.0), verts: vec![v(1.0, -s, -s), v(1.0, s, -s), v(1.0, s, s), v(1.0, -s, s)], label: Some("RIGHT") });
    faces.push(CubeFace { normal: v(-1.0, 0.0, 0.0), verts: vec![v(-1.0, s, -s), v(-1.0, -s, -s), v(-1.0, -s, s), v(-1.0, s, s)], label: Some("LEFT") });

    // 12 Chamfered edge faces
    let edges = [
        (v(0.0, -1.0, 1.0), vec![v(-s, -s, 1.0), v(s, -s, 1.0), v(s, -1.0, s), v(-s, -1.0, s)]),
        (v(0.0, 1.0, 1.0), vec![v(s, s, 1.0), v(-s, s, 1.0), v(-s, 1.0, s), v(s, 1.0, s)]),
        (v(1.0, 0.0, 1.0), vec![v(s, -s, 1.0), v(s, s, 1.0), v(1.0, s, s), v(1.0, -s, s)]),
        (v(-1.0, 0.0, 1.0), vec![v(-s, s, 1.0), v(-s, -s, 1.0), v(-1.0, -s, s), v(-1.0, s, s)]),
        (v(0.0, -1.0, -1.0), vec![v(s, -s, -1.0), v(-s, -s, -1.0), v(-s, -1.0, -s), v(s, -1.0, -s)]),
        (v(0.0, 1.0, -1.0), vec![v(-s, s, -1.0), v(s, s, -1.0), v(s, 1.0, -s), v(-s, 1.0, -s)]),
        (v(1.0, 0.0, -1.0), vec![v(s, s, -1.0), v(s, -s, -1.0), v(1.0, -s, -s), v(1.0, s, -s)]),
        (v(-1.0, 0.0, -1.0), vec![v(-s, -s, -1.0), v(-s, s, -1.0), v(-1.0, s, -s), v(-1.0, -s, -s)]),
        (v(1.0, -1.0, 0.0), vec![v(s, -1.0, -s), v(1.0, -s, -s), v(1.0, -s, s), v(s, -1.0, s)]),
        (v(-1.0, -1.0, 0.0), vec![v(-1.0, -s, -s), v(-s, -1.0, -s), v(-s, -1.0, s), v(-1.0, -s, s)]),
        (v(1.0, 1.0, 0.0), vec![v(1.0, s, -s), v(s, 1.0, -s), v(s, 1.0, s), v(1.0, s, s)]),
        (v(-1.0, 1.0, 0.0), vec![v(-s, 1.0, -s), v(-1.0, s, -s), v(-1.0, s, s), v(-s, 1.0, s)]),
    ];
    for (n, verts) in edges {
        faces.push(CubeFace { normal: n.normalize(), verts, label: None });
    }

    // 8 Corner chamfer faces
    for &cx in &[-1.0_f32, 1.0] {
        for &cy in &[-1.0_f32, 1.0] {
            for &cz in &[-1.0_f32, 1.0] {
                let n = v(cx, cy, cz).normalize();
                faces.push(CubeFace {
                    normal: n,
                    verts: vec![v(cx, cy * s, cz * s), v(cx * s, cy, cz * s), v(cx * s, cy * s, cz)],
                    label: None,
                });
            }
        }
    }

    for f in &mut faces {
        let cross = (f.verts[1] - f.verts[0]).cross(f.verts[2] - f.verts[0]);
        if cross.dot(f.normal) < 0.0 {
            f.verts.reverse();
        }
    }
    faces
}

fn point_in_convex_poly(p: Pos2, poly: &[Pos2]) -> bool {
    if poly.len() < 3 { return false; }
    let mut sign = 0.0_f32;
    for i in 0..poly.len() {
        let (p1, p2) = (poly[i], poly[(i + 1) % poly.len()]);
        let cross = (p.x - p1.x) * (p2.y - p1.y) - (p.y - p1.y) * (p2.x - p1.x);
        if cross.abs() > 1e-4 {
            if sign == 0.0 { sign = cross.signum(); }
            else if cross.signum() != sign { return false; }
        }
    }
    true
}

/// Faces smaller than this on screen (px^2) are not drawn or hit (edge-on slivers).
pub const MIN_FACE_AREA_PX2: f32 = 6.0;
/// Faces thinner than this on screen (px, area / longest side) are not drawn or hit.
const MIN_FACE_WIDTH_PX: f32 = 1.5;

/// `false` for a face that projects to a sliver: too small or too thin to draw or click
/// (near edge-on corner triangles; their mitered outline used to shoot far past the cube).
fn face_is_drawable(poly: &[Pos2]) -> bool {
    let area = polygon_area(poly);
    let longest = (0..poly.len()).map(|i| (poly[(i + 1) % poly.len()] - poly[i]).length()).fold(0.0_f32, f32::max);
    area >= MIN_FACE_AREA_PX2 && area / longest.max(1e-6) >= MIN_FACE_WIDTH_PX * 0.5
}

/// Area of a simple polygon (px^2).
pub fn polygon_area(poly: &[Pos2]) -> f32 {
    let mut twice = 0.0_f32;
    for i in 0..poly.len() {
        let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
        twice += a.x * b.y - b.x * a.y;
    }
    0.5 * twice.abs()
}

/// Half size of the cube on screen (points).
const CUBE_RADIUS_PX: f32 = 38.0;

/// One visible cube face projected to the screen.
#[derive(Clone, Debug)]
pub struct ProjFace {
    pub normal: Vec3,
    pub poly: Vec<Pos2>,
    pub depth: f32,
    pub label: Option<&'static str>,
    /// `normal . eye direction` (1 = facing the camera, 0 = edge-on).
    pub n_dot: f32,
}

/// The cube faces seen from the camera basis `(right, up, d_eye)`, projected around `center`
/// and sorted back to front.
pub fn project_cube(right: Vec3, up: Vec3, d_eye: Vec3, center: Pos2, radius_px: f32) -> Vec<ProjFace> {
    let mut visible: Vec<ProjFace> = Vec::new();
    for f in build_chamfered_cube() {
        let n_dot = f.normal.dot(d_eye);
        if n_dot <= 0.02 {
            continue;
        }
        let mut poly = Vec::with_capacity(f.verts.len());
        let mut sum_depth = 0.0_f32;
        for &vert in &f.verts {
            poly.push(Pos2::new(center.x + vert.dot(right) * radius_px, center.y - vert.dot(up) * radius_px));
            sum_depth += vert.dot(d_eye);
        }
        if !face_is_drawable(&poly) {
            continue;
        }
        visible.push(ProjFace { normal: f.normal, depth: sum_depth / f.verts.len() as f32, poly, label: f.label, n_dot });
    }
    visible.sort_by(|a, b| a.depth.partial_cmp(&b.depth).unwrap_or(std::cmp::Ordering::Equal));
    visible
}

/// The front-most face under `pos`.
pub fn hovered_face(faces: &[ProjFace], pos: Pos2) -> Option<usize> {
    (0..faces.len()).rev().find(|&i| point_in_convex_poly(pos, &faces[i].poly))
}

/// Fill and outline shapes of the projected faces (labels are drawn separately).
pub fn cube_shapes(faces: &[ProjFace], hovered: Option<usize>) -> Vec<egui::Shape> {
    let light = v(0.3, -0.6, 0.7).normalize();
    let mut shapes = Vec::new();
    for (i, pf) in faces.iter().enumerate() {
        let is_hov = hovered == Some(i);
        let ndl = pf.normal.dot(light).max(0.0);
        let fill = if is_hov {
            Color32::from_rgb(72, 168, 248)
        } else {
            let base = (205.0 + ndl * 40.0).clamp(0.0, 255.0) as u8;
            Color32::from_rgb(base, base, (base as f32 * 1.02).min(255.0) as u8)
        };
        let stroke = Stroke::new(1.0_f32, if is_hov { Color32::from_rgb(20, 90, 180) } else { Color32::from_rgb(110, 120, 135) });
        // Fill as a plain triangle fan (no anti-alias feathering) and the outline as separate
        // segments: a stroked / feathered polygon offsets its corners along mitered normals,
        // which shoot far out on the sharp corners of thin faces.
        let mut mesh = egui::epaint::Mesh::default();
        for &p in &pf.poly {
            mesh.colored_vertex(p, fill);
        }
        for k in 1..pf.poly.len().saturating_sub(1) as u32 {
            mesh.add_triangle(0, k, k + 1);
        }
        shapes.push(egui::Shape::mesh(mesh));
        for k in 0..pf.poly.len() {
            shapes.push(egui::Shape::line_segment([pf.poly[k], pf.poly[(k + 1) % pf.poly.len()]], stroke));
        }
    }
    shapes
}

/// Gap between the view cube and the top-right corner of the 3D viewport (points).
pub const VIEW_CUBE_MARGIN: f32 = 10.0;

/// Draws the view cube in the top-right corner of `viewport`, the visible 3D viewport rect
/// (`ctx.available_rect()` after the top bar, status bar and side panels), so a wrapped,
/// taller top bar or a side panel never ends up under it.
pub fn draw_view_cube(
    ctx: &egui::Context,
    camera: &mut OrbitCamera,
    scene_bounds: Option<Aabb3>,
    region: crate::view_fit::ViewportRegion,
) -> bool {
    let mut interacted = false;
    let viewport = region.viewport;

    Area::new("inventia_view_cube".into())
        .pivot(Align2::RIGHT_TOP)
        .fixed_pos(egui::pos2(viewport.right() - VIEW_CUBE_MARGIN, viewport.top() + VIEW_CUBE_MARGIN))
        .constrain_to(viewport)
        .show(ctx, |ui| {
            ui.vertical(|ui| {
                let (rect, resp) = ui.allocate_exact_size(vec2(124.0, 124.0), Sense::click_and_drag());
                if resp.hovered() || resp.dragged() || resp.clicked() { interacted = true; }

                let center = rect.center() - vec2(0.0, 4.0);
                let (right, up, d_eye) = camera.basis();
                let visible = project_cube(right, up, d_eye, center, CUBE_RADIUS_PX);
                let pointer_pos = ctx.input(|i| i.pointer.hover_pos());
                let hovered_idx = pointer_pos.and_then(|pos| hovered_face(&visible, pos));

                let painter = ui.painter_at(rect);
                for shape in cube_shapes(&visible, hovered_idx) {
                    painter.add(shape);
                }
                for (i, pf) in visible.iter().enumerate() {
                    if let Some(lbl) = pf.label
                        && pf.n_dot > 0.35
                    {
                        let (mut cx, mut cy) = (0.0_f32, 0.0_f32);
                        for p in &pf.poly { cx += p.x; cy += p.y; }
                        let lpos = Pos2::new(cx / pf.poly.len() as f32, cy / pf.poly.len() as f32);
                        let col = if hovered_idx == Some(i) { Color32::from_rgb(10, 25, 50) } else { Color32::from_rgb(35, 45, 60) };
                        painter.text(lpos, Align2::CENTER_CENTER, lbl, FontId::proportional(9.0), col);
                    }
                }

                // Mini coordinate triad
                let triad_origin = Pos2::new(rect.left() + 16.0, rect.bottom() - 16.0);
                for (axis, color, name) in [(Vec3::X, Color32::from_rgb(230, 50, 50), "X"), (Vec3::Y, Color32::from_rgb(40, 180, 70), "Y"), (Vec3::Z, Color32::from_rgb(50, 120, 240), "Z")] {
                    let end = Pos2::new(triad_origin.x + axis.dot(right) * 14.0, triad_origin.y - axis.dot(up) * 14.0);
                    painter.line_segment([triad_origin, end], Stroke::new(2.0_f32, color));
                    painter.text(end, Align2::CENTER_CENTER, name, FontId::proportional(8.0), color);
                }

                if resp.dragged() {
                    let d = resp.drag_delta();
                    camera.orbit(Vec2::new(d.x, d.y));
                } else if resp.double_clicked() {
                    crate::view_fit::fit_to_viewport(camera, scene_bounds, region);
                } else if resp.clicked()
                    && let Some(idx) = hovered_idx
                {
                    camera.set_view_direction(visible[idx].normal);
                }

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = EVec2::new(4.0, 2.0);
                    if ui.small_button("Iso").clicked() { camera.set_isometric(); interacted = true; }
                    let proj = if camera.orthographic { "Ortho" } else { "Persp" };
                    if ui.small_button(proj).clicked() { camera.orthographic = !camera.orthographic; interacted = true; }
                });
            });
        });

    interacted
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Convex hull (counter-clockwise in a y-down frame does not matter: only distances are
    /// used) of `pts`, Andrew's monotone chain.
    fn hull(mut pts: Vec<Pos2>) -> Vec<Pos2> {
        pts.sort_by(|a, b| a.x.partial_cmp(&b.x).unwrap().then(a.y.partial_cmp(&b.y).unwrap()));
        let cross = |o: Pos2, a: Pos2, b: Pos2| (a.x - o.x) * (b.y - o.y) - (a.y - o.y) * (b.x - o.x);
        let mut lower: Vec<Pos2> = Vec::new();
        for &p in &pts {
            while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
                lower.pop();
            }
            lower.push(p);
        }
        let mut upper: Vec<Pos2> = Vec::new();
        for &p in pts.iter().rev() {
            while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
                upper.pop();
            }
            upper.push(p);
        }
        lower.pop();
        upper.pop();
        lower.extend(upper);
        lower
    }

    /// How far `p` lies outside the convex polygon `h` (0 inside).
    fn outside_by(h: &[Pos2], p: Pos2) -> f32 {
        let mut worst = 0.0_f32;
        for i in 0..h.len() {
            let (a, b) = (h[i], h[(i + 1) % h.len()]);
            let e = b - a;
            let n = egui::vec2(e.y, -e.x).normalized();
            // Outward normal for a counter-clockwise hull in this frame.
            worst = worst.max((p - a).dot(n));
        }
        worst
    }

    /// View directions all around the sphere, with extra samples near every face's edge-on
    /// direction (where a face projects to a sliver).
    fn view_dirs() -> Vec<Vec3> {
        let mut dirs = Vec::new();
        for i in 0..72 {
            for j in 1..36 {
                let (az, el) = (i as f32 * 5.0_f32.to_radians(), -90.0_f32.to_radians() + j as f32 * 5.0_f32.to_radians());
                dirs.push(Vec3::new(el.cos() * az.cos(), el.cos() * az.sin(), el.sin()));
            }
        }
        for f in build_chamfered_cube() {
            // Directions whose dot with the face normal is just above the cull threshold.
            let side = if f.normal.z.abs() < 0.9 { f.normal.cross(Vec3::Z).normalize() } else { Vec3::X };
            let other = f.normal.cross(side).normalize();
            for k in 0..24 {
                let a = k as f32 * 15.0_f32.to_radians();
                let t = side * a.cos() + other * a.sin();
                for n_dot in [0.021_f32, 0.025, 0.03, 0.05, 0.08] {
                    dirs.push((f.normal * n_dot + t * (1.0 - n_dot * n_dot).sqrt()).normalize());
                }
            }
        }
        dirs
    }

    fn basis(dir: Vec3) -> (Vec3, Vec3, Vec3) {
        let mut cam = OrbitCamera::default();
        cam.set_view_direction(dir);
        cam.basis()
    }

    /// Nearly edge-on faces (corner triangles seen from the side) must not draw anything
    /// beyond the cube's projected outline (no exploding mitered strokes).
    #[test]
    fn no_painted_shape_leaves_the_cube_outline() {
        let center = Pos2::new(100.0, 100.0);
        let all_verts: Vec<Vec3> = build_chamfered_cube().into_iter().flat_map(|f| f.verts).collect();
        let mut tess = egui::epaint::Tessellator::new(1.0, egui::epaint::TessellationOptions::default(), [64, 64], Vec::new());
        let mut worst = (0.0_f32, Vec3::ZERO);
        for dir in view_dirs() {
            let (r, u, d) = basis(dir);
            let outline = hull(all_verts.iter().map(|p| Pos2::new(center.x + p.dot(r) * CUBE_RADIUS_PX, center.y - p.dot(u) * CUBE_RADIUS_PX)).collect());
            let faces = project_cube(r, u, d, center, CUBE_RADIUS_PX);
            for hovered in [None, Some(0)] {
                for shape in cube_shapes(&faces, hovered) {
                    let mut mesh = egui::epaint::Mesh::default();
                    tess.tessellate_shape(shape, &mut mesh);
                    for vtx in &mesh.vertices {
                        let out = outside_by(&outline, vtx.pos);
                        if out > worst.0 {
                            worst = (out, dir);
                        }
                    }
                }
            }
        }
        // Only the 1 px outline segments reach past the outline: half the stroke plus the
        // anti-alias feather, at most ~2 px at a sharp hull corner (it was ~70 px before).
        assert!(worst.0 <= 2.0, "a cube shape reaches {:.1} px outside the outline (view dir {:?})", worst.0, worst.1);
    }

    /// Edge-on slivers are not hit targets: a click near the outline picks a face that is
    /// really visible there.
    #[test]
    fn hit_testing_ignores_sliver_faces() {
        let center = Pos2::new(100.0, 100.0);
        for dir in view_dirs() {
            let (r, u, d) = basis(dir);
            let faces = project_cube(r, u, d, center, CUBE_RADIUS_PX);
            for f in &faces {
                assert!(f.n_dot > 0.02);
                let area = polygon_area(&f.poly);
                assert!(area >= MIN_FACE_AREA_PX2, "kept face of {area} px^2 at {dir:?}");
            }
            for x in (40..160).step_by(4) {
                for y in (40..160).step_by(4) {
                    if let Some(i) = hovered_face(&faces, Pos2::new(x as f32, y as f32)) {
                        assert!(polygon_area(&faces[i].poly) >= MIN_FACE_AREA_PX2);
                    }
                }
            }
        }
    }
}
