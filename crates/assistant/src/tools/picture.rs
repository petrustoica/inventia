//! `view`: a picture of the model, drawn on the CPU (no window, no GPU), returned as PNG.
//! Orthographic, `+Z` up, fitted to what is shown; faces shaded by their angle, edges dark,
//! highlighted faces / edges orange / red, sketches blue.

use inventia_math::{DVec2, DVec3, SketchCurve};
use inventia_protocol::{PartBody, SketchData};

const BACKGROUND: [f64; 3] = [0.96, 0.97, 0.98];
const EDGE: [f64; 3] = [0.10, 0.11, 0.13];
const HIGHLIGHT_FACE: [f64; 3] = [1.0, 0.55, 0.10];
const HIGHLIGHT_EDGE: [f64; 3] = [0.90, 0.05, 0.10];
const SKETCH: [f64; 3] = [0.10, 0.35, 0.90];
/// Samples per pixel along each axis.
const SUPER: usize = 2;

/// One part in the picture; `place` maps part space to the scene (assembly instances).
pub struct Item<'a> {
    pub part: &'a PartBody,
    pub place: Box<dyn Fn(DVec3) -> DVec3 + Sync + 'a>,
    pub faces: Vec<u32>,
    pub edges: Vec<(u32, u32)>,
}

/// Cut the model at `at` along `axis` (unit vector) and drop the half nearer to the viewer.
#[derive(Clone, Copy)]
pub struct Section {
    pub axis: DVec3,
    pub at: f64,
}

pub struct Picture {
    pub png: Vec<u8>,
    /// Scene width covered by the picture, mm.
    pub width_mm: f64,
    /// Middle and radius of what it shows, in the model.
    pub middle: DVec3,
    pub radius_mm: f64,
}

/// Direction from the model to the viewer and the picture's up vector.
pub fn direction(name: &str) -> Option<(DVec3, DVec3)> {
    let z = DVec3::Z;
    Some(match name {
        "iso" => (DVec3::new(1.0, -1.0, 0.8), z),
        "iso_back" => (DVec3::new(-1.0, 1.0, 0.8), z),
        "iso_below" => (DVec3::new(1.0, -1.0, -0.8), z),
        "front" => (DVec3::NEG_Y, z),
        "back" => (DVec3::Y, z),
        "right" => (DVec3::X, z),
        "left" => (DVec3::NEG_X, z),
        "top" => (z, DVec3::Y),
        "bottom" => (-z, DVec3::Y),
        _ => return None,
    })
}

/// Rows `from..to` of the picture.
struct Canvas {
    w: usize,
    from: usize,
    to: usize,
    color: Vec<[f64; 3]>,
    depth: Vec<f64>,
}

impl Canvas {
    fn put(&mut self, x: i64, y: i64, depth: f64, c: [f64; 3]) {
        if x < 0 || x >= self.w as i64 || y < self.from as i64 || y >= self.to as i64 {
            return;
        }
        let i = (y as usize - self.from) * self.w + x as usize;
        if depth >= self.depth[i] {
            self.depth[i] = depth;
            self.color[i] = c;
        }
    }

    /// Square brush of `half` samples around each step; `bias` lifts the line off its faces.
    fn line(&mut self, a: DVec3, b: DVec3, c: [f64; 3], half: i64, bias: f64, keep: &dyn Fn(f64) -> bool) {
        let (lo, hi) = (a.y.min(b.y) - half as f64 - 1.0, a.y.max(b.y) + half as f64 + 1.0);
        if hi < self.from as f64 || lo > self.to as f64 {
            return;
        }
        let d = b - a;
        let steps = d.x.abs().max(d.y.abs()).ceil().clamp(1.0, 20_000.0) as usize;
        for i in 0..=steps {
            let t = i as f64 / steps as f64;
            if !keep(t) {
                continue;
            }
            let p = a + d * t;
            for dy in -half..=half {
                for dx in -half..=half {
                    self.put(p.x.round() as i64 + dx, p.y.round() as i64 + dy, p.z + bias, c);
                }
            }
        }
    }
}

fn v3(p: [f32; 3]) -> DVec3 {
    DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64)
}

