//! Drawing views (kernel part): exact hidden-line projection of parts and vector export of
//! a sheet of placed views to DXF and PDF.
//!
//! View coordinates are model mm in the view plane: `x = up x toward_viewer`, `y = up`, the world
//! origin projects to `(0, 0)` (see `DrawingViewDirection::view_axes`). A [`PlacedView`] maps
//! them to the sheet: `sheet = position_mm + scale * view` (sheet mm, origin lower-left), exactly
//! as `inventia_protocol::DrawingView` defines `scale` and `position_mm`. A placed view also
//! carries its texts (the view name below the view, dimension values with tolerance at their
//! label positions), written as DXF `TEXT` entities and PDF Helvetica text.

use std::f64::consts::{FRAC_PI_2, TAU};
use std::fmt::Write as _;
use std::path::Path;

use inventia_math::{DVec2, DVec3};
use inventia_protocol::drawing::LINE_PITCH_MM;
use inventia_protocol::{DrawingAnnotationGeometry, DrawingDimension, DrawingSheet, DrawingView, DrawingViewDirection};

use crate::KernelError;
use crate::mesh_view::{PlacedMesh, project_meshes};
use crate::occt_ffi::{OcctShape, project_hlr};

/// Chordal deflection (model mm) of projected curves that are neither lines nor face-on circles.
pub const PROJECTION_DEFLECTION_MM: f64 = 0.02;

/// One projected edge, in view coordinates (mm).
#[derive(Clone, Debug, PartialEq)]
pub enum ViewCurve {
    Line { a: DVec2, b: DVec2 },
    Circle { center: DVec2, radius: f64 },
    /// Counter-clockwise from `start_rad` to `end_rad` (`start_rad < end_rad <= start_rad + 2 pi`).
    Arc { center: DVec2, radius: f64, start_rad: f64, end_rad: f64 },
    Polyline(Vec<DVec2>),
}

impl ViewCurve {
    /// Axis-aligned bounds `(min, max)`.
    pub fn bounds(&self) -> (DVec2, DVec2) {
        match self {
            Self::Line { a, b } => (a.min(*b), a.max(*b)),
            Self::Circle { center, radius } => (*center - DVec2::splat(*radius), *center + DVec2::splat(*radius)),
            Self::Arc { center, radius, start_rad, end_rad } => {
                let at = |t: f64| *center + DVec2::new(t.cos(), t.sin()) * *radius;
                let (mut lo, mut hi) = (at(*start_rad).min(at(*end_rad)), at(*start_rad).max(at(*end_rad)));
                // Axis extremes (0, 90, 180, 270 degrees) inside the sweep.
                let first = (start_rad / FRAC_PI_2).ceil() as i64;
                let last = (end_rad / FRAC_PI_2).floor() as i64;
                for k in first..=last {
                    let p = at(k as f64 * FRAC_PI_2);
                    lo = lo.min(p);
                    hi = hi.max(p);
                }
                (lo, hi)
            }
            Self::Polyline(pts) => pts.iter().fold((DVec2::splat(f64::INFINITY), DVec2::splat(f64::NEG_INFINITY)), |(lo, hi), p| (lo.min(*p), hi.max(*p))),
        }
    }

    /// The curve mapped by `p -> offset + scale * p` (`scale > 0`).
    pub fn placed(&self, scale: f64, offset: DVec2) -> Self {
        let m = |p: DVec2| offset + p * scale;
        match self {
            Self::Line { a, b } => Self::Line { a: m(*a), b: m(*b) },
            Self::Circle { center, radius } => Self::Circle { center: m(*center), radius: radius * scale },
            Self::Arc { center, radius, start_rad, end_rad } => {
                Self::Arc { center: m(*center), radius: radius * scale, start_rad: *start_rad, end_rad: *end_rad }
            }
            Self::Polyline(pts) => Self::Polyline(pts.iter().map(|p| m(*p)).collect()),
        }
    }

    /// Points along the curve, close enough to find it again.
    fn points(&self) -> Vec<DVec2> {
        let round = |center: DVec2, radius: f64, from: f64, to: f64| {
            let n = (((to - from).abs() / 0.1) as usize).max(4);
            (0..=n).map(|i| center + DVec2::from_angle(from + (to - from) * i as f64 / n as f64) * radius).collect()
        };
        match self {
            Self::Line { a, b } => vec![*a, *b],
            Self::Circle { center, radius } => round(*center, *radius, 0.0, TAU),
            Self::Arc { center, radius, start_rad, end_rad } => round(*center, *radius, *start_rad, *end_rad),
            Self::Polyline(pts) => pts.clone(),
        }
    }

