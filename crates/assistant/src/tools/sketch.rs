//! `add_sketch`: shapes in plain terms (rectangle, circle, slot, ...) to the points, curves,
//! constraints and dimensions of a `SketchData`, so a person can edit the result like a sketch
//! they drew: rectangles stay rectangular and sizes are real dimensions.

use inventia_math::{DVec2, DimensionKind, SketchConstraint, SketchCurve, eval_cad_expression};
use inventia_protocol::{SketchData, SketchPlaneRef};
use serde_json::Value;

/// Shape list for the tool's description.
pub const SHAPES_HELP: &str = r##"Shapes (mm, in the sketch plane's own x / y): {"rect": {"x": 0, "y": 0, "width": 40, "height": 20}} (x, y = lower left corner; or "center": [cx, cy] instead: then it stays centred when resized), {"circle": {"center": [20, 10], "diameter": 10}}, {"hole_circle": {"center": [0, 0], "radius": 25, "count": 6, "diameter": 5, "start_deg": 0}} (equal holes around a point), {"hole_grid": {"center": [0, 0], "columns": 2, "rows": 2, "dx": 60, "dy": 30, "diameter": 5}} (dx, dy = distance between neighbours), {"slot": {"from": [0, 0], "to": [20, 0], "width": 6}}, {"polygon": {"center": [0, 0], "sides": 6, "diameter": 20}} (corner to corner), {"polyline": {"points": [[0,0],[10,0,2],[10,5]], "closed": true}} (a third number rounds that corner with this radius, tangent to both lines), {"arc": {"center": [0,0], "start": [5,0], "end": [0,5], "ccw": true, "tangent": true}} (tangent: stays smooth where it meets the lines and arcs at its ends), {"spline": {"points": [[0,0],[10,4],[20,0]], "closed": false}} (a smooth curve through all points; closed: smooth all round. Ending it on its first point makes a closed outline with a sharp corner there, such as a wing section). Any shape takes "construction": true. Every size and position may be a formula with variables, e.g. "center": ["#width / 2", 10], so it moves along when a variable changes. Round the edges of a solid with a Fillet."##;

/// Fields each shape takes.
const FIELDS: &[(&str, &[&str])] = &[
    ("rect", &["x", "y", "center", "width", "height"]),
    ("circle", &["center", "diameter"]),
    ("hole_circle", &["center", "radius", "count", "diameter", "start_deg"]),
    ("hole_grid", &["center", "columns", "rows", "dx", "dy", "diameter"]),
    ("slot", &["from", "to", "width"]),
    ("polygon", &["center", "sides", "diameter"]),
    ("polyline", &["points", "closed"]),
    ("spline", &["points", "closed"]),
    ("arc", &["center", "start", "end", "ccw", "tangent"]),
];

/// Longest accepted shape list.
const MAX_SHAPES: usize = 2000;

struct Builder<'a> {
    s: SketchData,
    vars: &'a [(String, f64)],
    next_dim: u32,
    /// Points that already have a place.
    placed: Vec<usize>,
    /// Arcs to make tangent to their neighbours once everything is drawn.
    smooth: Vec<u32>,
}

/// A size or coordinate: its value and, when it was given as an expression, the text.
type Size = (f64, Option<String>);

/// `a + k * b`, as text too when one of them is a formula.
fn sum(a: &Size, k: f64, b: &Size) -> Size {
    let text = |s: &Size| s.1.clone().unwrap_or_else(|| s.0.to_string());
    let formula = (a.1.is_some() || (b.1.is_some() && k != 0.0)).then(|| format!("({}) + ({k}) * ({})", text(a), text(b)));
    (a.0 + k * b.0, formula)
}

