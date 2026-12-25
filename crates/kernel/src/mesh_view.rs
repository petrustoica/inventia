//! Hidden-line projection of meshes, for drawing views the exact one (`occt_ffi::project_hlr`)
//! is too slow for: it compares every edge with every face. Here each edge only meets the
//! triangles in front of it. Straight edges and circles seen face-on stay exact lines, circles
//! and arcs; other curves are as fine as the mesh.

use std::collections::{HashMap, HashSet};
use std::f64::consts::TAU;

use inventia_math::{DVec2, DVec3};
use inventia_protocol::{BRepSceneMesh, FaceSurfaceKind};

use crate::KernelError;
use crate::drawing::{ProjectedView, ViewCurve};
use crate::work::{self, Work};

/// A body and where it stands.
pub struct PlacedMesh<'a> {
    pub mesh: &'a BRepSceneMesh,
    pub rotation: glam::DQuat,
    pub translation: DVec3,
}

/// Shorter pieces come from rounding.
const SPECK_MM: f64 = 0.02;
const NO_FACE: u32 = u32::MAX;

struct Tri {
    p: [DVec2; 3],
    /// Depth (toward the viewer) `= z.dot((x, y, 1))`.
    z: DVec3,
    /// How far inside each side a point must be to be covered: sides nothing continues behind do
    /// not cover what lies exactly on them.
    inset: [f64; 3],
    face: u32,
    /// How far the true surface may be from it.
    off: f64,
}

struct Path {
    pts: Vec<DVec3>,
    /// An outline of this curved face.
    face: u32,
}

/// Triangles by the squares of the view they lie in.
struct Grid {
    lo: DVec2,
    cell: f64,
    n: [usize; 2],
    starts: Vec<u32>,
    items: Vec<u32>,
}

impl Grid {
    fn new(tris: &[Tri]) -> Self {
        let (mut lo, mut hi) = (DVec2::splat(f64::INFINITY), DVec2::splat(f64::NEG_INFINITY));
        for p in tris.iter().flat_map(|t| t.p) {
            (lo, hi) = (lo.min(p), hi.max(p));
        }
        if tris.is_empty() {
            (lo, hi) = (DVec2::ZERO, DVec2::ONE);
        }
        let size = (hi - lo).max(DVec2::splat(1e-3));
        let cell = (size.x * size.y / tris.len().max(1) as f64).sqrt().max(size.max_element() / 1500.0);
        let n = [(size.x / cell) as usize + 1, (size.y / cell) as usize + 1];
        let mut g = Self { lo, cell, n, starts: vec![0; n[0] * n[1] + 1], items: Vec::new() };
        let mut starts = std::mem::take(&mut g.starts);
        for t in tris {
            g.cells(&t.p, |c| starts[c + 1] += 1);
        }
        for i in 1..starts.len() {
            starts[i] += starts[i - 1];
        }
        let mut next = starts.clone();
        let mut items = vec![0; *starts.last().unwrap_or(&0) as usize];
        for (i, t) in tris.iter().enumerate() {
            g.cells(&t.p, |c| {
                items[next[c] as usize] = i as u32;
                next[c] += 1;
            });
        }
        (g.starts, g.items) = (starts, items);
        g
    }