    /// The same for curves drawn at the same place (to 0.01 mm).
    pub(crate) fn place_key(&self) -> [i64; 6] {
        let q = |v: f64| (v * 100.0).round() as i64;
        let ends = |kind, a: DVec2, b: DVec2, r: f64| {
            let (a, b) = ([q(a.x), q(a.y)], [q(b.x), q(b.y)]);
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            [kind, a[0], a[1], b[0], b[1], q(r)]
        };
        match self {
            Self::Line { a, b } => ends(0, *a, *b, 0.0),
            Self::Circle { center, radius } => ends(1, *center, *center, *radius),
            Self::Arc { center, radius, start_rad, end_rad } => {
                let at = |t: f64| *center + DVec2::from_angle(t) * *radius;
                ends(2, at(*start_rad), at(*end_rad), if end_rad - start_rad > std::f64::consts::PI { -*radius } else { *radius })
            }
            Self::Polyline(pts) => {
                let (first, last) = (pts.first().copied().unwrap_or_default(), pts.last().copied().unwrap_or_default());
                ends(3, first, last, pts.windows(2).map(|w| (w[1] - w[0]).length()).sum())
            }
        }
    }

    fn sort_key(&self) -> (u8, [i64; 4]) {
        let q = |v: f64| (v * 1e4).round() as i64;
        let (lo, hi) = self.bounds();
        let kind = match self {
            Self::Line { .. } => 0,
            Self::Circle { .. } => 1,
            Self::Arc { .. } => 2,
            Self::Polyline(_) => 3,
        };
        (kind, [q(lo.x), q(lo.y), q(hi.x), q(hi.y)])
    }
}

/// Visible and hidden edges of one projection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectedView {
    pub visible: Vec<ViewCurve>,
    pub hidden: Vec<ViewCurve>,
}

fn union_bounds<'a>(curves: impl Iterator<Item = &'a ViewCurve>) -> Option<(DVec2, DVec2)> {
    curves.map(ViewCurve::bounds).reduce(|(a0, a1), (b0, b1)| (a0.min(b0), a1.max(b1)))
}

impl ProjectedView {
    /// Bounds of the visible edges (the outline of the view).
    pub fn visible_bounds(&self) -> Option<(DVec2, DVec2)> {
        union_bounds(self.visible.iter())
    }

    /// Bounds of the hidden edges.
    pub fn hidden_bounds(&self) -> Option<(DVec2, DVec2)> {
        union_bounds(self.hidden.iter())
    }

    /// Bounds of all edges.
    pub fn bounds(&self) -> Option<(DVec2, DVec2)> {
        union_bounds(self.visible.iter().chain(self.hidden.iter()))
    }

    /// Drops hidden edges drawn exactly under a visible edge (a back edge behind a front edge,
    /// the far rim of a hole seen face-on): drawings never show a hidden line there.
    pub fn remove_hidden_under_visible(&mut self) {
        let visible = &self.visible;
        self.hidden.retain(|h| !visible.iter().any(|v| covers(v, h)));
    }

    /// Orders both lists by curve kind and position, so equal inputs give equal output.
    pub fn sort_canonical(&mut self) {
        self.visible.sort_by_key(ViewCurve::sort_key);
        self.hidden.sort_by_key(ViewCurve::sort_key);
    }
}

const COVER_TOL_MM: f64 = 1e-6;

fn point_on_segment(p: DVec2, a: DVec2, b: DVec2) -> bool {
    let d = b - a;
    let len = d.length();
    if len < 1e-12 {
        return (p - a).length() <= COVER_TOL_MM;
    }
    let t = (p - a).dot(d) / (len * len);
    let slack = COVER_TOL_MM / len;
    t >= -slack && t <= 1.0 + slack && (a + d * t - p).length() <= COVER_TOL_MM
}

fn angle_in_arc(t: f64, start: f64, end: f64) -> bool {
    (t - start).rem_euclid(TAU) <= (end - start) + 1e-9
}