impl Builder<'_> {
    fn point(&mut self, p: DVec2) -> usize {
        if let Some(i) = self.s.points.iter().position(|q| (*q - p).length() < 1e-6) {
            return i;
        }
        self.s.points.push(p);
        self.s.points.len() - 1
    }

    fn id(&mut self) -> u32 {
        let id = self.s.next_curve_id_counter;
        self.s.next_curve_id_counter += 1;
        id
    }

    fn free_line(&mut self, a: usize, b: usize) -> u32 {
        let id = self.id();
        self.s.curves.push(SketchCurve::Line { id, start_idx: a, end_idx: b });
        id
    }

    /// A line that stays horizontal or vertical when it is drawn so.
    fn line(&mut self, a: usize, b: usize) -> u32 {
        let id = self.free_line(a, b);
        let (p, q) = (self.s.points[a], self.s.points[b]);
        if (p.y - q.y).abs() < 1e-9 {
            self.s.constraints.push(SketchConstraint::Horizontal { p0: a, p1: b });
        } else if (p.x - q.x).abs() < 1e-9 {
            self.s.constraints.push(SketchConstraint::Vertical { p0: a, p1: b });
        }
        id
    }

    fn dimension(&mut self, kind: DimensionKind, (value_mm, expression): Size, label_pos_uv: DVec2) {
        let id = self.next_dim;
        self.next_dim += 1;
        self.s.constraints.push(SketchConstraint::Dimension {
            id,
            kind,
            value_mm,
            label_pos_uv,
            driven: false,
            tolerance: None,
            expression,
        });
    }

    /// A number or a formula.
    fn value(&self, v: Option<&Value>, key: &str) -> Result<Size, String> {
        let (v, text) = match v {
            Some(Value::Number(n)) => (n.as_f64().unwrap_or(f64::NAN), None),
            Some(Value::String(t)) => (eval_cad_expression(t, self.vars, false).map_err(|e| format!("{key} {t:?}: {e}"))?, Some(t.clone())),
            _ => return Err(format!("{key} is required (mm, or an expression such as \"#width\")")),
        };
        if v.is_finite() { Ok((v, text)) } else { Err(format!("{key} is not a number")) }
    }

    fn size(&self, shape: &Value, key: &str) -> Result<Size, String> {
        let v = self.value(shape.get(key), key)?;
        if v.0 > 1e-6 { Ok(v) } else { Err(format!("{key} must be larger than 0, got {}", v.0)) }
    }

    /// `[x, y]` whose numbers may be formulas.
    fn position(&self, shape: &Value, key: &str) -> Result<[Size; 2], String> {
        match shape.get(key).and_then(Value::as_array).map(Vec::as_slice) {
            Some([x, y]) => Ok([self.value(Some(x), key)?, self.value(Some(y), key)?]),
            _ => Err(format!("{key} must be [x, y]")),
        }
    }

    /// Holds point `i` at `at`: pinned, or dimensioned from the sketch origin where a formula
    /// gives the coordinate, so it follows the variables.
    fn place(&mut self, i: usize, at: &[Size; 2]) -> Result<(), String> {
        if self.placed.contains(&i) {
            return Ok(());
        }
        self.placed.push(i);
        let uv = DVec2::new(at[0].0, at[1].0);
        if at.iter().all(|c| c.1.is_none()) {
            self.s.constraints.push(SketchConstraint::FixPoint { pt_idx: i, target_uv: uv });
            return Ok(());
        }
        let origin = self.point(DVec2::ZERO);
        if origin == i {
            return Err("a position given by a formula must not be exactly at the origin (0, 0)".into());
        }
        if !self.s.constraints.iter().any(|c| matches!(c, SketchConstraint::FixPoint { pt_idx, .. } if *pt_idx == origin)) {
            self.s.constraints.push(SketchConstraint::FixPoint { pt_idx: origin, target_uv: DVec2::ZERO });
        }
        for (axis, c) in at.iter().enumerate() {
            // A dimension is a distance: on the negative side it measures the other way round.
            let size = if c.0 < 0.0 { (-c.0, c.1.as_ref().map(|t| format!("-({t})"))) } else { c.clone() };
            let label = uv * 0.5;
            match (axis, c.1.is_none() && c.0.abs() < 1e-9) {
                (0, true) => self.s.constraints.push(SketchConstraint::Vertical { p0: origin, p1: i }),
                (_, true) => self.s.constraints.push(SketchConstraint::Horizontal { p0: origin, p1: i }),
                (0, false) => self.dimension(DimensionKind::Horizontal { p0: origin, p1: i }, size, label),
                (_, false) => self.dimension(DimensionKind::Vertical { p0: origin, p1: i }, size, label),
            }
        }
        Ok(())
    }

    fn circle(&mut self, at: &[Size; 2], d: Size) -> Result<(), String> {
        let c = DVec2::new(at[0].0, at[1].0);
        let center_idx = self.point(c);
        let id = self.id();
        self.s.curves.push(SketchCurve::Circle { id, center_idx, radius_mm: d.0 / 2.0 });
        self.place(center_idx, at)?;
        let label = c + DVec2::splat(0.7 * d.0);
        self.dimension(DimensionKind::Diameter { curve_id: id }, d, label);
        Ok(())
    }

    /// Corners as `[x, y]` or `[x, y, radius]`. With a formula anywhere every corner is held in
    /// place, so the outline follows the variables; otherwise it can be dragged by its points.
    fn polyline(&mut self, a: &Value) -> Result<(), String> {
        let raw = a.get("points").and_then(Value::as_array).filter(|p| p.len() >= 2).ok_or("points needs at least two [x, y]")?;
        let mut corners: Vec<([Size; 2], Option<Size>)> = Vec::with_capacity(raw.len());
        for p in raw {
            let p = p.as_array().filter(|p| (2..=3).contains(&p.len())).ok_or("points must be [x, y] or [x, y, corner radius]")?;
            let radius = p.get(2).map(|r| self.value(Some(r), "corner radius")).transpose()?.filter(|r| r.0 != 0.0);
            corners.push(([self.value(p.first(), "points")?, self.value(p.get(1), "points")?], radius));
        }
        let mut closed = a.get("closed").and_then(Value::as_bool).unwrap_or(false);
        if closed && corners.len() > 2 && (uv(&corners[0].0) - uv(&corners[corners.len() - 1].0)).length() < 1e-6 {
            corners.pop();
        } else if corners.len() < 3 {
            closed = false;
        }
        let n = corners.len();
        let at: Vec<DVec2> = corners.iter().map(|c| uv(&c.0)).collect();
        let sides = if closed { n } else { n - 1 };
        if (0..sides).any(|i| (at[i] - at[(i + 1) % n]).length() < 1e-6) {
            return Err("two points in a row are the same".into());
        }
        let formula = corners.iter().any(|c| is_formula(&c.0) || c.1.as_ref().is_some_and(|r| r.1.is_some()));
        // Where the outline reaches and leaves each corner, and the arc between.
        let mut ends = Vec::with_capacity(n);
        let mut cut = vec![0.0; n];
        for i in 0..n {
            let Some(r) = corners[i].1.clone() else {
                let p = self.point(at[i]);
                ends.push((p, p, None));
                continue;
            };
            if !closed && (i == 0 || i == n - 1) {
                return Err("the first and last point of an open polyline cannot be rounded".into());
            }
            let (u, v) = ((at[(i + n - 1) % n] - at[i]).normalize(), (at[(i + 1) % n] - at[i]).normalize());
            let half = 0.5 * u.dot(v).clamp(-1.0, 1.0).acos();
            if r.0 < 0.0 || !(1e-4..std::f64::consts::FRAC_PI_2 - 1e-4).contains(&half) {
                return Err(format!("the corner at [{}, {}] cannot be rounded", at[i].x, at[i].y));
            }
            cut[i] = r.0 / half.tan();
            let (p, q) = (self.point(at[i] + u * cut[i]), self.point(at[i] + v * cut[i]));
            let center_idx = self.point(at[i] + (u + v).normalize() * (r.0 / half.sin()));
            let id = self.id();
            self.s.curves.push(SketchCurve::Arc { id, center_idx, start_idx: p, end_idx: q, ccw: u.perp_dot(v) < 0.0 });
            let label = at[i] + (u + v).normalize() * r.0;
            self.dimension(DimensionKind::Radius { curve_id: id }, r, label);
            ends.push((p, q, Some(id)));
        }
        let mut lines = vec![None; n];
        for i in 0..sides {
            let j = (i + 1) % n;
            let left = (at[j] - at[i]).length() - cut[i] - cut[j];
            if left < -1e-6 {
                return Err(format!("the corner radii do not fit between [{}, {}] and [{}, {}]", at[i].x, at[i].y, at[j].x, at[j].y));
            }
            if left > 1e-6 {
                let id = if formula { self.free_line(ends[i].1, ends[j].0) } else { self.line(ends[i].1, ends[j].0) };
                lines[i] = Some(id);
                for curve_b in [ends[i].2, ends[j].2].into_iter().flatten() {
                    self.s.constraints.push(SketchConstraint::Tangent { curve_a: id, curve_b });
                }
            }
        }
        if formula {
            for i in 0..n {
                let mut p = ends[i].0;
                if ends[i].2.is_some() {
                    // The sharp corner is where the two sides would meet.
                    p = self.point(at[i]);
                    for curve_id in [lines[(i + n - 1) % n], lines[i]].into_iter().flatten() {
                        self.s.constraints.push(SketchConstraint::PointOnCurve { pt_idx: p, curve_id });
                    }
                }
                self.place(p, &corners[i].0)?;
            }
        }
        Ok(())
    }

    fn spline(&mut self, a: &Value) -> Result<(), String> {
        let raw = a.get("points").and_then(Value::as_array).filter(|p| p.len() >= 2).ok_or("points needs at least two [x, y]")?;
        let mut through: Vec<[Size; 2]> = Vec::with_capacity(raw.len());
        for p in raw {
            let p = p.as_array().filter(|p| p.len() == 2).ok_or("points must be [x, y]")?;
            through.push([self.value(p.first(), "points")?, self.value(p.get(1), "points")?]);
        }
        let closed = a.get("closed").and_then(Value::as_bool).unwrap_or(false);
        let same = |a: &[Size; 2], b: &[Size; 2]| (uv(a) - uv(b)).length() < 1e-6;
        if closed && through.len() > 2 && same(&through[0], &through[through.len() - 1]) {
            through.pop();
        }
        if through.windows(2).any(|w| same(&w[0], &w[1])) {
            return Err("two points in a row are the same".into());
        }
        if closed && through.len() < 3 {
            return Err("a closed spline needs at least three points".into());
        }
        let pts: Vec<usize> = through.iter().map(|p| self.point(uv(p))).collect();
        let first = self.id();
        let spans = inventia_math::spline_through(&pts, closed, first);
        for _ in 1..spans.len() {
            self.id();
        }
        self.s.curves.extend(spans);
        if through.iter().any(is_formula) {
            for (i, at) in pts.into_iter().zip(&through) {
                self.place(i, at)?;
            }
        }
        Ok(())
    }

    /// Tangent constraints of the arcs that asked for them, with whatever meets their ends.
    fn smooth_arcs(&mut self) {
        let ends = |c: &SketchCurve| match *c {
            SketchCurve::Line { id, start_idx, end_idx } | SketchCurve::Arc { id, start_idx, end_idx, .. } => Some((id, [start_idx, end_idx])),
            SketchCurve::Circle { .. } | SketchCurve::Spline { .. } => None,
        };
        let mut done: Vec<(u32, u32)> = Vec::new();
        for arc in std::mem::take(&mut self.smooth) {
            let Some((_, mine)) = self.s.curves.iter().filter_map(ends).find(|(id, _)| *id == arc) else { continue };
            for (other, theirs) in self.s.curves.iter().filter_map(ends) {
                if other != arc && mine.iter().any(|p| theirs.contains(p)) && !done.contains(&(other, arc)) {
                    done.push((arc, other));
                }
            }
        }
        self.s.constraints.extend(done.into_iter().map(|(curve_a, curve_b)| SketchConstraint::Tangent { curve_a, curve_b }));
    }

    fn shape(&mut self, kind: &str, a: &Value) -> Result<(), String> {
        match kind {
            "rect" => {
                let (w, h) = (self.size(a, "width")?, self.size(a, "height")?);
                let centre = a.get("center").is_some().then(|| self.position(a, "center")).transpose()?;
                let at = match &centre {
                    Some(c) => [sum(&c[0], -0.5, &w), sum(&c[1], -0.5, &h)],
                    None => [self.value(a.get("x"), "x")?, self.value(a.get("y"), "y")?],
                };
                let o = DVec2::new(at[0].0, at[1].0);
                let p = [o, o + DVec2::new(w.0, 0.0), o + DVec2::new(w.0, h.0), o + DVec2::new(0.0, h.0)].map(|p| self.point(p));
                for i in 0..4 {
                    self.line(p[i], p[(i + 1) % 4]);
                }
                match &centre {
                    // The middle of a dashed diagonal is what stays in place.
                    Some(c) => {
                        let mid = self.point(o + DVec2::new(w.0, h.0) / 2.0);
                        let diagonal = self.id();
                        self.s.curves.push(SketchCurve::Line { id: diagonal, start_idx: p[0], end_idx: p[2] });
                        self.s.construction_curves.push(diagonal);
                        self.s.constraints.push(SketchConstraint::Midpoint { pt_idx: mid, curve_id: diagonal });
                        self.place(mid, c)?;
                    }
                    None => self.place(p[0], &at)?,
                }
                self.dimension(DimensionKind::Horizontal { p0: p[0], p1: p[1] }, w.clone(), o + DVec2::new(w.0 / 2.0, -0.15 * h.0));
                self.dimension(DimensionKind::Vertical { p0: p[0], p1: p[3] }, h.clone(), o + DVec2::new(-0.15 * w.0, h.0 / 2.0));
            }
            "circle" => {
                let (c, d) = (self.position(a, "center")?, self.size(a, "diameter")?);
                self.circle(&c, d)?;
            }
            "hole_circle" => {
                let (c, r, d) = (self.position(a, "center")?, self.size(a, "radius")?, self.size(a, "diameter")?);
                let n = count(a, "count", 1)?;
                let start = a.get("start_deg").map_or(Ok(0.0), |_| num(a, "start_deg"))?;
                for i in 0..n {
                    let dir = DVec2::from_angle((start + 360.0 * i as f64 / n as f64).to_radians());
                    self.circle(&[sum(&c[0], tidy(dir.x), &r), sum(&c[1], tidy(dir.y), &r)], d.clone())?;
                }
            }
            "hole_grid" => {
                let (c, d) = (self.position(a, "center")?, self.size(a, "diameter")?);
                let (columns, rows) = (count(a, "columns", 1)?, count(a, "rows", 1)?);
                let step = |n: usize, key: &str| if n > 1 { self.size(a, key) } else { Ok((0.0, None)) };
                let (dx, dy) = (step(columns, "dx")?, step(rows, "dy")?);
                for (i, j) in (0..rows).flat_map(|j| (0..columns).map(move |i| (i, j))) {
                    let off = |i: usize, n: usize| i as f64 - (n - 1) as f64 / 2.0;
                    self.circle(&[sum(&c[0], off(i, columns), &dx), sum(&c[1], off(j, rows), &dy)], d.clone())?;
                }
            }
            "slot" => {
                let (from, to, w) = (self.position(a, "from")?, self.position(a, "to")?, self.size(a, "width")?);
                let (p, q) = (uv(&from), uv(&to));
                let dir = (q - p).normalize_or_zero();
                if dir == DVec2::ZERO {
                    return Err("from and to are the same point".into());
                }
                let n = dir.perp() * (w.0 / 2.0);
                let (cp, cq) = (self.point(p), self.point(q));
                let [a0, a1, b1, b0] = [p - n, q - n, q + n, p + n].map(|p| self.point(p));
                let formula = is_formula(&from) || is_formula(&to) || w.1.is_some();
                let side = |s: &mut Self, a, b| if formula { s.free_line(a, b) } else { s.line(a, b) };
                let one = side(self, a0, a1);
                let arc_q = self.id();
                self.s.curves.push(SketchCurve::Arc { id: arc_q, center_idx: cq, start_idx: a1, end_idx: b1, ccw: true });
                let other = side(self, b1, b0);
                let arc_p = self.id();
                self.s.curves.push(SketchCurve::Arc { id: arc_p, center_idx: cp, start_idx: b0, end_idx: a0, ccw: true });
                if formula {
                    self.place(cp, &from)?;
                    self.place(cq, &to)?;
                    for (curve_a, curve_b) in [(one, arc_q), (one, arc_p), (other, arc_q), (other, arc_p)] {
                        self.s.constraints.push(SketchConstraint::Tangent { curve_a, curve_b });
                    }
                    self.s.constraints.push(SketchConstraint::Equal { curve_a: arc_q, curve_b: arc_p });
                    self.dimension(DimensionKind::Diameter { curve_id: arc_q }, w, q + n * 1.5);
                }
            }
            "polygon" => {
                let (at, d) = (self.position(a, "center")?, self.size(a, "diameter")?);
                let c = uv(&at);
                let n = a.get("sides").and_then(Value::as_u64).filter(|n| (3..=360).contains(n)).ok_or("sides must be 3 to 360")? as usize;
                let p: Vec<usize> = (0..n)
                    .map(|i| self.point(c + DVec2::from_angle(std::f64::consts::TAU * i as f64 / n as f64) * (d.0 / 2.0)))
                    .collect();
                let formula = is_formula(&at) || d.1.is_some();
                for i in 0..n {
                    let (i, j) = (p[i], p[(i + 1) % n]);
                    if formula { self.free_line(i, j) } else { self.line(i, j) };
                }
                if formula {
                    for (i, p) in p.iter().enumerate() {
                        let dir = DVec2::from_angle(std::f64::consts::TAU * i as f64 / n as f64) / 2.0;
                        self.place(*p, &[sum(&at[0], tidy(dir.x), &d), sum(&at[1], tidy(dir.y), &d)])?;
                    }
                }
            }
            "spline" => self.spline(a)?,
            "polyline" => {
                self.polyline(a)?;
            }
            "arc" => {
                let (at, from, to) = (self.position(a, "center")?, self.position(a, "start")?, self.position(a, "end")?);
                let (c, s, e) = (uv(&at), uv(&from), uv(&to));
                if ((s - c).length() - (e - c).length()).abs() > 1e-3 || (s - c).length() < 1e-6 {
                    return Err("start and end must be at the same distance from center".into());
                }
                let (center_idx, start_idx, end_idx) = (self.point(c), self.point(s), self.point(e));
                let id = self.id();
                let ccw = a.get("ccw").and_then(Value::as_bool).unwrap_or(true);
                self.s.curves.push(SketchCurve::Arc { id, center_idx, start_idx, end_idx, ccw });
                if a.get("tangent").and_then(Value::as_bool).unwrap_or(false) {
                    self.smooth.push(id);
                }
                if [&at, &from, &to].into_iter().any(is_formula) {
                    self.place(center_idx, &at)?;
                    self.place(start_idx, &from)?;
                    self.place(end_idx, &to)?;
                }
            }
            other => return Err(format!("unknown shape {other:?} (rect, circle, hole_circle, hole_grid, slot, polygon, polyline, spline, arc)")),
        }
        Ok(())
    }
}