    /// Squares the convex polygon (or segment) `p` touches.
    fn cells(&self, p: &[DVec2], mut each: impl FnMut(usize)) {
        let clamp = |v: f64, n: usize| (v.max(0.0) as usize).min(n - 1);
        let at = |v: DVec2| (v - self.lo) / self.cell;
        let (y0, y1) = p.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| (a.min(at(*v).y), b.max(at(*v).y)));
        for row in clamp(y0 - 1e-6, self.n[1])..=clamp(y1 + 1e-6, self.n[1]) {
            // The part of the outline inside this row, a little wider.
            let (r0, r1) = (row as f64 - 1e-6, row as f64 + 1.0 + 1e-6);
            let (mut x0, mut x1) = (f64::INFINITY, f64::NEG_INFINITY);
            for i in 0..p.len() {
                let (a, b) = (at(p[i]), at(p[(i + 1) % p.len()]));
                let (mut t0, mut t1) = (0.0f64, 1.0f64);
                let d = b.y - a.y;
                if d.abs() > 1e-12 {
                    let (u, v) = ((r0 - a.y) / d, (r1 - a.y) / d);
                    (t0, t1) = (t0.max(u.min(v)), t1.min(u.max(v)));
                } else if a.y < r0 || a.y > r1 {
                    continue;
                }
                if t0 <= t1 {
                    for t in [t0, t1] {
                        let x = a.x + (b.x - a.x) * t;
                        (x0, x1) = (x0.min(x), x1.max(x));
                    }
                }
            }
            if x0 <= x1 {
                for c in clamp(x0 - 1e-6, self.n[0])..=clamp(x1 + 1e-6, self.n[0]) {
                    each(row * self.n[0] + c);
                }
            }
        }
    }
}

type Exact = [u32; 3];

fn bits(p: [f32; 3]) -> Exact {
    // -0.0 and 0.0 are the same place.
    p.map(|v| (v + 0.0).to_bits())
}

#[derive(Default)]
struct Scene {
    tris: Vec<Tri>,
    paths: Vec<Path>,
    faces: u32,
}