/// `true` when `outer` traces all of `inner` (same line / circle, `inner` within its extent).
fn covers(outer: &ViewCurve, inner: &ViewCurve) -> bool {
    let same_circle = |c0: DVec2, r0: f64, c1: DVec2, r1: f64| (c0 - c1).length() <= COVER_TOL_MM && (r0 - r1).abs() <= COVER_TOL_MM;
    match (outer, inner) {
        (ViewCurve::Line { a, b }, ViewCurve::Line { a: p, b: q }) => point_on_segment(*p, *a, *b) && point_on_segment(*q, *a, *b),
        (ViewCurve::Circle { center: c0, radius: r0 }, ViewCurve::Circle { center: c1, radius: r1 })
        | (ViewCurve::Circle { center: c0, radius: r0 }, ViewCurve::Arc { center: c1, radius: r1, .. }) => same_circle(*c0, *r0, *c1, *r1),
        (
            ViewCurve::Arc { center: c0, radius: r0, start_rad: s0, end_rad: e0 },
            ViewCurve::Arc { center: c1, radius: r1, start_rad: s1, end_rad: e1 },
        ) => {
            same_circle(*c0, *r0, *c1, *r1)
                && angle_in_arc(*s1, *s0, *e0)
                && angle_in_arc(*e1, *s0, *e0)
                && (e1 - s1) <= (e0 - s0) + 1e-9
        }
        _ => false,
    }
}

/// Projects `shapes` for a standard drawing view direction.
pub fn project_shapes(shapes: &[&OcctShape], direction: DrawingViewDirection) -> Result<ProjectedView, KernelError> {
    let (toward, up) = direction.view_axes();
    project_shapes_along(shapes, DVec3::from_array(toward), DVec3::from_array(up))
}

/// A body of a drawing view: its mesh where it stands, and its exact shape (placed the same) if
/// there is one.
pub struct ViewBody<'a> {
    pub mesh: PlacedMesh<'a>,
    pub shape: Option<OcctShape>,
}

/// Up to this many faces the exact projection is quick.
pub const EXACT_FACES: usize = 150;
/// Part of the visible lines the exact projection may lack before it is not believed.
const MAY_LACK: f64 = 0.005;

/// Projects `bodies` for a standard view: exactly when they are few and simple, from their
/// meshes otherwise, or when the exact projection fails or loses lines.
pub fn project_bodies(bodies: &[ViewBody], direction: DrawingViewDirection) -> Result<ProjectedView, KernelError> {
    let (toward, up) = direction.view_axes();
    let (toward, up) = (DVec3::from_array(toward), DVec3::from_array(up));
    let meshes: Vec<&PlacedMesh> = bodies.iter().map(|b| &b.mesh).collect();
    let from_meshes = project_meshes(&meshes, toward, up);
    let shapes: Option<Vec<&OcctShape>> = bodies.iter().map(|b| b.shape.as_ref()).collect();
    let faces: usize = bodies.iter().map(|b| b.mesh.mesh.faces.len()).sum();
    let Some(shapes) = shapes.filter(|_| faces <= EXACT_FACES) else { return from_meshes };
    let from_meshes = match from_meshes {
        Err(KernelError::Cancelled) => return Err(KernelError::Cancelled),
        r => r.ok(),
    };
    match (project_shapes_along(&shapes, toward, up), from_meshes) {
        (Ok(exact), Some(m)) if lacks(&exact, &m) > MAY_LACK => {
            log::info!("The exact projection of a view lost {:.1} % of its lines; drawn from the mesh", 100.0 * lacks(&exact, &m));
            Ok(m)
        }
        (Ok(exact), _) => Ok(exact),
        (Err(_), Some(m)) => Ok(m),
        (Err(e), None) => Err(e),
    }
}

/// Which part of the visible lines of `all` (by length) is nowhere near a line of `view`.
fn lacks(view: &ProjectedView, all: &ProjectedView) -> f64 {
    let drawn: Vec<(DVec2, DVec2, Vec<DVec2>)> = view
        .visible
        .iter()
        .chain(&view.hidden)
        .map(|c| {
            let (lo, hi) = c.bounds();
            (lo, hi, c.points())
        })
        .collect();
    let near = |p: DVec2| {
        const TOL: f64 = 0.5;
        drawn.iter().any(|(lo, hi, pts)| {
            p.cmpge(*lo - TOL).all()
                && p.cmple(*hi + TOL).all()
                && pts.windows(2).any(|w| {
                    let d = w[1] - w[0];
                    let t = ((p - w[0]).dot(d) / d.length_squared().max(1e-12)).clamp(0.0, 1.0);
                    (w[0] + d * t - p).length() <= TOL
                })
        })
    };
    let (mut total, mut lost) = (0.0, 0.0);
    for c in &all.visible {
        for w in c.points().windows(2) {
            let length = (w[1] - w[0]).length();
            total += length;
            let far = [0.1, 0.3, 0.5, 0.7, 0.9].iter().filter(|t| !near(w[0].lerp(w[1], **t))).count();
            lost += length * far as f64 / 5.0;
        }
    }
    if total > 0.0 { lost / total } else { 0.0 }
}

