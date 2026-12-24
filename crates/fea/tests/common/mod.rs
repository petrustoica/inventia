//! Test geometry: closed outward surface triangulations with per-face ids, built the way a
//! tessellator emits them (each face has its own vertices).
#![allow(dead_code)]

use inventia_fea::SurfaceMesh;

/// Face ids of [`block`]: `-X, +X, -Y, +Y, -Z, +Z`.
pub const XMIN: u64 = 1;
pub const XMAX: u64 = 2;
pub const YMIN: u64 = 3;
pub const YMAX: u64 = 4;
pub const ZMIN: u64 = 5;
pub const ZMAX: u64 = 6;

fn quad(s: &mut SurfaceMesh, p: [[f64; 3]; 4], face: u64) {
    s.push_triangle([p[0], p[1], p[2]], face);
    s.push_triangle([p[0], p[2], p[3]], face);
}

/// Axis-aligned box `lo..hi`; face ids `base + XMIN ..= base + ZMAX`.
pub fn block_at(lo: [f64; 3], hi: [f64; 3], base: u64) -> SurfaceMesh {
    let [x0, y0, z0] = lo;
    let [x1, y1, z1] = hi;
    let mut s = SurfaceMesh::new();
    quad(&mut s, [[x0, y0, z0], [x0, y0, z1], [x0, y1, z1], [x0, y1, z0]], base + XMIN);
    quad(&mut s, [[x1, y0, z0], [x1, y1, z0], [x1, y1, z1], [x1, y0, z1]], base + XMAX);
    quad(&mut s, [[x0, y0, z0], [x1, y0, z0], [x1, y0, z1], [x0, y0, z1]], base + YMIN);
    quad(&mut s, [[x0, y1, z0], [x0, y1, z1], [x1, y1, z1], [x1, y1, z0]], base + YMAX);
    quad(&mut s, [[x0, y0, z0], [x0, y1, z0], [x1, y1, z0], [x1, y0, z0]], base + ZMIN);
    quad(&mut s, [[x0, y0, z1], [x1, y0, z1], [x1, y1, z1], [x0, y1, z1]], base + ZMAX);
    s
}

pub fn block(x: f64, y: f64, z: f64) -> SurfaceMesh {
    block_at([0.0; 3], [x, y, z], 0)
}

/// Plate-with-hole face ids.
pub const HOLE: u64 = 7;