impl Scene {
    /// `right`, `up`, `toward`: the axes of the view.
    fn add(&mut self, body: &PlacedMesh, [right, up, toward]: [DVec3; 3]) {
        let m = body.mesh;
        let turn = |v: DVec3| {
            let v = body.rotation * v;
            DVec3::new(v.dot(right), v.dot(up), v.dot(toward))
        };
        let shift = DVec3::new(body.translation.dot(right), body.translation.dot(up), body.translation.dot(toward));
        let place = |p: [f32; 3]| turn(DVec3::from_array(p.map(f64::from))) + shift;
        let pos: Vec<DVec3> = m.positions_mm.iter().map(|p| place(*p)).collect();
        let nz: Vec<f64> = m.normals.iter().map(|n| turn(DVec3::from_array(n.map(f64::from))).z).collect();
        let mut face_of: HashMap<u32, u32> = HashMap::new();
        for f in &m.faces {
            let id = self.faces + face_of.len() as u32;
            face_of.entry(f.face_id).or_insert(id);
        }
        let flat: HashSet<u32> = m.faces.iter().filter(|f| matches!(f.kind, FaceSurfaceKind::Plane { .. })).map(|f| f.face_id).collect();

        // On which sides (left / right, in the view) of each triangle side the body goes on.
        let side_key = |a: u32, b: u32| {
            let (a, b) = (bits(m.positions_mm[a as usize]), bits(m.positions_mm[b as usize]));
            if a < b { (a, b, false) } else { (b, a, true) }
        };
        let first = self.tris.len();
        let mut sides: HashMap<(Exact, Exact), u8> = HashMap::with_capacity(m.indices.len());
        let mut keys = Vec::new();
        // Two faces (or the ends of a round one) may share a piece.
        let mut drawn = HashSet::new();
        let mut outline: HashMap<u32, Vec<[DVec3; 2]>> = HashMap::new();
        for t in m.indices.chunks_exact(3) {
            let v = [t[0] as usize, t[1] as usize, t[2] as usize];
            let id = m.vertex_face_ids.get(v[0]).copied().unwrap_or(0);
            let face = face_of.get(&id).copied().unwrap_or(NO_FACE);
            let q = v.map(|i| pos[i]);
            if !flat.contains(&id) {
                let s = v.map(|i| nz.get(i).copied().unwrap_or(1.0));
                // Where the surface turns away from the viewer.
                let on = |v: f64| v.abs() < 1e-5;
                let mut ends = [0, 1, 2].into_iter().filter(|i| on(s[*i])).map(|i| q[i]).chain([0, 1, 2].into_iter().filter_map(|i| {
                    let j = (i + 1) % 3;
                    (!on(s[i]) && !on(s[j]) && (s[i] > 0.0) != (s[j] > 0.0)).then(|| q[i].lerp(q[j], s[i] / (s[i] - s[j])))
                }));
                if let (Some(a), Some(b), None) = (ends.next(), ends.next(), ends.next())
                    && (a - b).truncate().length() > 1e-9
                    && drawn.insert({
                        let (a, b) = (place_of(a), place_of(b));
                        if a <= b { (a, b) } else { (b, a) }
                    })
                {
                    outline.entry(face).or_default().push([a, b]);
                }
            }
            let mut p = q.map(DVec3::truncate);
            let mut order = [t[0], t[1], t[2]];
            let mut area = (p[1] - p[0]).perp_dot(p[2] - p[0]);
            // How far the true surface may be from this triangle.
            let normal = |i: usize| DVec3::from_array(m.normals.get(v[i]).copied().unwrap_or_default().map(f64::from));
            let bend = if flat.contains(&id) { 0.0 } else { (0..3).map(|i| normal(i).distance(normal((i + 1) % 3))).fold(0.0, f64::max) };
            let longest = (q[0] - q[1]).length().max((q[1] - q[2]).length()).max((q[2] - q[0]).length());
            if area.abs() < 1e-9 * longest.max(1e-3) {
                continue; // Seen from its edge: covers nothing.
            }
            let off = 0.01 + bend * (q[1] - q[0]).cross(q[2] - q[0]).length() / longest / 4.0;
            let mut z = q.map(|v| v.z);
            if area < 0.0 {
                p.swap(1, 2);
                z.swap(1, 2);
                order.swap(1, 2);
                area = -area;
            }
            let (e1, e2) = (p[1] - p[0], p[2] - p[0]);
            let gx = ((z[1] - z[0]) * e2.y - (z[2] - z[0]) * e1.y) / area;
            let gy = ((z[2] - z[0]) * e1.x - (z[1] - z[0]) * e2.x) / area;
            let mut k = [(bits([0.0; 3]), bits([0.0; 3])); 3];
            for i in 0..3 {
                let (a, b, turned) = side_key(order[i], order[(i + 1) % 3]);
                k[i] = (a, b);
                *sides.entry((a, b)).or_default() |= if turned { 2 } else { 1 };
            }
            keys.push(k);
            self.tris.push(Tri { p, z: DVec3::new(gx, gy, z[0] - gx * p[0].x - gy * p[0].y), inset: [0.0; 3], face, off });
        }
        for (t, k) in self.tris[first..].iter_mut().zip(&keys) {
            for i in 0..3 {
                t.inset[i] = if sides.get(&k[i]) == Some(&3) { -1e-6 } else { 2e-3 };
            }
        }

        for e in &m.edges {
            if e.points_mm.len() >= 2 && m.smooth_edges.binary_search(&e.local_edge_index).is_err() {
                self.paths.push(Path { pts: e.points_mm.iter().map(|p| place(*p)).collect(), face: NO_FACE });
            }
        }
        for (face, pieces) in outline {
            self.paths.extend(chain(pieces).into_iter().map(|pts| Path { pts, face }));
        }
        self.faces += face_of.len() as u32;
    }

