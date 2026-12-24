#![forbid(unsafe_code)]

use glam::DVec2;

const WELD_TOL_MM: f64 = 1e-4;

pub fn polygon_centroid(poly: &[DVec2]) -> (f64, DVec2) {
    let n = poly.len();
    if n < 3 { return (0.0, DVec2::ZERO); }
    let (mut a, mut cx, mut cy) = (0.0, 0.0, 0.0);
    for i in 0..n {
        let (p, q) = (poly[i], poly[(i + 1) % n]);
        let cross = p.x * q.y - q.x * p.y;
        a += cross; cx += (p.x + q.x) * cross; cy += (p.y + q.y) * cross;
    }
    let area = 0.5 * a;
    if area.abs() < 1e-9 {
        let sum = poly.iter().copied().fold(DVec2::ZERO, |acc, pt| acc + pt);
        (0.0, sum / (n as f64))
    } else {
        (area.abs(), DVec2::new(cx / (6.0 * area), cy / (6.0 * area)))
    }
}

pub fn signed_polygon_area(poly: &[DVec2]) -> f64 {
    let n = poly.len();
    let mut sum = 0.0;
    for i in 0..n {
        let (p, q) = (poly[i], poly[(i + 1) % n]);
        sum += p.x * q.y - q.x * p.y;
    }
    0.5 * sum
}

pub fn remove_adjacent_duplicates(poly: &[DVec2]) -> Vec<DVec2> {
    let mut out: Vec<DVec2> = Vec::with_capacity(poly.len());
    for &p in poly {
        if out.last().is_none_or(|&last| (last - p).length_squared() > WELD_TOL_MM * WELD_TOL_MM) {
            out.push(p);
        }
    }
    if out.len() >= 2 && (out[0] - *out.last().unwrap()).length_squared() <= WELD_TOL_MM * WELD_TOL_MM {
        out.pop();
    }
    out
}

pub fn interior_edge_probe(poly_ccw: &[DVec2]) -> DVec2 {
    let (p0, p1) = (poly_ccw[0], poly_ccw[1]);
    let edge = (p1 - p0).normalize_or_zero();
    0.5 * (p0 + p1) + DVec2::new(-edge.y, edge.x) * 1e-3
}

pub fn point_in_polygon(pt: DVec2, poly: &[DVec2]) -> bool {
    let (mut inside, n) = (false, poly.len());
    let mut j = n - 1;
    for i in 0..n {
        let (pi, pj) = (poly[i], poly[j]);
        if ((pi.y > pt.y) != (pj.y > pt.y)) && (pt.x < (pj.x - pi.x) * (pt.y - pi.y) / (pj.y - pi.y) + pi.x) {
            inside = !inside;
        }
        j = i;
    }
    inside
}

/// What pass 1 of [`triangulate_ccw_polygon`] knows about the ear at a vertex.
#[derive(Clone, Copy, PartialEq)]
enum Ear {
    Unknown,
    Flat,
    Blocked,
    /// Can be clipped; its score (smallest first).
    Free(f64),
}