/// Projects `shapes` looking along `-toward_viewer` with `up` as the view's `+y` (both unit,
/// perpendicular).
pub fn project_shapes_along(shapes: &[&OcctShape], toward_viewer: DVec3, up: DVec3) -> Result<ProjectedView, KernelError> {
    if shapes.is_empty() {
        return Err(KernelError::EmptyScene);
    }
    let t = toward_viewer.normalize_or_zero();
    let u = (up - t * up.dot(t)).normalize_or_zero();
    if t == DVec3::ZERO || u == DVec3::ZERO {
        return Err(KernelError::Occt("Drawing view direction and up must be non-zero and not parallel".into()));
    }
    let mut view = project_hlr(shapes, t, u, PROJECTION_DEFLECTION_MM)?;
    for c in view.visible.iter_mut().chain(view.hidden.iter_mut()) {
        straighten(c);
    }
    view.remove_hidden_under_visible();
    view.sort_canonical();
    Ok(view)
}

/// A polyline whose points all lie on one line (a circle seen edge-on projects to a flat
/// ellipse) becomes that exact line segment.
fn straighten(c: &mut ViewCurve) {
    let ViewCurve::Polyline(pts) = c else { return };
    let Some(&first) = pts.first() else { return };
    let Some(&far) = pts.iter().max_by(|a, b| (**a - first).length().total_cmp(&(**b - first).length())) else { return };
    let dir = (far - first).normalize_or_zero();
    if dir == DVec2::ZERO || pts.iter().any(|p| (*p - first).perp_dot(dir).abs() > COVER_TOL_MM * 10.0) {
        return;
    }
    let (lo, hi) = pts.iter().map(|p| (*p - first).dot(dir)).fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), t| (lo.min(t), hi.max(t)));
    *c = ViewCurve::Line { a: first + dir * lo, b: first + dir * hi };
}

/// Height (sheet mm) of view names and dimension texts.
pub const SHEET_TEXT_HEIGHT_MM: f64 = inventia_protocol::drawing::TEXT_HEIGHT_MM;
/// Gap (sheet mm) between a view's lowest edge and its name.
const VIEW_NAME_GAP_MM: f64 = 4.0;

/// One line of text on the sheet, horizontally centred on `anchor` (baseline) or, `left`,
/// starting there.
#[derive(Clone, Debug, PartialEq)]
pub struct SheetText {
    pub anchor: DVec2,
    pub height_mm: f64,
    pub text: String,
    pub left: bool,
}

/// The lines of an annotation's text.
fn annotation_texts(a: &DrawingAnnotationGeometry) -> impl Iterator<Item = SheetText> + '_ {
    a.text.iter().flat_map(|(p, text)| {
        text.lines().enumerate().map(|(i, line)| SheetText {
            anchor: DVec2::new(p[0], p[1] - i as f64 * LINE_PITCH_MM),
            height_mm: SHEET_TEXT_HEIGHT_MM,
            text: line.to_string(),
            left: a.left,
        })
    })
}

/// What a drawing dimension shows: its value text followed by the tolerance (`"20 ±0.1"`), the
/// same label the client draws.
pub fn dimension_label(d: &DrawingDimension) -> String {
    match d.tolerance.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => format!("{} {t}", d.text),
        _ => d.text.clone(),
    }
}

/// A projection placed on the sheet: `sheet = position_mm + scale * view`.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedView {
    pub projection: ProjectedView,
    /// Paper mm per model mm (`> 0`).
    pub scale: f64,
    /// Sheet position (mm, lower-left origin) of the projected model origin.
    pub position_mm: [f64; 2],
    /// View name, written centred below the view (empty = none).
    pub name: String,
    /// Further texts (dimension labels): `anchor` in view mm, placed like the curves;
    /// `height_mm` in sheet mm.
    pub texts: Vec<SheetText>,
}

impl PlacedView {
    /// Places `projection` where the drawing `view` says, named after the view.
    pub fn new(view: &DrawingView, projection: ProjectedView) -> Self {
        Self { projection, scale: view.scale, position_mm: view.position_mm, name: view.name.clone(), texts: Vec::new() }
    }

    /// Adds the value + tolerance text of every dimension at its label position.
    pub fn with_dimensions(mut self, dimensions: &[DrawingDimension]) -> Self {
        self.texts.extend(dimensions.iter().map(|d| SheetText {
            anchor: DVec2::from_array(d.label_pos),
            height_mm: SHEET_TEXT_HEIGHT_MM,
            text: dimension_label(d),
            left: false,
        }));
        self
    }