    /// Where along `a`-`b` triangles are in front, as pairs of 0..1.
    fn hidden(&self, grid: &Grid, seen: &mut [u32], stamp: u32, a: DVec3, b: DVec3, face: u32, out: &mut Vec<[f64; 2]>) {
        out.clear();
        let (a2, d2) = (a.truncate(), (b - a).truncate());
        grid.cells(&[a2, b.truncate()], |c| {
            for &i in &grid.items[grid.starts[c] as usize..grid.starts[c + 1] as usize] {
                if std::mem::replace(&mut seen[i as usize], stamp) == stamp {
                    continue;
                }
                let t = &self.tris[i as usize];
                let (mut t0, mut t1) = (0.0f64, 1.0f64);
                // An outline lies on its own face's triangles: only what is well inside another
                // one is behind it.
                let own = if face != NO_FACE && t.face == face { 2.0 * t.off } else { 0.0 };
                for s in 0..3 {
                    let e = t.p[(s + 1) % 3] - t.p[s];
                    let len = e.length();
                    let (at, by) = (e.perp_dot(a2 - t.p[s]) / len - t.inset[s].max(own), e.perp_dot(d2) / len);
                    if by.abs() < 1e-12 {
                        if at < 0.0 {
                            t1 = -1.0;
                        }
                    } else if by > 0.0 {
                        t0 = t0.max(-at / by);
                    } else {
                        t1 = t1.min(-at / by);
                    }
                }
                let gap = |k: f64| t.z.dot((a2 + d2 * k).extend(1.0)) - (a.z + (b.z - a.z) * k) - t.off;
                if t0 >= t1 {
                    continue;
                }
                let (g0, g1) = (gap(t0), gap(t1));
                match (g0 > 0.0, g1 > 0.0) {
                    (false, false) => continue,
                    (true, true) => {}
                    (true, false) => t1 = t0 + (t1 - t0) * g0 / (g0 - g1),
                    (false, true) => t0 += (t1 - t0) * g0 / (g0 - g1),
                }
                out.push([t0, t1]);
            }
        });
        out.sort_by(|x, y| x[0].total_cmp(&y[0]));
        let mut n = 0;
        for i in 0..out.len() {
            if n > 0 && out[i][0] <= out[n - 1][1] + 1e-9 {
                out[n - 1][1] = out[n - 1][1].max(out[i][1]);
            } else {
                out[n] = out[i];
                n += 1;
            }
        }
        out.truncate(n);
    }

    fn draw(&self, grid: &Grid, seen: &mut [u32], stamp: &mut u32, path: &Path, view: &mut ProjectedView) {
        // Runs of points with one state.
        let mut runs: Vec<(bool, Vec<DVec2>)> = Vec::new();
        let mut cuts = Vec::new();
        for w in path.pts.windows(2) {
            *stamp += 1;
            self.hidden(grid, seen, *stamp, w[0], w[1], path.face, &mut cuts);
            let at = |t: f64| w[0].lerp(w[1], t).truncate();
            let mut pos = 0.0;
            let mut piece = |visible: bool, from: f64, to: f64| {
                if to - from < 1e-12 {
                    return;
                }
                match runs.last_mut() {
                    Some((v, pts)) if *v == visible => pts.push(at(to)),
                    _ => runs.push((visible, vec![at(from), at(to)])),
                }
            };
            for c in &cuts {
                piece(true, pos, c[0]);
                piece(false, c[0], c[1]);
                pos = c[1];
            }
            piece(true, pos, 1.0);
        }
        // Specks take the state of what is around them.
        let mut whole: Vec<(bool, Vec<DVec2>)> = Vec::new();
        let count = runs.len();
        for (visible, pts) in runs {
            let length: f64 = pts.windows(2).map(|w| (w[1] - w[0]).length()).sum();
            match whole.last_mut() {
                Some((v, last)) if *v == visible || length < SPECK_MM => last.extend_from_slice(&pts[1..]),
                None if length < SPECK_MM && count > 1 => whole.push((!visible, pts)),
                _ => whole.push((visible, pts)),
            }
        }
        for (visible, pts) in whole {
            if let Some(c) = curve(pts) {
                if visible { view.visible.push(c) } else { view.hidden.push(c) }
            }
        }
    }
}

fn place_of(p: DVec3) -> [i64; 3] {
    [p.x, p.y, p.z].map(|v| (v * 1e4).round() as i64)
}