/// Plate `0..x` by `0..y` by `0..t` with a through hole of radius `r` at the centre, the hole
/// polygon has `segments` sides.
pub fn plate_with_hole(x: f64, y: f64, t: f64, r: f64, segments: usize) -> SurfaceMesh {
    let c = [x / 2.0, y / 2.0];
    let n = segments;
    let ang = |i: usize| 2.0 * std::f64::consts::PI * (i as f64) / (n as f64);
    let hole: Vec<[f64; 2]> = (0..n).map(|i| [c[0] + r * ang(i).cos(), c[1] + r * ang(i).sin()]).collect();
    // Outer ring: the rectangle boundary where the ray at each hole angle hits it, plus the 4
    // corners, in increasing angle.
    let mut outer: Vec<(f64, [f64; 2])> = Vec::new();
    for i in 0..n {
        let (dx, dy) = (ang(i).cos(), ang(i).sin());
        let tx = if dx.abs() > 1e-12 { (x / 2.0) / dx.abs() } else { f64::INFINITY };
        let ty = if dy.abs() > 1e-12 { (y / 2.0) / dy.abs() } else { f64::INFINITY };
        let s = tx.min(ty);
        outer.push((ang(i), [c[0] + s * dx, c[1] + s * dy]));
    }
    for (px, py) in [(x, y), (0.0, y), (0.0, 0.0), (x, 0.0)] {
        let a = (py - c[1]).atan2(px - c[0]).rem_euclid(2.0 * std::f64::consts::PI);
        if !outer.iter().any(|(_, p)| (p[0] - px).abs() < 1e-9 && (p[1] - py).abs() < 1e-9) {
            outer.push((a, [px, py]));
        }
    }
    outer.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut s = SurfaceMesh::new();
    // Top (+z, normal up) and bottom: zip the two rings by angle.
    let m = outer.len();
    let (mut i, mut j) = (0usize, 0usize);
    let p3 = |p: [f64; 2], z: f64| [p[0], p[1], z];
    while i < n || j < m {
        let hi_ang = if i < n { ang(i + 1).min(2.0 * std::f64::consts::PI) } else { f64::INFINITY };
        let next_outer = if j < m { if j + 1 < m { outer[j + 1].0 } else { 2.0 * std::f64::consts::PI } } else { f64::INFINITY };
        let h0 = hole[i % n];
        let o0 = outer[j % m].1;
        if j < m && (i >= n || next_outer <= hi_ang) {
            let o1 = outer[(j + 1) % m].1;
            s.push_triangle([p3(h0, t), p3(o0, t), p3(o1, t)], ZMAX);
            s.push_triangle([p3(h0, 0.0), p3(o1, 0.0), p3(o0, 0.0)], ZMIN);
            j += 1;
        } else {
            let h1 = hole[(i + 1) % n];
            s.push_triangle([p3(h0, t), p3(o0, t), p3(h1, t)], ZMAX);
            s.push_triangle([p3(h0, 0.0), p3(h1, 0.0), p3(o0, 0.0)], ZMIN);
            i += 1;
        }
    }
    // Outer walls: each consecutive outer pair is on one wall.
    for j in 0..m {
        let a = outer[j].1;
        let b = outer[(j + 1) % m].1;
        let face = if (a[0] - x).abs() < 1e-9 && (b[0] - x).abs() < 1e-9 {
            XMAX
        } else if a[0].abs() < 1e-9 && b[0].abs() < 1e-9 {
            XMIN
        } else if (a[1] - y).abs() < 1e-9 && (b[1] - y).abs() < 1e-9 {
            YMAX
        } else {
            YMIN
        };
        quad(&mut s, [p3(a, 0.0), p3(b, 0.0), p3(b, t), p3(a, t)], face);
    }
    // Hole wall (normals point to the hole axis).
    for i in 0..n {
        let a = hole[i];
        let b = hole[(i + 1) % n];
        quad(&mut s, [p3(a, 0.0), p3(a, t), p3(b, t), p3(b, 0.0)], HOLE);
    }
    s
}

/// Prism over a star-shaped polygon (counter-clockwise, star-shaped around `center`), `0..h`
/// high. Face ids: bottom 1, top 2, wall `i` -> `wall_id(i)`.
pub fn extrude_star(poly: &[[f64; 2]], center: [f64; 2], h: f64, wall_id: impl Fn(usize) -> u64) -> SurfaceMesh {
    let mut s = SurfaceMesh::new();
    let n = poly.len();
    let p3 = |p: [f64; 2], z: f64| [p[0], p[1], z];
    for i in 0..n {
        let a = poly[i];
        let b = poly[(i + 1) % n];
        s.push_triangle([p3(center, h), p3(a, h), p3(b, h)], 2);
        s.push_triangle([p3(center, 0.0), p3(b, 0.0), p3(a, 0.0)], 1);
        quad(&mut s, [p3(a, 0.0), p3(b, 0.0), p3(b, h), p3(a, h)], wall_id(i));
    }
    s
}

/// Cylinder of radius `r`, height `h`, with a `segments`-gon wall that is a single face (id 10).
pub fn cylinder(r: f64, h: f64, segments: usize) -> SurfaceMesh {
    let poly: Vec<[f64; 2]> = (0..segments)
        .map(|i| {
            let a = 2.0 * std::f64::consts::PI * i as f64 / segments as f64;
            [r * a.cos(), r * a.sin()]
        })
        .collect();
    extrude_star(&poly, [0.0, 0.0], h, |_| 10)
}

/// L-shaped bracket (concave edge), 40 x 30 footprint, arms 10 thick, `h` high.
pub fn l_bracket(h: f64) -> SurfaceMesh {
    let poly = [[0.0, 0.0], [40.0, 0.0], [40.0, 10.0], [10.0, 10.0], [10.0, 30.0], [0.0, 30.0]];
    extrude_star(&poly, [5.0, 5.0], h, |i| 10 + i as u64)
}