    /// Visible and hidden curves in sheet mm.
    pub fn sheet_curves(&self) -> (Vec<ViewCurve>, Vec<ViewCurve>) {
        let off = DVec2::from_array(self.position_mm);
        let map = |c: &Vec<ViewCurve>| c.iter().map(|k| k.placed(self.scale, off)).collect();
        (map(&self.projection.visible), map(&self.projection.hidden))
    }

    /// Every text in sheet mm: the view name (centred below the view's edges, or at its
    /// position when it has none), then the dimension texts.
    pub fn sheet_texts(&self) -> Vec<SheetText> {
        let off = DVec2::from_array(self.position_mm);
        let mut out = Vec::with_capacity(self.texts.len() + 1);
        if !self.name.trim().is_empty() {
            let anchor = match self.projection.bounds() {
                Some((lo, hi)) => {
                    let (lo, hi) = (off + lo * self.scale, off + hi * self.scale);
                    DVec2::new(0.5 * (lo.x + hi.x), lo.y - VIEW_NAME_GAP_MM - SHEET_TEXT_HEIGHT_MM)
                }
                None => off,
            };
            out.push(SheetText { anchor, height_mm: SHEET_TEXT_HEIGHT_MM, text: self.name.trim().to_string(), left: false });
        }
        out.extend(self.texts.iter().map(|t| SheetText { anchor: off + t.anchor * self.scale, ..t.clone() }));
        out
    }
}

/// Distance (mm) of the drawn frame from the paper edge.
pub const SHEET_BORDER_MM: f64 = 10.0;

/// Corners of the drawn frame; `None` on paper too small to have one.
fn border_corners([w, h]: [f64; 2]) -> Option<[DVec2; 4]> {
    let m = SHEET_BORDER_MM;
    (w > 2.0 * m && h > 2.0 * m)
        .then(|| [DVec2::new(m, m), DVec2::new(w - m, m), DVec2::new(w - m, h - m), DVec2::new(m, h - m)])
}

/// The triangle of an arrow head `[tip, from]`.
fn arrow_head([tip, from]: [[f64; 2]; 2]) -> Option<[DVec2; 3]> {
    const LENGTH_MM: f64 = 2.5;
    let tip = DVec2::from_array(tip);
    let back = (DVec2::from_array(from) - tip).try_normalize()? * LENGTH_MM;
    let side = back.perp() * 0.18;
    Some([tip, tip + back + side, tip + back - side])
}

fn check_sheet(sheet: &DrawingSheet, views: &[PlacedView]) -> Result<[f64; 2], KernelError> {
    if !sheet.is_valid() {
        return Err(KernelError::Occt("Drawing sheet size must be finite and positive".into()));
    }
    if let Some(v) = views.iter().find(|v| {
        !(v.scale.is_finite() && v.scale > 0.0)
            || !v.position_mm.iter().all(|p| p.is_finite())
            || !v.texts.iter().all(|t| t.anchor.is_finite() && t.height_mm.is_finite() && t.height_mm > 0.0)
    }) {
        return Err(KernelError::Occt(format!("Invalid drawing view placement (scale {}, position {:?})", v.scale, v.position_mm)));
    }
    Ok(sheet.dimensions_mm())
}

// ---------------------------------------------------------------------------------------------
// DXF (R12 ASCII, mm): layers VISIBLE (continuous), HIDDEN (dashed), SHEET (paper edge
// and frame), TEXT (view names, dimension and label texts), ANNOTATION (annotation lines, arrow
// heads), CENTER (centre lines).
// ---------------------------------------------------------------------------------------------

fn dxf_curve(out: &mut String, layer: &str, c: &ViewCurve) {
    match c {
        ViewCurve::Line { a, b } => dxf_line(out, layer, *a, *b),
        ViewCurve::Circle { center, radius } => {
            let _ = write!(out, "0\nCIRCLE\n8\n{layer}\n10\n{:.6}\n20\n{:.6}\n30\n0.0\n40\n{:.6}\n", center.x, center.y, radius);
        }
        ViewCurve::Arc { center, radius, start_rad, end_rad } => {
            let _ = write!(
                out,
                "0\nARC\n8\n{layer}\n10\n{:.6}\n20\n{:.6}\n30\n0.0\n40\n{:.6}\n50\n{:.6}\n51\n{:.6}\n",
                center.x,
                center.y,
                radius,
                start_rad.to_degrees().rem_euclid(360.0),
                end_rad.to_degrees().rem_euclid(360.0)
            );
        }
        ViewCurve::Polyline(pts) => {
            for w in pts.windows(2) {
                dxf_line(out, layer, w[0], w[1]);
            }
        }
    }
}