/// Joins pieces that share an end.
fn chain(pieces: Vec<[DVec3; 2]>) -> Vec<Vec<DVec3>> {
    let mut ends: HashMap<[i64; 3], Vec<usize>> = HashMap::new();
    for (i, p) in pieces.iter().enumerate() {
        ends.entry(place_of(p[0])).or_default().push(i);
        ends.entry(place_of(p[1])).or_default().push(i);
    }
    let mut used = vec![false; pieces.len()];
    let mut out = Vec::new();
    for i in 0..pieces.len() {
        if std::mem::replace(&mut used[i], true) {
            continue;
        }
        let mut line = std::collections::VecDeque::from(pieces[i].to_vec());
        for forward in [true, false] {
            while let Some(&end) = if forward { line.back() } else { line.front() } {
                let k = place_of(end);
                let Some(&n) = ends.get(&k).and_then(|l| l.iter().find(|n| !used[**n])) else { break };
                used[n] = true;
                let next = if place_of(pieces[n][0]) == k { pieces[n][1] } else { pieces[n][0] };
                if forward { line.push_back(next) } else { line.push_front(next) }
            }
        }
        out.push(line.into());
    }
    out
}

/// The simplest curve through `pts`.
fn curve(mut pts: Vec<DVec2>) -> Option<ViewCurve> {
    pts.dedup_by(|a, b| (*a - *b).length() < 1e-7);
    let (first, last) = (*pts.first()?, *pts.last()?);
    let length: f64 = pts.windows(2).map(|w| (w[1] - w[0]).length()).sum();
    if pts.len() < 2 || length < 1e-3 {
        return None;
    }
    let far = pts.iter().copied().max_by(|a, b| (*a - first).length().total_cmp(&(*b - first).length()))?;
    let dir = (far - first).normalize_or_zero();
    if dir != DVec2::ZERO && pts.iter().all(|p| (*p - first).perp_dot(dir).abs() < 2e-3) {
        let (lo, hi) = pts.iter().map(|p| (*p - first).dot(dir)).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), t| (lo.min(t), hi.max(t)));
        return Some(ViewCurve::Line { a: first + dir * lo, b: first + dir * hi });
    }
    if pts.len() >= 6
        && let Some((center, radius)) = circle_through(first, pts[pts.len() / 3], pts[2 * pts.len() / 3])
        && radius < 1e5
        && pts.iter().all(|p| ((*p - center).length() - radius).abs() < 1e-3 + radius * 1e-6)
    {
        if (first - last).length() < 1e-3 {
            return Some(ViewCurve::Circle { center, radius });
        }
        let angle = |p: DVec2| (p - center).to_angle();
        let sweep: f64 = pts.windows(2).map(|w| (w[0] - center).angle_to(w[1] - center)).sum();
        let (start, sweep) = if sweep > 0.0 { (angle(first), sweep) } else { (angle(last), -sweep) };
        if sweep < TAU {
            return Some(ViewCurve::Arc { center, radius, start_rad: start, end_rad: start + sweep });
        }
    }
    Some(ViewCurve::Polyline(pts))
}

fn circle_through(a: DVec2, b: DVec2, c: DVec2) -> Option<(DVec2, f64)> {
    let (b1, c1) = (b - a, c - a);
    let d = 2.0 * b1.perp_dot(c1);
    if d.abs() < 1e-9 {
        return None;
    }
    let u = DVec2::new(c1.y * b1.length_squared() - b1.y * c1.length_squared(), b1.x * c1.length_squared() - c1.x * b1.length_squared()) / d;
    Some((a + u, u.length()))
}

