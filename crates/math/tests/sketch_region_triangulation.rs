//! Every triangle that `triangulate_region` emits must lie inside its
//! region, and the triangles must cover exactly the region area. A stray
//! triangle breaks both.

use inventia_math::polygon2d::{SketchRegion, extract_sketch_regions, point_in_polygon, triangulate_region};
use inventia_math::sketch_types::SketchCurve;
use inventia_math::DVec2;

fn tri_area(t: &[DVec2; 3]) -> f64 {
    0.5 * (t[1] - t[0]).perp_dot(t[2] - t[0])
}

fn region_contains(r: &SketchRegion, p: DVec2) -> bool {
    point_in_polygon(p, &r.outer_ccw) && !r.holes_ccw.iter().any(|h| point_in_polygon(p, h))
}

/// Returns a description of the first violation, or `None` when every region is clean.
fn check_regions(regions: &[SketchRegion]) -> Option<String> {
    for r in regions {
        let tris = triangulate_region(r);
        let mut sum = 0.0;
        for t in &tris {
            let a = tri_area(t);
            if a < -1e-9 {
                return Some(format!("region {} has a clockwise triangle {:?} (area {a})", r.index, t));
            }
            sum += a.abs();
            // Skip slivers whose centroid sits on the boundary (point-in-polygon is ambiguous there).
            if a > 1e-6 {
                let c = (t[0] + t[1] + t[2]) / 3.0;
                if !region_contains(r, c) {
                    return Some(format!("region {}: triangle {:?} (area {a}) has its centroid outside", r.index, t));
                }
            }
        }
        let rel = (sum - r.area_mm2).abs() / r.area_mm2.max(1e-9);
        if rel > 1e-6 {
            return Some(format!(
                "region {}: triangle area {sum} != region area {} (rel {rel:e}, {} holes)",
                r.index,
                r.area_mm2,
                r.holes_ccw.len()
            ));
        }
    }
    None
}

fn square_and_circles(half: f64, circles: &[(DVec2, f64)]) -> (Vec<DVec2>, Vec<SketchCurve>) {
    let mut pts = vec![
        DVec2::new(-half, -half),
        DVec2::new(half, -half),
        DVec2::new(half, half),
        DVec2::new(-half, half),
    ];
    let mut curves = vec![
        SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
        SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
        SketchCurve::Line { id: 3, start_idx: 2, end_idx: 3 },
        SketchCurve::Line { id: 4, start_idx: 3, end_idx: 0 },
    ];
    for (k, &(c, r)) in circles.iter().enumerate() {
        pts.push(c);
        curves.push(SketchCurve::Circle { id: 10 + k as u32, center_idx: pts.len() - 1, radius_mm: r });
    }
    (pts, curves)
}

/// Five circles and a square, measured off a screenshot of the bug (1 px = 0.1 mm, origin at the
/// middle circle's center).
#[test]
fn image1_overlapping_circles_and_square_triangulate_inside_regions() {
    let px = |x: f64, y: f64| DVec2::new((x - 1032.0) / 10.0, -(y - 730.0) / 10.0);
    let circles = [
        (px(668.0, 830.0), 66.0),
        (px(905.0, 503.0), 40.3),
        (px(1097.0, 483.0), 19.3),
        (px(1031.0, 730.0), 25.6),
        (px(1104.0, 1325.0), 48.3),
    ];
    // The square (x 625..1438 px, y 324..1136 px) is centered on the origin.
    let (pts, curves) = square_and_circles(40.6, &circles);
    let (_, regions) = extract_sketch_regions(&pts, &curves);
    assert!(regions.len() >= 12, "expected at least 12 regions, got {}", regions.len());
    if let Some(msg) = check_regions(&regions) {
        panic!("{msg}");
    }
}

/// Randomized overlapping circles crossing a square (deterministic LCG seeds).
#[test]
fn randomized_overlapping_circles_triangulate_inside_regions() {
    let mut state: u64 = 0x4_003;
    let mut next = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((state >> 11) as f64) / ((1u64 << 53) as f64)
    };
    let mut failures = Vec::new();
    for case in 0..300 {
        let n = 2 + (next() * 7.0) as usize;
        let circles: Vec<(DVec2, f64)> = (0..n)
            .map(|_| (DVec2::new(next() * 120.0 - 60.0, next() * 120.0 - 60.0), 2.0 + next() * 70.0))
            .collect();
        let (pts, curves) = square_and_circles(40.0, &circles);
        let (_, regions) = extract_sketch_regions(&pts, &curves);
        if let Some(msg) = check_regions(&regions) {
            failures.push(format!("case {case}: {msg}"));
        }
    }
    assert!(failures.is_empty(), "{} failing cases:\n{}", failures.len(), failures.join("\n"));
}