fn uv(at: &[Size; 2]) -> DVec2 {
    DVec2::new(at[0].0, at[1].0)
}

fn is_formula(at: &[Size; 2]) -> bool {
    at.iter().any(|c| c.1.is_some())
}

/// A cosine or sine without rounding noise, so that points meant to line up do.
fn tidy(x: f64) -> f64 {
    (x * 1e12).round() / 1e12
}

fn count(a: &Value, key: &str, least: u64) -> Result<usize, String> {
    a.get(key).and_then(Value::as_u64).filter(|n| (least..=500).contains(n)).map(|n| n as usize).ok_or_else(|| format!("{key} must be {least} to 500"))
}

fn num(a: &Value, key: &str) -> Result<f64, String> {
    a.get(key).and_then(Value::as_f64).ok_or_else(|| format!("{key} must be a number"))
}

/// Sketch made of `shapes` on `plane`. `vars` = evaluated variables of the tab.
pub fn build(id: u64, name: String, plane: SketchPlaneRef, shapes: &[Value], vars: &[(String, f64)]) -> Result<SketchData, String> {
    if shapes.is_empty() || shapes.len() > MAX_SHAPES {
        return Err(format!("shapes needs 1 to {MAX_SHAPES} entries"));
    }
    let s = SketchData {
        id,
        name,
        plane,
        points: Vec::new(),
        segments: Vec::new(),
        curves: Vec::new(),
        constraints: Vec::new(),
        construction_curves: Vec::new(),
        closed_loops: Vec::new(),
        regions: Vec::new(),
        visible: true,
        next_curve_id_counter: 1,
        user_points: Vec::new(),
        auto_hidden_once: false,
        external_bindings: Vec::new(),
    };
    let mut b = Builder { s, vars, next_dim: 1, placed: Vec::new(), smooth: Vec::new() };
    for (i, shape) in shapes.iter().enumerate() {
        let entry = shape.as_object().and_then(|o| o.iter().find(|(k, _)| *k != "construction"));
        let (kind, args) = entry.ok_or_else(|| format!("shapes[{i}] must be like {{\"circle\": {{...}}}}"))?;
        if let (Some((_, fields)), Some(o)) = (FIELDS.iter().find(|(k, _)| k == kind), args.as_object())
            && let Some(k) = o.keys().find(|k| !fields.contains(&k.as_str()) && *k != "construction")
        {
            return Err(format!("shapes[{i}] ({kind}): unknown field {k:?}; a {kind} takes {}", fields.join(", ")));
        }
        let first = b.s.next_curve_id_counter;
        b.shape(kind, args).map_err(|e| format!("shapes[{i}] ({kind}): {e}"))?;
        let construction = |v: &Value| v.get("construction").and_then(Value::as_bool).unwrap_or(false);
        if construction(args) || construction(shape) {
            b.s.construction_curves.extend(first..b.s.next_curve_id_counter);
        }
    }
    b.smooth_arcs();
    Ok(b.s)
}