pub fn triangulate_ccw_polygon(poly: &[DVec2]) -> Vec<[DVec2; 3]> {
    let mut tris = Vec::new();
    if poly.len() < 3 { return tris; }
    let mut indices: Vec<usize> = (0..poly.len()).collect();
    let mut guard = poly.len() * poly.len() + 16;
    // Clipping a vertex changes the ears of its two neighbours, and frees those it was inside of.
    let mut ears = vec![Ear::Unknown; poly.len()];
    let clip = |indices: &mut Vec<usize>, ears: &mut [Ear], k: usize| {
        let gone = poly[indices.remove(k)];
        let m = indices.len();
        ears[indices[(k + m - 1) % m]] = Ear::Unknown;
        ears[indices[k % m]] = Ear::Unknown;
        for k in 0..m {
            let (a, b, c) = (poly[indices[(k + m - 1) % m]], poly[indices[k]], poly[indices[(k + 1) % m]]);
            if ears[indices[k]] == Ear::Blocked && point_in_triangle(gone, a, b, c) {
                ears[indices[k]] = Ear::Unknown;
            }
        }
    };
    while indices.len() > 3 && guard > 0 {
        guard -= 1;
        let m = indices.len();

        let get_tri = |k: usize| -> (usize, usize, usize, DVec2, DVec2, DVec2, f64) {
            let ia = indices[(k + m - 1) % m];
            let ib = indices[k];
            let ic = indices[(k + 1) % m];
            let (a, b, c) = (poly[ia], poly[ib], poly[ic]);
            let cross = (b - a).perp_dot(c - a);
            (ia, ib, ic, a, b, c, cross)
        };

        // Pass 1: Strict convex ear (area > 1e-7 => cross > 2e-7) with no vertices inside.
        // Select the ear with the best score: shortest diagonal / best min angle to avoid long skinny triangles.
        for k in 0..m {
            let (ia, ib, ic, a, b, c, cross) = get_tri(k);
            if ears[ib] != Ear::Unknown {
                continue;
            }
            let free = cross > 2e-7
                && !indices.iter().any(|&ip| ip != ia && ip != ib && ip != ic && point_in_triangle(poly[ip], a, b, c));
            ears[ib] = if cross <= 2e-7 {
                Ear::Flat
            } else if free {
                Ear::Free((c - a).length_squared() / (triangle_min_angle(a, b, c) + 1e-3))
            } else {
                Ear::Blocked
            };
        }
        let mut best_pass1: Option<(usize, f64)> = None;
        for (k, ib) in indices.iter().enumerate() {
            if let Ear::Free(score) = ears[*ib]
                && best_pass1.is_none_or(|(_, best_s)| score < best_s)
            {
                best_pass1 = Some((k, score));
            }
        }

        if let Some((best_k, _)) = best_pass1 {
            let (_, _, _, a, b, c, _) = get_tri(best_k);
            tris.push([a, b, c]);
            clip(&mut indices, &mut ears, best_k);
            continue;
        }

        // Pass 2: Slightly relaxed tolerance for bridge slit vertices (area > 1e-9 => cross > 2e-9),
        // ignoring vertices coincident with the triangle's own corners within 1e-5.
        let mut best_pass2: Option<(usize, f64)> = None;
        for k in 0..m {
            let (ia, ib, ic, a, b, c, cross) = get_tri(k);
            if cross <= 2e-9 { continue; }
            let any_inside = indices.iter().any(|&ip| {
                if ip == ia || ip == ib || ip == ic { return false; }
                let p = poly[ip];
                if (p - a).length_squared() <= 1e-10
                    || (p - b).length_squared() <= 1e-10
                    || (p - c).length_squared() <= 1e-10
                {
                    return false;
                }
                point_in_triangle(p, a, b, c)
            });
            if !any_inside {
                let diag_sq = (c - a).length_squared();
                let min_ang = triangle_min_angle(a, b, c);
                let score = diag_sq / (min_ang + 1e-3);
                if best_pass2.is_none_or(|(_, best_s)| score < best_s) {
                    best_pass2 = Some((k, score));
                }
            }
        }

        if let Some((best_k, _)) = best_pass2 {
            let (_, _, _, a, b, c, _) = get_tri(best_k);
            tris.push([a, b, c]);
            clip(&mut indices, &mut ears, best_k);
            continue;
        }

        // Pass 3: Least-bad convex vertex so ear-clipping NEVER aborts early leaving missing unmeshed regions.
        let mut best_pass3: Option<(usize, usize, f64)> = None;
        for k in 0..m {
            let (ia, ib, ic, a, b, c, cross) = get_tri(k);
            if cross <= 1e-12 { continue; }
            let inside_count = indices.iter().filter(|&&ip| {
                if ip == ia || ip == ib || ip == ic { return false; }
                let p = poly[ip];
                if (p - a).length_squared() <= 1e-10
                    || (p - b).length_squared() <= 1e-10
                    || (p - c).length_squared() <= 1e-10
                {
                    return false;
                }
                point_in_triangle(p, a, b, c)
            }).count();
            if best_pass3.is_none_or(|(_, min_inside, max_cross)| {
                inside_count < min_inside || (inside_count == min_inside && cross > max_cross)
            }) {
                best_pass3 = Some((k, inside_count, cross));
            }
        }

        if let Some((best_k, _, _)) = best_pass3 {
            let (_, _, _, a, b, c, _) = get_tri(best_k);
            tris.push([a, b, c]);
            clip(&mut indices, &mut ears, best_k);
            continue;
        }

        // Every remaining vertex is collinear or reflex: drop one without emitting a
        // (zero-area or clockwise) triangle.
        clip(&mut indices, &mut ears, 0);
    }
    if indices.len() == 3 {
        let (a, b, c) = (poly[indices[0]], poly[indices[1]], poly[indices[2]]);
        if (b - a).perp_dot(c - a) > 0.0 { tris.push([a, b, c]); }
    }
    tris
}