/// DXF text value: AutoCAD control codes for `±` / `Ø` / `°`, `\U+XXXX` for other non-ASCII;
/// control characters become spaces.
fn dxf_text_value(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '±' => out.push_str("%%p"),
            'Ø' | 'ø' | '⌀' => out.push_str("%%c"),
            '°' => out.push_str("%%d"),
            c if c.is_ascii_control() => out.push(' '),
            c if c.is_ascii() => out.push(c),
            c => {
                let _ = write!(out, "\\U+{:04X}", c as u32);
            }
        }
    }
    out
}

/// R12 `TEXT` on layer `TEXT`, horizontally centred (`72 = 1`) on the anchor (`11` / `21`) or
/// starting there (`72 = 0`).
fn dxf_text(out: &mut String, t: &SheetText) {
    let (p, h) = (t.anchor, t.height_mm);
    let v = dxf_text_value(&t.text);
    let _ = write!(
        out,
        "0\nTEXT\n8\nTEXT\n10\n{:.6}\n20\n{:.6}\n30\n0.0\n40\n{h:.6}\n1\n{v}\n72\n{}\n11\n{:.6}\n21\n{:.6}\n31\n0.0\n",
        p.x, p.y, i32::from(!t.left), p.x, p.y
    );
}

fn dxf_line(out: &mut String, layer: &str, a: DVec2, b: DVec2) {
    let _ = write!(out, "0\nLINE\n8\n{layer}\n10\n{:.6}\n20\n{:.6}\n30\n0.0\n11\n{:.6}\n21\n{:.6}\n31\n0.0\n", a.x, a.y, b.x, b.y);
}

/// The sheet as an ASCII DXF (R12) document, in sheet mm.
pub fn sheet_to_dxf(sheet: &DrawingSheet, views: &[PlacedView], annotations: &[DrawingAnnotationGeometry]) -> Result<String, KernelError> {
    let [w, h] = check_sheet(sheet, views)?;
    let mut d = String::new();
    let _ = write!(
        d,
        "0\nSECTION\n2\nHEADER\n9\n$ACADVER\n1\nAC1009\n9\n$INSUNITS\n70\n4\n9\n$EXTMIN\n10\n0.0\n20\n0.0\n9\n$EXTMAX\n10\n{w:.6}\n20\n{h:.6}\n0\nENDSEC\n"
    );
    d.push_str("0\nSECTION\n2\nTABLES\n");
    d.push_str("0\nTABLE\n2\nLTYPE\n70\n3\n");
    d.push_str("0\nLTYPE\n2\nCONTINUOUS\n70\n0\n3\nSolid line\n72\n65\n73\n0\n40\n0.0\n");
    d.push_str("0\nLTYPE\n2\nHIDDEN\n70\n0\n3\nHidden __ __ __\n72\n65\n73\n2\n40\n4.5\n49\n3.0\n49\n-1.5\n");
    d.push_str("0\nLTYPE\n2\nCENTER\n70\n0\n3\nCenter ____ _ ____\n72\n65\n73\n4\n40\n12.0\n49\n8.0\n49\n-1.5\n49\n1.0\n49\n-1.5\n");
    d.push_str("0\nENDTAB\n");
    d.push_str("0\nTABLE\n2\nLAYER\n70\n6\n");
    for (name, color, ltype) in [("VISIBLE", 7, "CONTINUOUS"), ("HIDDEN", 8, "HIDDEN"), ("SHEET", 7, "CONTINUOUS"), ("TEXT", 7, "CONTINUOUS"), ("ANNOTATION", 7, "CONTINUOUS"), ("CENTER", 1, "CENTER")] {
        let _ = write!(d, "0\nLAYER\n2\n{name}\n70\n0\n62\n{color}\n6\n{ltype}\n");
    }
    d.push_str("0\nENDTAB\n0\nENDSEC\n");
    d.push_str("0\nSECTION\n2\nENTITIES\n");
    let corners = [DVec2::ZERO, DVec2::new(w, 0.0), DVec2::new(w, h), DVec2::new(0.0, h)];
    for c in [Some(corners), border_corners([w, h])].into_iter().flatten() {
        for i in 0..4 {
            dxf_line(&mut d, "SHEET", c[i], c[(i + 1) % 4]);
        }
    }
    let v2 = DVec2::from_array;
    for a in annotations {
        for [p, q] in &a.lines {
            dxf_line(&mut d, "ANNOTATION", v2(*p), v2(*q));
        }
        for [p, q] in &a.center_lines {
            dxf_line(&mut d, "CENTER", v2(*p), v2(*q));
        }
        for [p, q, r] in a.arrows.iter().filter_map(|x| arrow_head(*x)) {
            // A filled triangle: SOLID with the last corner repeated.
            d.push_str("0\nSOLID\n8\nANNOTATION\n");
            for (k, c) in [p, q, r, r].into_iter().enumerate() {
                let _ = write!(d, "{}\n{:.6}\n{}\n{:.6}\n{}\n0.0\n", 10 + k, c.x, 20 + k, c.y, 30 + k);
            }
        }
        for t in annotation_texts(a) {
            dxf_text(&mut d, &t);
        }
    }
    for v in views {
        let (vis, hid) = v.sheet_curves();
        for c in &vis {
            dxf_curve(&mut d, "VISIBLE", c);
        }
        for c in &hid {
            dxf_curve(&mut d, "HIDDEN", c);
        }
        for t in v.sheet_texts() {
            dxf_text(&mut d, &t);
        }
    }
    d.push_str("0\nENDSEC\n0\nEOF\n");
    Ok(d)
}

