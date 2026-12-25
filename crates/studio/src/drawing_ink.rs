//! The lines of a drawing's views, ready to paint. A view of a whole machine has many thousands of
//! curves: they are turned into triangles once, and again only for other geometry or another zoom.

use std::collections::HashMap;
use std::sync::Arc;

use egui::epaint::{Mesh, TessellationOptions, Tessellator};
use egui::{Pos2, Shape, Stroke, pos2};
use inventia_protocol::{DrawingCurve, DrawingViewGeometry};

use crate::drawing_tab::curve_points;

/// Detail finer than this (points) is left out.
const FINE: f32 = 0.35;

#[derive(Clone, PartialEq)]
struct Key {
    epoch: u64,
    curves: (usize, usize),
    px_per_mm: f32,
    pixels_per_point: f32,
}

struct View {
    key: Key,
    /// Around the view's own origin; `at` is where `mesh` has it now.
    mesh: Arc<Mesh>,
    at: Pos2,
    bounds: Option<([f64; 2], [f64; 2])>,
    /// The zoom asked for last; `mesh` is stretched to it while it changes.
    zoom: f32,
}

#[derive(Default)]
pub struct Ink {
    views: HashMap<u64, View>,
}

/// `pts` without the ones too close to the one before.
fn thin(pts: impl Iterator<Item = Pos2>) -> Vec<Pos2> {
    let mut out: Vec<Pos2> = Vec::new();
    let mut last = None;
    for p in pts {
        if out.last().is_none_or(|q| q.distance(p) >= FINE) {
            out.push(p);
            last = None;
        } else {
            last = Some(p);
        }
    }
    // It ends where it ends.
    if let (Some(p), Some(end)) = (last, out.last_mut()) {
        *end = p;
    }
    out
}

impl Ink {
    /// The shape of a view whose origin is at `at` on the screen, `px_per_mm` points for each mm
    /// of the model, and its bounds in view mm.
    pub fn view(&mut self, epoch: u64, g: &DrawingViewGeometry, at: Pos2, px_per_mm: f32, pixels_per_point: f32, strokes: (Stroke, Stroke)) -> (Shape, Option<([f64; 2], [f64; 2])>) {
        let key = Key { epoch, curves: (g.visible.len(), g.hidden.len()), px_per_mm, pixels_per_point };
        // While the wheel turns, the lines are stretched; they are made anew when it rests.
        let zooming = |v: &View| Key { px_per_mm, ..v.key.clone() } == key && v.zoom != px_per_mm;
        if self.views.get(&g.view_id).is_none_or(|v| v.key != key && !zooming(v)) {
            self.views.insert(g.view_id, build(g, key, strokes));
        }
        let v = self.views.get_mut(&g.view_id).expect("just made");
        if v.zoom != px_per_mm {
            let by = px_per_mm / v.zoom;
            for p in &mut Arc::make_mut(&mut v.mesh).vertices {
                p.pos = v.at + (p.pos - v.at) * by;
            }
            v.zoom = px_per_mm;
        }
        if v.at != at {
            Arc::make_mut(&mut v.mesh).translate(at - v.at);
            v.at = at;
        }
        (Shape::Mesh(Arc::clone(&v.mesh)), v.bounds)
    }

    /// Whether lines are stretched for now: another frame is needed.
    pub fn unsettled(&self) -> bool {
        self.views.values().any(|v| v.zoom != v.key.px_per_mm)
    }

    /// Forgets views that are not in `ids`.
    pub fn keep(&mut self, ids: impl Fn(u64) -> bool) {
        self.views.retain(|id, _| ids(*id));
    }
}

fn build(g: &DrawingViewGeometry, key: Key, (visible, hidden): (Stroke, Stroke)) -> View {
    let mut mesh = Mesh::default();
    let mut t = Tessellator::new(key.pixels_per_point, TessellationOptions::default(), [1, 1], Vec::new());
    let (mut min, mut max) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
    let mut points = |c: &DrawingCurve| {
        let pts = curve_points(c);
        for p in &pts {
            for k in 0..2 {
                min[k] = min[k].min(p[k]);
                max[k] = max[k].max(p[k]);
            }
        }
        thin(pts.into_iter().map(|p| pos2(p[0] as f32 * key.px_per_mm, -p[1] as f32 * key.px_per_mm)))
    };
    // Hidden lines first: where they meet, the visible ones are on top.
    for c in &g.hidden {
        let pts = points(c);
        if pts.len() > 1 {
            for s in Shape::dashed_line(&pts, hidden, 5.0, 3.0) {
                t.tessellate_shape(s, &mut mesh);
            }
        }
    }
    for c in &g.visible {
        let pts = points(c);
        if pts.len() > 1 {
            t.tessellate_shape(Shape::line(pts, visible), &mut mesh);
        }
    }
    View { zoom: key.px_per_mm, key, mesh: Arc::new(mesh), at: pos2(0.0, 0.0), bounds: min[0].is_finite().then_some((min, max)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;

    #[test]
    fn lines_are_made_once_and_follow_the_view() {
        let mut g = DrawingViewGeometry { view_id: 7, ..Default::default() };
        g.visible = vec![DrawingCurve::Line { a: [0.0, 0.0], b: [100.0, 50.0] }, DrawingCurve::Polyline((0..=5000).map(|i| [f64::from(i) * 0.01, 60.0]).collect())];
        g.hidden = vec![DrawingCurve::Line { a: [0.0, 0.0], b: [40.0, 0.0] }];
        let strokes = (Stroke::new(1.0_f32, egui::Color32::BLACK), Stroke::new(1.0_f32, egui::Color32::GRAY));
        let mut ink = Ink::default();
        let mut mesh = |at: Pos2, epoch: u64, zoom: f32| match ink.view(epoch, &g, at, zoom, 1.0, strokes) {
            (Shape::Mesh(m), Some(b)) => (m, b),
            _ => panic!(),
        };
        let (a, bounds) = mesh(pos2(10.0, 200.0), 1, 1.0);
        assert_eq!(bounds, ([0.0, 0.0], [100.0, 60.0]));
        let r = a.calc_bounds();
        assert!((r.min - pos2(10.0, 140.0)).length() < 3.0 && (r.max - pos2(110.0, 200.0)).length() < 3.0, "{r:?}");
        assert!(a.vertices.len() < 1500, "fine detail is left out: {}", a.vertices.len());
        assert!(Arc::ptr_eq(&a, &mesh(pos2(10.0, 200.0), 1, 1.0).0), "nothing changed: the same one");
        let b = mesh(pos2(30.0, 190.0), 1, 1.0).0;
        assert!((b.calc_bounds().min - r.min - vec2(20.0, -10.0)).length() < 1e-3);
        // Stretched at first, then made for this zoom.
        let (c, d) = (mesh(pos2(0.0, 0.0), 1, 2.0).0, mesh(pos2(0.0, 0.0), 1, 2.0).0);
        assert!((c.calc_bounds().width() - d.calc_bounds().width()).abs() < 4.0);
        assert!(d.calc_bounds().width() > 1.9 * r.width() - 4.0 && !Arc::ptr_eq(&c, &d));
        assert!(!ink.unsettled());
    }
}