pub fn triangle_min_angle(a: DVec2, b: DVec2, c: DVec2) -> f64 {
    let la = (c - b).length();
    let lb = (a - c).length();
    let lc = (b - a).length();
    if la < 1e-9 || lb < 1e-9 || lc < 1e-9 { return 0.0; }
    let cos_a = ((lb * lb + lc * lc - la * la) / (2.0 * lb * lc)).clamp(-1.0, 1.0);
    let cos_b = ((la * la + lc * lc - lb * lb) / (2.0 * la * lc)).clamp(-1.0, 1.0);
    let cos_c = ((la * la + lb * lb - lc * lc) / (2.0 * la * lb)).clamp(-1.0, 1.0);
    cos_a.acos().min(cos_b.acos()).min(cos_c.acos())
}

pub fn point_in_triangle(p: DVec2, a: DVec2, b: DVec2, c: DVec2) -> bool {
    if (p - a).length_squared() <= 1e-8 || (p - b).length_squared() <= 1e-8 || (p - c).length_squared() <= 1e-8 {
        return false;
    }
    let c1 = (b - a).perp_dot(p - a);
    let c2 = (c - b).perp_dot(p - b);
    let c3 = (a - c).perp_dot(p - c);
    c1 >= -1e-9 && c2 >= -1e-9 && c3 >= -1e-9
}

pub fn segments_intersect(p1: DVec2, p2: DVec2, a: DVec2, b: DVec2) -> bool {
    let v1 = p2 - p1;
    let v2 = b - a;
    let denom = v1.perp_dot(v2);
    if denom.abs() < 1e-9 {
        let diff = a - p1;
        if diff.perp_dot(v1).abs() < 1e-7 {
            let l1_sq = v1.length_squared();
            if l1_sq < 1e-12 { return false; }
            let ta = diff.dot(v1) / l1_sq;
            let tb = (b - p1).dot(v1) / l1_sq;
            let (t_min, t_max) = if ta < tb { (ta, tb) } else { (tb, ta) };
            return t_max > 1e-4 && t_min < 1.0 - 1e-4;
        }
        return false;
    }
    let t = (a - p1).perp_dot(v2) / denom;
    let u = (a - p1).perp_dot(v1) / denom;
    t > 1e-4 && t < 1.0 - 1e-4 && u > 1e-4 && u < 1.0 - 1e-4
}