/// Solves `s` as the desktop does while drawing. `Err` names the dimensions that contradict the
/// rest. The node itself solves only when a formula's value changed.
pub fn solve(s: &mut SketchData, vars: &[(String, f64)]) -> Result<(), String> {
    for c in &mut s.constraints {
        if let SketchConstraint::Dimension { value_mm, expression: Some(e), kind, .. } = c {
            let angle = matches!(kind, DimensionKind::Angle { .. });
            *value_mm = eval_cad_expression(e, vars, angle).map_err(|m| format!("dimension {e:?}: {m}"))?;
        }
    }
    inventia_math::solve_sketch_constraints(&mut s.points, &mut s.curves, &s.constraints, 80);
    unmet(s).map_or(Ok(()), Err)
}

/// What `s` asks for but does not have, in words. `None` when everything fits.
pub fn unmet(s: &SketchData) -> Option<String> {
    let off = |c: &&SketchConstraint| {
        let driven = matches!(c, SketchConstraint::Dimension { driven: true, .. });
        !driven && inventia_math::sketch_residuals::compute_single_constraint_residual(&s.points, &s.curves, c) > UNMET_MM
    };
    let list: Vec<String> = s
        .constraints
        .iter()
        .filter(off)
        .map(|c| match c {
            SketchConstraint::Dimension { id, kind, value_mm, expression, .. } => {
                let is = inventia_math::measure_dimension(*kind, &s.points, &s.curves).map_or(String::new(), |m| format!(", drawn {}", super::geometry::r(m)));
                let wanted = expression.as_ref().map_or(String::new(), |e| format!("{e} = "));
                format!("dimension {id} (wanted {wanted}{}{is})", super::geometry::r(*value_mm))
            }
            other => format!("{other:?}"),
        })
        .collect();
    (!list.is_empty()).then(|| format!("sketch '{}' cannot satisfy all its sizes and constraints at once: {}", s.name, list.join("; ")))
}

/// Distance (mm) above which a constraint counts as not met.
const UNMET_MM: f64 = 0.01;

/// Loose ends of a sketch without a closed shape.
pub fn open_ends(s: &SketchData) -> Vec<[f64; 2]> {
    let mut uses = vec![0usize; s.points.len()];
    for c in s.curves.iter().filter(|c| !s.construction_curves.contains(&c.id())) {
        if let SketchCurve::Line { start_idx, end_idx, .. } | SketchCurve::Arc { start_idx, end_idx, .. } = *c {
            for i in [start_idx, end_idx] {
                if let Some(u) = uses.get_mut(i) {
                    *u += 1;
                }
            }
        }
    }
    uses.iter().zip(&s.points).filter(|(u, _)| **u == 1).map(|(_, p)| [super::geometry::r(p.x), super::geometry::r(p.y)]).collect()
}