/// Writes [`sheet_to_dxf`] to `path`; returns the bytes written.
pub fn export_sheet_dxf(path: &Path, sheet: &DrawingSheet, views: &[PlacedView], annotations: &[DrawingAnnotationGeometry]) -> Result<usize, KernelError> {
    let dxf = sheet_to_dxf(sheet, views, annotations)?;
    write_file(path, dxf.as_bytes())
}

// ---------------------------------------------------------------------------------------------
// PDF (1.4, one page the size of the sheet, vector paths; arcs as cubic Beziers; texts in the
// standard Helvetica font with WinAnsiEncoding).
// ---------------------------------------------------------------------------------------------

const PT_PER_MM: f64 = 72.0 / 25.4;

fn pdf_arc(out: &mut String, center: DVec2, r: f64, a0: f64, a1: f64) {
    let sweep = a1 - a0;
    let n = ((sweep.abs() / FRAC_PI_2).ceil() as usize).max(1);
    let step = sweep / n as f64;
    let k = 4.0 / 3.0 * (step / 4.0).tan();
    let at = |t: f64| center + DVec2::new(t.cos(), t.sin()) * r;
    let tan = |t: f64| DVec2::new(-t.sin(), t.cos()) * r;
    let p0 = at(a0);
    let _ = write!(out, "{:.4} {:.4} m\n", p0.x, p0.y);
    for i in 0..n {
        let (s, e) = (a0 + step * i as f64, a0 + step * (i + 1) as f64);
        let (c1, c2, p3) = (at(s) + tan(s) * k, at(e) - tan(e) * k, at(e));
        let _ = write!(out, "{:.4} {:.4} {:.4} {:.4} {:.4} {:.4} c\n", c1.x, c1.y, c2.x, c2.y, p3.x, p3.y);
    }
    out.push_str("S\n");
}

/// PDF string literal body: `(`, `)`, `\` escaped, Latin-1 characters (`±`, `Ø`, `°`, ...) as
/// octal WinAnsi codes (`±` = `\261`), control characters as spaces, anything else as `?`.
pub fn pdf_text_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '(' | ')' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            c if c.is_ascii_control() => out.push(' '),
            c if c.is_ascii() => out.push(c),
            c if (0xA0..=0xFF).contains(&(c as u32)) => {
                let _ = write!(out, "\\{:03o}", c as u32);
            }
            _ => out.push('?'),
        }
    }
    out
}

/// Width of `text` in Helvetica at `height` (average glyph width; used for centring only).
fn approx_text_width(text: &str, height: f64) -> f64 {
    text.chars().count() as f64 * 0.55 * height
}

fn pdf_text(out: &mut String, t: &SheetText) {
    let x = t.anchor.x - if t.left { 0.0 } else { 0.5 * approx_text_width(&t.text, t.height_mm) };
    let _ = write!(out, "BT /F1 {:.4} Tf {:.4} {:.4} Td ({}) Tj ET\n", t.height_mm, x, t.anchor.y, pdf_text_literal(&t.text));
}