/// Inclusive crossing test for hole bridges: a bridge that crosses an edge, or passes
/// through one of its vertices (within 1e-6 mm), is blocked. `segments_intersect` ignores
/// hits within 1e-4 of an edge end, which let bridges slip through hole vertices and
/// produced crossing (non-simple) bridged polygons.
fn bridge_blocked_by(p1: DVec2, p2: DVec2, a: DVec2, b: DVec2) -> bool {
    const TOUCH_MM: f64 = 1e-6;
    let side = |o: DVec2, d: DVec2, q: DVec2| -> f64 {
        let len = d.length();
        if len < 1e-12 { return 0.0; }
        let dist = d.perp_dot(q - o) / len;
        if dist.abs() <= TOUCH_MM { 0.0 } else { dist }
    };
    let (d1, d2) = (side(p1, p2 - p1, a), side(p1, p2 - p1, b));
    let (d3, d4) = (side(a, b - a, p1), side(a, b - a, p2));
    if d1 == 0.0 && d2 == 0.0 {
        return segments_intersect(p1, p2, a, b);
    }
    let on = |q: DVec2, s0: DVec2, s1: DVec2| -> bool {
        let d = s1 - s0;
        let t = (q - s0).dot(d) / d.length_squared().max(1e-24);
        (-1e-9..=1.0 + 1e-9).contains(&t)
    };
    if d1 * d2 < 0.0 && d3 * d4 < 0.0 { return true; }
    (d1 == 0.0 && on(a, p1, p2)) || (d2 == 0.0 && on(b, p1, p2))
        || (d3 == 0.0 && on(p1, a, b)) || (d4 == 0.0 && on(p2, a, b))
}

pub fn bridge_valid(p1: DVec2, p2: DVec2, outer: &[DVec2], hole: &[DVec2]) -> bool {
    let v = p2 - p1;
    if v.length_squared() < 1e-8 { return true; }
    for i in 0..outer.len() {
        let (a, b) = (outer[i], outer[(i + 1) % outer.len()]);
        if (a - p1).length_squared() < 1e-8 || (b - p1).length_squared() < 1e-8
            || (a - p2).length_squared() < 1e-8 || (b - p2).length_squared() < 1e-8 {
            continue;
        }
        if bridge_blocked_by(p1, p2, a, b) { return false; }
    }
    for i in 0..hole.len() {
        let (a, b) = (hole[i], hole[(i + 1) % hole.len()]);
        if (a - p1).length_squared() < 1e-8 || (b - p1).length_squared() < 1e-8
            || (a - p2).length_squared() < 1e-8 || (b - p2).length_squared() < 1e-8 {
            continue;
        }
        if bridge_blocked_by(p1, p2, a, b) { return false; }
    }
    true
}

pub fn bridge_valid_with_all_holes(
    p1: DVec2,
    p2: DVec2,
    cur_outer: &[DVec2],
    current_hole: &[DVec2],
    all_holes: &[Vec<DVec2>],
    outer_ccw: &[DVec2],
) -> bool {
    let v = p2 - p1;
    if v.length_squared() < 1e-8 {
        return true;
    }

    let n_out = cur_outer.len();
    for i in 0..n_out {
        let (a, b) = (cur_outer[i], cur_outer[(i + 1) % n_out]);
        if (a - p1).length_squared() < 1e-8 || (b - p1).length_squared() < 1e-8
            || (a - p2).length_squared() < 1e-8 || (b - p2).length_squared() < 1e-8 {
            continue;
        }
        if bridge_blocked_by(p1, p2, a, b) {
            return false;
        }
    }

    let n_hole = current_hole.len();
    for i in 0..n_hole {
        let (a, b) = (current_hole[i], current_hole[(i + 1) % n_hole]);
        if (a - p1).length_squared() < 1e-8 || (b - p1).length_squared() < 1e-8
            || (a - p2).length_squared() < 1e-8 || (b - p2).length_squared() < 1e-8 {
            continue;
        }
        if bridge_blocked_by(p1, p2, a, b) {
            return false;
        }
    }

    for h in all_holes {
        let nh = h.len();
        for i in 0..nh {
            let (a, b) = (h[i], h[(i + 1) % nh]);
            if (a - p1).length_squared() < 1e-8 || (b - p1).length_squared() < 1e-8
                || (a - p2).length_squared() < 1e-8 || (b - p2).length_squared() < 1e-8 {
                continue;
            }
            if bridge_blocked_by(p1, p2, a, b) {
                return false;
            }
        }
    }

    let mid = 0.5 * (p1 + p2);
    if !point_in_polygon(mid, outer_ccw) {
        return false;
    }
    if point_in_polygon(mid, current_hole) {
        return false;
    }
    for h in all_holes {
        if point_in_polygon(mid, h) {
            return false;
        }
    }

    true
}