/// Projects `bodies` looking along `-toward` with `up` as the view's `+y` (both unit,
/// perpendicular).
pub fn project_meshes(bodies: &[&PlacedMesh], toward: DVec3, up: DVec3) -> Result<ProjectedView, KernelError> {
    let axes = [up.cross(toward), up, toward];
    let mut scene = Scene::default();
    for b in bodies {
        scene.add(b, axes);
        if work::is_cancelled() {
            return Err(KernelError::Cancelled);
        }
    }
    if scene.paths.is_empty() {
        return Err(KernelError::EmptyScene);
    }
    let grid = Grid::new(&scene.tris);
    let work = Work::current().unwrap_or_default();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).clamp(1, 8));
    let (scene, grid, next, work) = (&scene, &grid, &next, &work);
    let run = move || {
        const CHUNK: usize = 64;
        let (mut seen, mut stamp, mut view) = (vec![0; scene.tris.len()], 0, ProjectedView::default());
        loop {
            let from = next.fetch_add(CHUNK, std::sync::atomic::Ordering::Relaxed);
            if from >= scene.paths.len() || work.is_cancelled() {
                return view;
            }
            for p in &scene.paths[from..(from + CHUNK).min(scene.paths.len())] {
                scene.draw(grid, &mut seen, &mut stamp, p, &mut view);
            }
        }
    };
    let parts: Vec<ProjectedView> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads).map(|_| s.spawn(run)).collect();
        workers.into_iter().filter_map(|w| w.join().ok()).collect()
    });
    if work.is_cancelled() {
        return Err(KernelError::Cancelled);
    }
    let mut view = ProjectedView::default();
    for p in parts {
        view.visible.extend(p.visible);
        view.hidden.extend(p.hidden);
    }
    draw_once(&mut view);
    view.sort_canonical();
    Ok(view)
}

/// What lies exactly behind each other is drawn once: overlapping straight lines are joined, and
/// nothing hidden is drawn where something visible is.
fn draw_once(view: &mut ProjectedView) {
    /// Direction (0.01 degree) and distance from the origin (0.01 mm).
    fn line_key(a: DVec2, b: DVec2) -> ([i64; 2], DVec2) {
        let mut d = (b - a).normalize_or_zero();
        if d.x < -1e-6 || (d.x.abs() <= 1e-6 && d.y < 0.0) {
            d = -d;
        }
        ([(d.to_angle().to_degrees() * 100.0).round() as i64, (d.perp_dot(a) * 100.0).round() as i64], d)
    }
    type Row = (DVec2, DVec2, Vec<[f64; 2]>);
    let mut rows: [std::collections::BTreeMap<[i64; 2], Row>; 2] = Default::default();
    let mut drawn = HashSet::new();
    for (list, rows) in [&mut view.visible, &mut view.hidden].into_iter().zip(&mut rows) {
        list.sort_by_key(ViewCurve::place_key);
        list.retain(|c| {
            let ViewCurve::Line { a, b } = c else { return drawn.insert(c.place_key()) };
            let (key, d) = line_key(*a, *b);
            let (origin, d, spans) = rows.entry(key).or_insert((*a, d, Vec::new()));
            let (s, t) = ((*a - *origin).dot(*d), (*b - *origin).dot(*d));
            spans.push([s.min(t), s.max(t)]);
            false
        });
    }
    let join = |spans: &mut Vec<[f64; 2]>| {
        spans.sort_by(|a, b| a[0].total_cmp(&b[0]));
        let mut out: Vec<[f64; 2]> = Vec::new();
        for s in spans.drain(..) {
            match out.last_mut() {
                Some(l) if s[0] <= l[1] + 1e-3 => l[1] = l[1].max(s[1]),
                _ => out.push(s),
            }
        }
        *spans = out;
    };
    let [seen, behind] = &mut rows;
    for (_, _, spans) in seen.values_mut().chain(behind.values_mut()) {
        join(spans);
    }
    for (key, (origin, d, spans)) in behind.iter_mut() {
        let Some((o, e, front)) = seen.get(key) else { continue };
        let along = |t: f64| (*o + *e * t - *origin).dot(*d);
        let mut left = Vec::new();
        for [mut from, to] in spans.drain(..) {
            for f in front {
                let (f0, f1) = (along(f[0]), along(f[1]));
                if f1 <= from || f0 >= to {
                    continue;
                }
                if f0 > from + SPECK_MM {
                    left.push([from, f0]);
                }
                from = f1;
            }
            if to > from + SPECK_MM {
                left.push([from, to]);
            }
        }
        *spans = left;
    }
    for (list, rows) in [&mut view.visible, &mut view.hidden].into_iter().zip(&rows) {
        for (origin, d, spans) in rows.values() {
            list.extend(spans.iter().map(|s| ViewCurve::Line { a: *origin + *d * s[0], b: *origin + *d * s[1] }));
        }
    }
}