/// Points of a sketch curve in the sketch plane.
fn curve_points(s: &SketchData, c: &SketchCurve) -> Vec<DVec2> {
    let at = |i: usize| s.points.get(i).copied().unwrap_or(DVec2::ZERO);
    let arc = |c: DVec2, r: f64, from: f64, sweep: f64| -> Vec<DVec2> {
        (0..=48).map(|i| c + DVec2::from_angle(from + sweep * i as f64 / 48.0) * r).collect()
    };
    use std::f64::consts::TAU;
    match *c {
        SketchCurve::Line { start_idx, end_idx, .. } => vec![at(start_idx), at(end_idx)],
        SketchCurve::Spline { .. } => c.sample_polyline(&s.points, 48),
        SketchCurve::Circle { center_idx, radius_mm, .. } => arc(at(center_idx), radius_mm, 0.0, TAU),
        SketchCurve::Arc { center_idx, start_idx, end_idx, ccw, .. } => {
            let (o, s, e) = (at(center_idx), at(start_idx), at(end_idx));
            let (a, b) = ((s - o).to_angle(), (e - o).to_angle());
            let mut sweep = if ccw { (b - a).rem_euclid(TAU) } else { -(a - b).rem_euclid(TAU) };
            if sweep.abs() < 1e-9 {
                sweep = TAU;
            }
            arc(o, (s - o).length(), a, sweep)
        }
    }
}