fn pdf_curve(out: &mut String, c: &ViewCurve) {
    match c {
        ViewCurve::Line { a, b } => {
            let _ = write!(out, "{:.4} {:.4} m {:.4} {:.4} l S\n", a.x, a.y, b.x, b.y);
        }
        ViewCurve::Circle { center, radius } => pdf_arc(out, *center, *radius, 0.0, TAU),
        ViewCurve::Arc { center, radius, start_rad, end_rad } => pdf_arc(out, *center, *radius, *start_rad, *end_rad),
        ViewCurve::Polyline(pts) => {
            if let Some((first, rest)) = pts.split_first() {
                let _ = write!(out, "{:.4} {:.4} m", first.x, first.y);
                for p in rest {
                    let _ = write!(out, " {:.4} {:.4} l", p.x, p.y);
                }
                out.push_str(" S\n");
            }
        }
    }
}

/// The sheet as a one-page vector PDF (page = paper size, drawn in mm).
pub fn sheet_to_pdf(sheet: &DrawingSheet, views: &[PlacedView], annotations: &[DrawingAnnotationGeometry]) -> Result<Vec<u8>, KernelError> {
    let [w, h] = check_sheet(sheet, views)?;
    let mut content = String::new();
    let _ = write!(content, "q\n{PT_PER_MM:.8} 0 0 {PT_PER_MM:.8} 0 0 cm\n1 J 1 j\n");
    // Only the frame: a line on the page edge itself would be half outside the page, and
    // printers and viewers drop parts of it.
    if let Some([lo, _, hi, _]) = border_corners([w, h]) {
        let _ = write!(content, "0.5 w [] 0 d\n{:.4} {:.4} {:.4} {:.4} re S\n", lo.x, lo.y, hi.x - lo.x, hi.y - lo.y);
    }
    content.push_str("0.35 w [] 0 d\n");
    let placed: Vec<_> = views.iter().map(PlacedView::sheet_curves).collect();
    for (vis, _) in &placed {
        for c in vis {
            pdf_curve(&mut content, c);
        }
    }
    content.push_str("0.18 w [2 1] 0 d\n");
    for (_, hid) in &placed {
        for c in hid {
            pdf_curve(&mut content, c);
        }
    }
    let segments = |content: &mut String, style: &str, lines: &dyn Fn(&DrawingAnnotationGeometry) -> Vec<[[f64; 2]; 2]>| {
        content.push_str(style);
        for [a, b] in annotations.iter().flat_map(lines) {
            pdf_curve(content, &ViewCurve::Line { a: DVec2::from_array(a), b: DVec2::from_array(b) });
        }
    };
    segments(&mut content, "0.18 w [] 0 d\n", &|a| a.lines.clone());
    segments(&mut content, "0.18 w [8 1.5 1 1.5] 0 d\n", &|a| a.center_lines.clone());
    content.push_str("0 g\n");
    for [p, q, r] in annotations.iter().flat_map(|a| &a.arrows).filter_map(|x| arrow_head(*x)) {
        let _ = write!(content, "{:.4} {:.4} m {:.4} {:.4} l {:.4} {:.4} l f\n", p.x, p.y, q.x, q.y, r.x, r.y);
    }
    for t in annotations.iter().flat_map(annotation_texts) {
        pdf_text(&mut content, &t);
    }
    for v in views {
        for t in v.sheet_texts() {
            pdf_text(&mut content, &t);
        }
    }
    content.push_str("Q\n");

    let (pw, ph) = (w * PT_PER_MM, h * PT_PER_MM);
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {pw:.4} {ph:.4}] /Contents 4 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >> >> >> >>"),
        format!("<< /Length {} >>\nstream\n{content}endstream", content.len()),
    ];
    let mut pdf: Vec<u8> = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, body) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let xref = pdf.len();
    let mut tail = format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1);
    for off in offsets {
        let _ = write!(tail, "{off:010} 00000 n\r\n");
    }
    let _ = write!(tail, "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1);
    pdf.extend_from_slice(tail.as_bytes());
    Ok(pdf)
}

/// Writes [`sheet_to_pdf`] to `path`; returns the bytes written.
pub fn export_sheet_pdf(path: &Path, sheet: &DrawingSheet, views: &[PlacedView], annotations: &[DrawingAnnotationGeometry]) -> Result<usize, KernelError> {
    let pdf = sheet_to_pdf(sheet, views, annotations)?;
    write_file(path, &pdf)
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<usize, KernelError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| KernelError::Occt(e.to_string()))?;
    }
    std::fs::write(path, bytes).map_err(|e| KernelError::Occt(e.to_string()))?;
    Ok(bytes.len())
}