/// Draw `items` and `sketches` seen from `dir` into a `width` x `height` PNG.
pub fn draw(
    items: &[Item],
    sketches: &[&SketchData],
    (dir, up): (DVec3, DVec3),
    section: Option<Section>,
    (width, height): (usize, usize),
) -> Result<Picture, String> {
    let z = dir.normalize();
    let x = up.cross(z).normalize();
    let y = z.cross(x);
    let view = |p: DVec3| DVec3::new(p.dot(x), p.dot(y), p.dot(z));

    let lines: Vec<Vec<DVec3>> = sketches
        .iter()
        .flat_map(|s| {
            let f = s.plane.frame();
            s.curves.iter().map(move |c| curve_points(s, c).into_iter().map(|p| f.to_world(p)).collect())
        })
        .collect();
    let (mut lo, mut hi) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
    let solid = items.iter().flat_map(|i| i.part.mesh.positions_mm.iter().map(move |p| (i.place)(v3(*p))));
    for p in solid.chain(lines.iter().flatten().copied()) {
        let q = view(p);
        lo = lo.min(q);
        hi = hi.max(q);
    }
    if !lo.is_finite() || !hi.is_finite() {
        return Err("there is nothing to show yet: this tab has no visible parts or sketches".into());
    }

    let (w, h) = (width * SUPER, height * SUPER);
    let size = (hi - lo).max(DVec3::splat(1e-3));
    let scale = 0.9 * (w as f64 / size.x).min(h as f64 / size.y);
    let mid = (lo + hi) / 2.0;
    let screen = |p: DVec3| {
        let q = view(p);
        DVec3::new((q.x - mid.x) * scale + w as f64 / 2.0, (mid.y - q.y) * scale + h as f64 / 2.0, (q.z - mid.z) * scale)
    };
    // Signed distance to the cut, positive on the dropped side.
    let cut = |p: DVec3| {
        section.map_or(-1.0, |s| {
            let side = if s.axis.dot(z) >= 0.0 { 1.0 } else { -1.0 };
            (p.dot(s.axis) - s.at) * side
        })
    };
    let light = (z + 0.35 * y - 0.25 * x).normalize();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 8));

    // Every corner once: on the screen, its distance to the cut and its light.
    struct Corner {
        world: DVec3,
        screen: DVec3,
        cut: f64,
        shade: Option<f64>,
    }
    let prepare = |item: &Item| -> Vec<Corner> {
        let m = &item.part.mesh;
        let o = (item.place)(DVec3::ZERO);
        let corner = |(i, p): (usize, &[f32; 3])| {
            let world = (item.place)(v3(*p));
            // Surface normals at the corners, so curved faces look smooth.
            let shade = m.normals.get(i).map(|v| ((item.place)(v3(*v)) - o).dot(light));
            Corner { world, screen: screen(world), cut: cut(world), shade }
        };
        m.positions_mm.iter().enumerate().map(corner).collect()
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut prepared: Vec<(usize, Vec<Corner>)> = std::thread::scope(|s| {
        let take = || {
            let mut mine = Vec::new();
            while let Some((i, item)) = Some(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)).and_then(|i| Some((i, items.get(i)?))) {
                mine.push((i, prepare(item)));
            }
            mine
        };
        let workers: Vec<_> = (0..threads.min(items.len())).map(|_| s.spawn(take)).collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    prepared.sort_by_key(|p| p.0);
    if prepared.len() != items.len() {
        return Err("the picture could not be drawn".into());
    }

    let band = |from: usize, to: usize| {
        let mut c = Canvas { w, from, to, color: vec![BACKGROUND; w * (to - from)], depth: vec![f64::NEG_INFINITY; w * (to - from)] };
        for (item, (_, corners)) in items.iter().zip(&prepared) {
            let m = &item.part.mesh;
            let base = item.part.color_rgba;
            for t in m.indices.chunks_exact(3) {
                let v = [t[0], t[1], t[2]].map(|i| &corners[i as usize]);
                let s = v.map(|v| v.screen);
                let min = s[0].min(s[1]).min(s[2]);
                let max = s[0].max(s[1]).max(s[2]);
                if max.y < from as f64 || min.y > to as f64 {
                    continue;
                }
                let area = (s[1] - s[0]).truncate().perp_dot((s[2] - s[0]).truncate());
                if area.abs() < 1e-9 {
                    continue;
                }
                let n = (v[1].world - v[0].world).cross(v[2].world - v[0].world).normalize_or_zero();
                let face = m.vertex_face_ids.get(t[0] as usize).copied().unwrap_or(0);
                let rgb = if item.faces.contains(&face) { HIGHLIGHT_FACE } else { [base[0] as f64, base[1] as f64, base[2] as f64] };
                // Insides show only through a cut: darker, so the cut reads as a hollow.
                let front = n.dot(z) >= 0.0;
                let shade = v.map(|v| v.shade.unwrap_or_else(|| n.dot(light)));
                let d = v.map(|v| v.cut);
                for py in (min.y.floor().max(from as f64) as usize)..=(max.y.ceil().min(to as f64 - 1.0).max(0.0) as usize) {
                    for px in (min.x.floor().max(0.0) as usize)..=(max.x.ceil().min(w as f64 - 1.0).max(0.0) as usize) {
                        let p = DVec2::new(px as f64, py as f64);
                        let b0 = (s[1].truncate() - p).perp_dot(s[2].truncate() - p) / area;
                        let b1 = (s[2].truncate() - p).perp_dot(s[0].truncate() - p) / area;
                        let b2 = 1.0 - b0 - b1;
                        if b0 < -1e-9 || b1 < -1e-9 || b2 < -1e-9 || b0 * d[0] + b1 * d[1] + b2 * d[2] > 0.0 {
                            continue;
                        }
                        let lit = if front { 0.40 + 0.60 * (b0 * shade[0] + b1 * shade[1] + b2 * shade[2]).clamp(0.0, 1.0) } else { 0.35 };
                        c.put(px as i64, py as i64, b0 * s[0].z + b1 * s[1].z + b2 * s[2].z, rgb.map(|v| v * lit));
                    }
                }
            }
            for e in &m.edges {
                let marked = item.edges.contains(&(e.edge_id, e.local_edge_index));
                let (color, half, bias) = if marked { (HIGHLIGHT_EDGE, 3, 6.0) } else { (EDGE, 1, 2.5) };
                for p in e.points_mm.windows(2) {
                    let (a, b) = ((item.place)(v3(p[0])), (item.place)(v3(p[1])));
                    let (da, db) = (cut(a), cut(b));
                    c.line(screen(a), screen(b), color, half, bias, &|t| da + (db - da) * t <= 0.0);
                }
            }
        }
        for l in &lines {
            for p in l.windows(2) {
                c.line(screen(p[0]), screen(p[1]), SKETCH, 1, 3.0, &|_| true);
            }
        }
        c.color
    };
    // Thin bands, taken in turn: most of a model is often in the middle.
    let bands: Vec<(usize, usize)> = (0..h).step_by(64).map(|y| (y, (y + 64).min(h))).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut drawn: Vec<(usize, Vec<[f64; 3]>)> = std::thread::scope(|s| {
        let take = || {
            let mut mine = Vec::new();
            while let Some((from, to)) = bands.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                mine.push((*from, band(*from, *to)));
            }
            mine
        };
        let workers: Vec<_> = (0..threads).map(|_| s.spawn(take)).collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    drawn.sort_by_key(|d| d.0);
    let color = drawn.into_iter().map(|d| d.1).collect::<Vec<_>>().concat();
    if color.len() != w * h {
        return Err("the picture could not be drawn".into());
    }

    let mut rgb = Vec::with_capacity(width * height * 3);
    for py in 0..height {
        for px in 0..width {
            for ch in 0..3 {
                let sum: f64 = (0..SUPER * SUPER).map(|k| color[(py * SUPER + k / SUPER) * w + px * SUPER + k % SUPER][ch]).sum();
                rgb.push((sum / (SUPER * SUPER) as f64 * 255.0).round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    let mut png = Vec::new();
    let mut enc = png::Encoder::new(&mut png, width as u32, height as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| format!("PNG: {e}"))?;
    writer.write_image_data(&rgb).map_err(|e| format!("PNG: {e}"))?;
    writer.finish().map_err(|e| format!("PNG: {e}"))?;
    Ok(Picture { png, width_mm: w as f64 / scale, middle: x * mid.x + y * mid.y + z * mid.z, radius_mm: size.length() / 2.0 })
}
