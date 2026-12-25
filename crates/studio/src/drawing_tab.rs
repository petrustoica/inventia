#![forbid(unsafe_code)]
//! Drawing tabs: the 2D sheet editor shown instead of the 3D Part Studio UI when the
//! active tab is a Drawing (`DocumentSnapshot::drawing` is `Some`).
//!
//! Everything here is egui painting of data the node already evaluated
//! (`DocumentSnapshot::drawing_views`: projected visible / hidden curves and the sketch
//! dimensions with their tolerances). The client never edits model geometry from a drawing:
//! the only edits are the sheet (`SetDrawingSheet`), the views (`UpsertDrawingView`,
//! `DeleteDrawingView`) and the annotations (`UpsertDrawingAnnotation`,
//! `DeleteDrawingAnnotation`: centre marks, centrelines, dimensions, labels), all undoable and
//! disabled while the document is read-only. The node lays the annotations out. Export
//! (`ExportDrawing`, DXF / PDF) is written by the node.
//!
//! Sheet coordinates are paper mm, origin lower-left, `+y` up; a view curve point `p` (view
//! mm, model scale 1) lands at `view.position_mm + p * view.scale`.

use crate::widgets::WindowPlacement as _;
use inventia_math::assembly_solver::MateAnchorKind;
use inventia_protocol::drawing::{LINE_PITCH_MM, TEXT_HEIGHT_MM, text_width_mm};
use inventia_protocol::{
    DrawingAnnotation, DrawingAnnotationGeometry, DrawingAnnotationKind, DrawingMeasure, DrawingSnap,
    ClientRequest, DocumentSnapshot, DrawingCurve, DrawingDimension, DrawingDimensionKind, DrawingExportFormat,
    DrawingSheet, DrawingView, DrawingViewDirection, DrawingViewGeometry, DrawingViewSource, SheetOrientation,
    SheetSize, StudioTabKind,
};

use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;

/// Asks for the export file path (`default_name`, format). The app uses the native save dialog;
/// tests swap in a stub.
pub type ExportPathPicker = fn(&str, DrawingExportFormat) -> Option<String>;

/// The four standard directions, in the order of [`DrawingTabState::add_directions`].
pub const DIRECTIONS: [DrawingViewDirection; 4] =
    [DrawingViewDirection::Front, DrawingViewDirection::Top, DrawingViewDirection::Right, DrawingViewDirection::Iso];

/// Scale presets offered by the scale boxes (paper mm per model mm).
pub const SCALES: [f64; 9] = [10.0, 5.0, 2.0, 1.0, 0.5, 0.2, 0.1, 0.05, 0.02];

/// What a click on the sheet does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DrawingTool {
    /// Select, move and delete views and annotations.
    #[default]
    Select,
    Dimension,
    CenterMark,
    Centerline,
    Label,
}

impl DrawingTool {
    pub const ALL: [Self; 5] = [Self::Select, Self::Dimension, Self::CenterMark, Self::Centerline, Self::Label];

    pub fn name(self) -> &'static str {
        match self {
            Self::Select => "Select",
            Self::Dimension => "Dimension",
            Self::CenterMark => "Center Mark",
            Self::Centerline => "Centerline",
            Self::Label => "Label",
        }
    }

    /// What to click next.
    fn hint(self, picks: &[(u64, Pick)]) -> &'static str {
        match (self, picks.first().map(|p| &p.1), picks.len()) {
            (Self::Select, ..) => "",
            (Self::Dimension, None, _) => "Dimension: click a circle, an edge or a point",
            (Self::Dimension, Some(Pick::Point(_)), 1) => "Dimension: click the second point",
            (Self::Dimension, ..) => "Dimension: click where the value goes",
            (Self::CenterMark, ..) => "Center Mark: click a circle",
            (Self::Centerline, None, _) => "Centerline: click the first point (a hole center, edge middle or corner)",
            (Self::Centerline, ..) => "Centerline: click the second point",
            (Self::Label, ..) => "Label: click a point for a label with an arrow, or empty paper for free text",
        }
    }
}

/// Something of a view that was clicked with a tool.
#[derive(Clone, Debug, PartialEq)]
pub enum Pick {
    Point(DrawingSnap),
    /// A straight edge (its midpoint's snap, with `ends`).
    Edge(DrawingSnap),
    /// The rim of a circular edge.
    Circle(DrawingSnap),
}

/// Client-only state of the Drawing tab UI.
pub struct DrawingTabState {
    pub tool: DrawingTool,
    /// What the current tool has so far: view id and pick.
    pub picks: Vec<(u64, Pick)>,
    pub selected_annotation: Option<u64>,
    /// An annotation's text being moved: id and the sheet-mm offset so far.
    pub drag_annotation: Option<(u64, [f64; 2])>,
    /// The label whose text is being typed (id 0 = a new one).
    pub label_edit: Option<DrawingAnnotation>,
    /// View selected on the sheet / in the views list.
    pub selected_view: Option<u64>,
    /// "Add view": the chosen part / assembly.
    pub add_source: Option<DrawingViewSource>,
    /// "Add view": which of [`DIRECTIONS`] to place.
    pub add_directions: [bool; 4],
    /// "Add view": scale of the new views.
    pub add_scale: f64,
    /// Sheet zoom (1 = fit the paper into the panel) and pan (points).
    pub zoom: f32,
    pub pan: egui::Vec2,
    /// A view being moved on the sheet: id and the sheet-mm offset so far.
    pub drag: Option<(u64, [f64; 2])>,
    pub pick_export_path: ExportPathPicker,
    ink: crate::drawing_ink::Ink,
}

impl Default for DrawingTabState {
    fn default() -> Self {
        Self {
            tool: DrawingTool::Select,
            picks: Vec::new(),
            selected_annotation: None,
            drag_annotation: None,
            label_edit: None,
            selected_view: None,
            add_source: None,
            add_directions: [true; 4],
            add_scale: 1.0,
            zoom: 1.0,
            pan: egui::Vec2::ZERO,
            drag: None,
            pick_export_path: crate::launcher::pick_save_drawing_dialog,
            ink: Default::default(),
        }
    }
}

/// `true` when the active tab is a Drawing tab.
pub fn is_drawing_tab(snapshot: &DocumentSnapshot) -> bool {
    snapshot.drawing.is_some()
}

pub fn direction_name(d: DrawingViewDirection) -> &'static str {
    match d {
        DrawingViewDirection::Front => "Front",
        DrawingViewDirection::Top => "Top",
        DrawingViewDirection::Right => "Right",
        DrawingViewDirection::Iso => "Iso",
    }
}

/// `"1:2"`, `"1:1"`, `"5:1"`.
pub fn scale_label(scale: f64) -> String {
    let fmt = |v: f64| {
        if (v - v.round()).abs() < 1e-9 { format!("{}", v.round() as i64) } else { format!("{v:.2}") }
    };
    if scale >= 1.0 { format!("{}:1", fmt(scale)) } else { format!("1:{}", fmt(1.0 / scale)) }
}

/// What a dimension shows on the sheet: its value text followed by the sketch tolerance
/// (`"20 ±0.1"`).
pub fn dimension_label(d: &DrawingDimension) -> String {
    match d.tolerance.as_deref().map(str::trim) {
        Some(t) if !t.is_empty() => format!("{} {t}", d.text),
        _ => d.text.clone(),
    }
}

/// Parts of Part Studio tabs and Assembly tabs a view can show, with their labels.
pub fn view_sources(snapshot: &DocumentSnapshot) -> Vec<(DrawingViewSource, String)> {
    let kind_of = |tab_id| snapshot.tabs.iter().find(|t| t.id == tab_id).map(|t| t.kind);
    let mut out: Vec<(DrawingViewSource, String)> = Vec::new();
    for e in &snapshot.part_catalog {
        if e.instance_id.is_some() || kind_of(e.tab_id) != Some(StudioTabKind::PartStudio) {
            continue;
        }
        let source = DrawingViewSource::Part { tab_id: e.tab_id, part_id: e.part.part_id };
        if !out.iter().any(|(s, _)| *s == source) {
            out.push((source, format!("{} / {}", e.tab_name, e.part.name)));
        }
    }
    for t in snapshot.tabs.iter().filter(|t| t.kind == StudioTabKind::Assembly) {
        out.push((DrawingViewSource::Assembly { tab_id: t.id }, format!("{} (assembly)", t.name)));
    }
    out
}

/// Standard third-angle placement on a `[w, h]` sheet: front lower-left, top above it, right
/// to its right, iso upper-right (sheet position of the model origin).
pub fn standard_position(sheet_mm: [f64; 2], d: DrawingViewDirection) -> [f64; 2] {
    let [w, h] = sheet_mm;
    match d {
        DrawingViewDirection::Front => [0.3 * w, 0.3 * h],
        DrawingViewDirection::Top => [0.3 * w, 0.7 * h],
        DrawingViewDirection::Right => [0.62 * w, 0.3 * h],
        DrawingViewDirection::Iso => [0.78 * w, 0.7 * h],
    }
}

/// "Add view": one `UpsertDrawingView` (new id) per chosen direction of `source`.
pub fn add_view_requests(
    sheet: &DrawingSheet,
    source: DrawingViewSource,
    label: &str,
    directions: &[DrawingViewDirection],
    scale: f64,
) -> Vec<ClientRequest> {
    let dims = sheet.dimensions_mm();
    directions
        .iter()
        .map(|&d| ClientRequest::UpsertDrawingView {
            view: DrawingView {
                id: 0,
                name: format!("{label} - {}", direction_name(d)),
                source,
                direction: d,
                scale,
                position_mm: standard_position(dims, d),
            },
        })
        .collect()
}

/// Paper mm <-> screen points for the sheet panel.
#[derive(Clone, Copy, Debug)]
pub struct SheetTransform {
    /// Screen position of the sheet's lower-left corner.
    pub origin: egui::Pos2,
    pub px_per_mm: f32,
}

impl SheetTransform {
    /// Fits a `sheet_mm` paper into `rect` (with a margin), then applies `zoom` and `pan`.
    pub fn fit(rect: egui::Rect, sheet_mm: [f64; 2], zoom: f32, pan: egui::Vec2) -> Self {
        let margin = 16.0;
        let (w, h) = (sheet_mm[0].max(1.0) as f32, sheet_mm[1].max(1.0) as f32);
        let fit = ((rect.width() - 2.0 * margin) / w).min((rect.height() - 2.0 * margin) / h).max(0.01);
        let s = fit * zoom;
        let c = rect.center() + pan;
        Self { origin: egui::pos2(c.x - 0.5 * w * s, c.y + 0.5 * h * s), px_per_mm: s }
    }

    pub fn to_screen(&self, p: [f64; 2]) -> egui::Pos2 {
        egui::pos2(self.origin.x + p[0] as f32 * self.px_per_mm, self.origin.y - p[1] as f32 * self.px_per_mm)
    }

    pub fn to_sheet(&self, p: egui::Pos2) -> [f64; 2] {
        [((p.x - self.origin.x) / self.px_per_mm) as f64, ((self.origin.y - p.y) / self.px_per_mm) as f64]
    }
}

/// Sheet mm of view point `p` (view mm) for a view at `position_mm` / `scale`.
pub fn view_to_sheet(position_mm: [f64; 2], scale: f64, p: [f64; 2]) -> [f64; 2] {
    [position_mm[0] + p[0] * scale, position_mm[1] + p[1] * scale]
}

/// Points along a curve in view mm (circles / arcs sampled).
pub fn curve_points(c: &DrawingCurve) -> Vec<[f64; 2]> {
    let arc = |center: [f64; 2], r: f64, a0: f64, a1: f64| {
        let n = (((a1 - a0).abs() / (std::f64::consts::TAU / 64.0)).ceil() as usize).clamp(2, 128);
        (0..=n)
            .map(|i| {
                let a = a0 + (a1 - a0) * i as f64 / n as f64;
                [center[0] + r * a.cos(), center[1] + r * a.sin()]
            })
            .collect::<Vec<_>>()
    };
    match c {
        DrawingCurve::Line { a, b } => vec![*a, *b],
        DrawingCurve::Circle { center, radius } => arc(*center, *radius, 0.0, std::f64::consts::TAU),
        DrawingCurve::Arc { center, radius, start_rad, end_rad } => {
            let mut end = *end_rad;
            while end <= *start_rad {
                end += std::f64::consts::TAU;
            }
            arc(*center, *radius, *start_rad, end)
        }
        DrawingCurve::Polyline(p) => p.clone(),
    }
}

/// Sheet-mm bounding box `(min, max)` of a view's curves, `None` when it has none.
pub fn view_bounds(view: &DrawingView, geom: Option<&DrawingViewGeometry>) -> Option<([f64; 2], [f64; 2])> {
    let geom = geom?;
    let mut min = [f64::INFINITY; 2];
    let mut max = [f64::NEG_INFINITY; 2];
    for c in geom.visible.iter().chain(&geom.hidden) {
        for p in curve_points(c) {
            let q = view_to_sheet(view.position_mm, view.scale, p);
            for k in 0..2 {
                min[k] = min[k].min(q[k]);
                max[k] = max[k].max(q[k]);
            }
        }
    }
    min[0].is_finite().then_some((min, max))
}

fn geometry_of<'a>(snapshot: &'a DocumentSnapshot, index: usize, view: &DrawingView) -> Option<&'a DrawingViewGeometry> {
    snapshot
        .drawing_views
        .get(index)
        .filter(|g| g.view_id == view.id)
        .or_else(|| snapshot.drawing_views.iter().find(|g| g.view_id == view.id))
}

/// Topmost view whose box (padded by 3 mm) contains `p` (sheet mm).
fn view_at(snapshot: &DocumentSnapshot, p: [f64; 2]) -> Option<u64> {
    let drawing = snapshot.drawing.as_ref()?;
    drawing.views.iter().enumerate().rev().find_map(|(i, v)| {
        let (min, max) = view_bounds(v, geometry_of(snapshot, i, v))
            .unwrap_or((v.position_mm, v.position_mm));
        let pad = 3.0;
        (p[0] >= min[0] - pad && p[0] <= max[0] + pad && p[1] >= min[1] - pad && p[1] <= max[1] + pad).then_some(v.id)
    })
}

const POINT_PICK_PX: f32 = 9.0;
const CURVE_PICK_PX: f32 = 6.0;

fn segment_distance(p: egui::Pos2, a: egui::Pos2, b: egui::Pos2) -> f32 {
    let d = b - a;
    let t = if d.length_sq() > 0.0 { ((p - a).dot(d) / d.length_sq()).clamp(0.0, 1.0) } else { 0.0 };
    (a + d * t).distance(p)
}

/// What `tool` would pick at the screen position `p`. `view`: only in that view.
pub fn pick_at(snapshot: &DocumentSnapshot, xf: &SheetTransform, p: egui::Pos2, tool: DrawingTool, view: Option<u64>) -> Option<(u64, Pick)> {
    let drawing = snapshot.drawing.as_ref()?;
    let points_only = tool != DrawingTool::CenterMark && (tool != DrawingTool::Dimension || view.is_some());
    // (is a curve hit, distance): points win over the curves they lie on.
    let mut best: Option<((bool, f32), u64, Pick)> = None;
    let mut offer = |curve: bool, dist: f32, id: u64, pick: Pick| {
        if dist <= if curve { CURVE_PICK_PX } else { POINT_PICK_PX } && best.as_ref().is_none_or(|b| (curve, dist) < b.0) {
            best = Some(((curve, dist), id, pick));
        }
    };
    for (i, v) in drawing.views.iter().enumerate().filter(|(_, v)| view.is_none_or(|id| id == v.id)) {
        let Some(g) = geometry_of(snapshot, i, v) else { continue };
        let screen = |q: [f64; 2]| xf.to_screen(view_to_sheet(v.position_mm, v.scale, q));
        // The rim of an arc counts only where the view draws a curve.
        let on_drawn_curve = || {
            g.visible.iter().chain(&g.hidden).any(|c| {
                !matches!(c, DrawingCurve::Line { .. })
                    && curve_points(c).windows(2).any(|w| segment_distance(p, screen(w[0]), screen(w[1])) <= CURVE_PICK_PX)
            })
        };
        for s in &g.snaps {
            let at = screen(s.pos);
            if tool == DrawingTool::CenterMark {
                if s.circle.is_some() {
                    offer(false, at.distance(p), v.id, Pick::Circle(s.clone()));
                }
            } else {
                offer(false, at.distance(p), v.id, Pick::Point(s.clone()));
            }
            if points_only {
                continue;
            }
            if let Some((r, _)) = s.circle {
                let miss = (at.distance(p) - (r * v.scale) as f32 * xf.px_per_mm).abs();
                if miss <= CURVE_PICK_PX && on_drawn_curve() {
                    offer(true, miss, v.id, Pick::Circle(s.clone()));
                }
            }
            if tool == DrawingTool::Dimension
                && let Some([a, b]) = s.ends
            {
                offer(true, segment_distance(p, screen(a), screen(b)), v.id, Pick::Edge(s.clone()));
            }
        }
    }
    best.map(|(_, id, pick)| (id, pick))
}

/// Measuring direction of a linear dimension from where its value is placed: beside the points
/// it measures their height, above or below them their width, diagonally their true distance.
pub fn measure_for_label(a: [f64; 2], b: [f64; 2], label: [f64; 2]) -> DrawingMeasure {
    let within = |k: usize| label[k] >= a[k].min(b[k]) && label[k] <= a[k].max(b[k]);
    if (a[0] - b[0]).abs() < 1e-6 {
        DrawingMeasure::Vertical
    } else if (a[1] - b[1]).abs() < 1e-6 {
        DrawingMeasure::Horizontal
    } else {
        match (within(0), within(1)) {
            (true, false) => DrawingMeasure::Horizontal,
            (false, true) => DrawingMeasure::Vertical,
            _ => DrawingMeasure::Aligned,
        }
    }
}

/// The two measured points of the picks of a linear dimension (view mm).
fn measured_points(picks: &[(u64, Pick)]) -> Option<[[f64; 2]; 2]> {
    match picks {
        [(_, Pick::Edge(e))] => e.ends,
        [(_, Pick::Point(a)), (_, Pick::Point(b))] => Some([a.pos, b.pos]),
        _ => None,
    }
}

/// The dimension the picks give with its value at `label_pos` (view mm).
fn dimension_from_picks(picks: &[(u64, Pick)], label_pos: [f64; 2]) -> Option<DrawingAnnotationKind> {
    let view_id = picks.first()?.0;
    if let [(_, Pick::Circle(c))] = picks {
        let (_, full) = c.circle?;
        return Some(DrawingAnnotationKind::RadialDimension { view_id, at: c.anchor(), diameter: full, label_pos });
    }
    let [pa, pb] = measured_points(picks)?;
    let (a, b) = match picks {
        [(_, Pick::Edge(e))] => (e.anchor_of(MateAnchorKind::EdgeEndpoint, 0), e.anchor_of(MateAnchorKind::EdgeEndpoint, 1)),
        [(_, Pick::Point(a)), (_, Pick::Point(b))] => (a.anchor(), b.anchor()),
        _ => return None,
    };
    Some(DrawingAnnotationKind::LinearDimension { view_id, a, b, measure: measure_for_label(pa, pb, label_pos), label_pos })
}

/// A click at `p` with an annotation tool. Returns the annotation it completes.
fn tool_click(ui_state: &mut ClientUiState, xf: &SheetTransform, p: egui::Pos2) -> Option<DrawingAnnotationKind> {
    let snapshot = &ui_state.snapshot;
    let st = &mut ui_state.drawing_tab;
    let sheet = xf.to_sheet(p);
    let first_view = st.picks.first().map(|x| x.0);
    let done = match st.tool {
        DrawingTool::Select => None,
        DrawingTool::CenterMark => match pick_at(snapshot, xf, p, st.tool, None)? {
            (view_id, Pick::Circle(c)) => Some(DrawingAnnotationKind::CenterMark { view_id, at: c.anchor() }),
            _ => None,
        },
        DrawingTool::Centerline => {
            st.picks.push(pick_at(snapshot, xf, p, st.tool, first_view)?);
            match st.picks.as_slice() {
                [(view_id, Pick::Point(a)), (_, Pick::Point(b))] => {
                    Some(DrawingAnnotationKind::Centerline { view_id: *view_id, a: a.anchor(), b: b.anchor() })
                }
                _ => None,
            }
        }
        DrawingTool::Dimension => {
            let ready = measured_points(&st.picks).is_some() || matches!(st.picks.first(), Some((_, Pick::Circle(_))));
            if ready {
                let v = snapshot.drawing.as_ref()?.views.iter().find(|v| Some(v.id) == first_view)?;
                let label = [(sheet[0] - v.position_mm[0]) / v.scale, (sheet[1] - v.position_mm[1]) / v.scale];
                dimension_from_picks(&st.picks, label)
            } else {
                st.picks.push(pick_at(snapshot, xf, p, st.tool, first_view)?);
                None
            }
        }
        DrawingTool::Label => {
            let (position_mm, leader) = match pick_at(snapshot, xf, p, st.tool, None) {
                Some((view_id, Pick::Point(s))) => ([15.0, 12.0], Some((view_id, s.anchor()))),
                _ => (sheet, None),
            };
            st.label_edit = Some(DrawingAnnotation { id: 0, kind: DrawingAnnotationKind::Label { text: String::new(), position_mm, leader } });
            None
        }
    };
    if done.is_some() {
        st.picks.clear();
    }
    done
}

/// Topmost annotation at the screen position `p`.
fn annotation_at(snapshot: &DocumentSnapshot, xf: &SheetTransform, p: egui::Pos2) -> Option<u64> {
    snapshot.drawing_annotations.iter().rev().find_map(|a| {
        let on_line = a.lines.iter().chain(&a.center_lines).any(|[s, e]| segment_distance(p, xf.to_screen(*s), xf.to_screen(*e)) <= CURVE_PICK_PX);
        let on_text = a.text.as_ref().is_some_and(|(at, text)| {
            let width = text.lines().map(text_width_mm).fold(3.5, f64::max);
            let down = text.lines().count().saturating_sub(1) as f64 * LINE_PITCH_MM;
            let x = if a.left { at[0] } else { at[0] - 0.5 * width };
            let r = egui::Rect::from_two_pos(xf.to_screen([x, at[1] - down]), xf.to_screen([x + width, at[1] + TEXT_HEIGHT_MM]));
            r.expand(3.0).contains(p)
        });
        (on_line || on_text).then_some(a.id)
    })
}

/// `a` with its text moved by `off` (sheet mm); `None` when it has none to move.
fn moved_annotation(drawing: &inventia_protocol::DrawingDef, a: &DrawingAnnotation, off: [f64; 2]) -> Option<DrawingAnnotation> {
    let scale = drawing.views.iter().find(|v| Some(v.id) == a.view_id()).map_or(1.0, |v| v.scale);
    let mut a = a.clone();
    match &mut a.kind {
        DrawingAnnotationKind::LinearDimension { label_pos, .. } | DrawingAnnotationKind::RadialDimension { label_pos, .. } => {
            *label_pos = [label_pos[0] + off[0] / scale, label_pos[1] + off[1] / scale];
        }
        DrawingAnnotationKind::Label { position_mm, .. } => *position_mm = [position_mm[0] + off[0], position_mm[1] + off[1]],
        _ => return None,
    }
    Some(a)
}

fn annotation_name(a: &DrawingAnnotation, geom: Option<&DrawingAnnotationGeometry>) -> String {
    let text = geom.and_then(|g| g.text.as_ref()).map_or("", |t| t.1.as_str());
    match &a.kind {
        DrawingAnnotationKind::CenterMark { .. } => "Center mark".into(),
        DrawingAnnotationKind::Centerline { .. } => "Centerline".into(),
        DrawingAnnotationKind::LinearDimension { .. } | DrawingAnnotationKind::RadialDimension { .. } => format!("Dimension {text}"),
        DrawingAnnotationKind::Label { text, .. } => format!("Label \"{}\"", text.chars().take(24).collect::<String>()),
    }
}

/// The window a label's text is typed in.
fn draw_label_window(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(edit) = &mut ui_state.drawing_tab.label_edit else { return };
    let DrawingAnnotationKind::Label { text, .. } = &mut edit.kind else { return };
    let (mut save, mut cancel) = (false, ctx.input(|i| i.key_pressed(egui::Key::Escape)));
    egui::Window::new("Label").collapsible(false).resizable(true).min_size(crate::widgets::DIALOG_MIN_SIZE).show_dialog(ctx, |ui| {
        let r = ui.add(egui::TextEdit::multiline(text).hint_text("Label text (Shift+Enter: new line)").desired_rows(2).return_key(egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::Enter)).char_limit(inventia_protocol::drawing::MAX_LABEL_CHARS).desired_width(260.0));
        save = ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
        if !r.has_focus() && !save {
            r.request_focus();
        }
        ui.horizontal(|ui| {
            save |= ui.add_enabled(!text.trim().is_empty(), egui::Button::new("OK")).clicked();
            cancel |= ui.button("Cancel").clicked();
        });
    });
    if save && !text.trim().is_empty() {
        rpc.send(ClientRequest::UpsertDrawingAnnotation { annotation: edit.clone() });
        ui_state.drawing_tab.label_edit = None;
    } else if cancel {
        ui_state.drawing_tab.label_edit = None;
    }
}

/// Drawing-tab top toolbar: annotation tools, export and sheet fit.
pub fn draw_toolbar(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let read_only = ui_state.is_read_only();
    for tool in DrawingTool::ALL {
        let on = ui_state.drawing_tab.tool == tool;
        if ui.add_enabled(!read_only || tool == DrawingTool::Select, egui::SelectableLabel::new(on, tool.name())).clicked() {
            ui_state.drawing_tab.tool = tool;
            ui_state.drawing_tab.picks.clear();
        }
    }
    ui.separator();
    let can_export = ui_state.doc_permissions().contains(inventia_protocol::cloud::Permissions::EXPORT);
    for (label, format) in [("Export DXF...", DrawingExportFormat::Dxf), ("Export PDF...", DrawingExportFormat::Pdf)] {
        if ui
            .add_enabled(can_export, egui::Button::new(label))
            .on_hover_text("Write the sheet: frame, views, dimensions, annotations and texts")
            .clicked()
        {
            let name = ui_state
                .snapshot
                .tabs
                .iter()
                .find(|t| t.id == ui_state.snapshot.active_tab_id)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "drawing".into());
            if let Some(path) = (ui_state.drawing_tab.pick_export_path)(&name, format) {
                rpc.send(ClientRequest::ExportDrawing { path, format });
            }
        }
    }
    ui.separator();
    if ui.button("Fit Sheet").on_hover_text("Fit the whole sheet into the window").clicked() {
        ui_state.drawing_tab.zoom = 1.0;
        ui_state.drawing_tab.pan = egui::Vec2::ZERO;
    }
}

/// Drawing-tab left panel: sheet settings, the views list and "Add view".
pub fn draw_drawing_panel(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let read_only = ui_state.is_read_only();
    let Some(drawing) = ui_state.snapshot.drawing.clone() else {
        return;
    };
    ui.heading("Drawing");
    ui.separator();

    // Sheet.
    ui.label(egui::RichText::new("Sheet").strong());
    let mut sheet = drawing.sheet;
    let size_name = |s: SheetSize| match s {
        SheetSize::A4 => "A4".to_string(),
        SheetSize::A3 => "A3".to_string(),
        SheetSize::A2 => "A2".to_string(),
        SheetSize::A1 => "A1".to_string(),
        SheetSize::A0 => "A0".to_string(),
        SheetSize::Custom { width_mm, height_mm } => format!("{width_mm:.0} × {height_mm:.0} mm"),
    };
    ui.add_enabled_ui(!read_only, |ui| {
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("drawing_sheet_size").selected_text(size_name(sheet.size)).show_ui(ui, |ui| {
                for s in [SheetSize::A4, SheetSize::A3, SheetSize::A2, SheetSize::A1, SheetSize::A0] {
                    ui.selectable_value(&mut sheet.size, s, size_name(s));
                }
            });
            let orient = |o: SheetOrientation| match o {
                SheetOrientation::Landscape => "Landscape",
                SheetOrientation::Portrait => "Portrait",
            };
            egui::ComboBox::from_id_salt("drawing_sheet_orientation").selected_text(orient(sheet.orientation)).show_ui(ui, |ui| {
                for o in [SheetOrientation::Landscape, SheetOrientation::Portrait] {
                    ui.selectable_value(&mut sheet.orientation, o, orient(o));
                }
            });
        });
    });
    if sheet != drawing.sheet && !read_only {
        rpc.send(ClientRequest::SetDrawingSheet { sheet });
        if let Some(d) = &mut ui_state.snapshot.drawing {
            d.sheet = sheet;
        }
    }
    let [w, h] = drawing.sheet.dimensions_mm();
    ui.weak(format!("{w:.0} × {h:.0} mm"));
    ui.separator();

    // Views.
    ui.label(egui::RichText::new("Views").strong());
    if drawing.views.is_empty() {
        ui.weak("No views yet - add one below.");
    }
    let mut delete: Option<u64> = None;
    let mut rescale: Option<(DrawingView, f64)> = None;
    for (i, view) in drawing.views.iter().enumerate() {
        let error = geometry_of(&ui_state.snapshot, i, view).and_then(|g| g.error.clone());
        ui.horizontal(|ui| {
            let selected = ui_state.drawing_tab.selected_view == Some(view.id);
            let text = format!("{}  {}", view.name, scale_label(view.scale));
            if ui.selectable_label(selected, text).clicked() {
                ui_state.drawing_tab.selected_view = if selected { None } else { Some(view.id) };
            }
            if ui.add_enabled(!read_only, egui::Button::new("[x]").small()).on_hover_text("Delete view").clicked() {
                delete = Some(view.id);
            }
        });
        if let Some(err) = error {
            ui.colored_label(egui::Color32::from_rgb(220, 70, 60), format!("  {err}"));
        }
        if ui_state.drawing_tab.selected_view == Some(view.id) {
            ui.add_enabled_ui(!read_only, |ui| {
                ui.horizontal(|ui| {
                    ui.label("  Scale");
                    let mut s = view.scale;
                    egui::ComboBox::from_id_salt(("drawing_view_scale", view.id)).selected_text(scale_label(s)).show_ui(ui, |ui| {
                        for v in SCALES {
                            ui.selectable_value(&mut s, v, scale_label(v));
                        }
                    });
                    if s != view.scale {
                        rescale = Some((view.clone(), s));
                    }
                });
            });
        }
    }
    if !read_only {
        if let Some(view_id) = delete {
            rpc.send(ClientRequest::DeleteDrawingView { view_id });
            if ui_state.drawing_tab.selected_view == Some(view_id) {
                ui_state.drawing_tab.selected_view = None;
            }
        }
        if let Some((mut view, scale)) = rescale {
            view.scale = scale;
            rpc.send(ClientRequest::UpsertDrawingView { view });
        }
    }
    ui.separator();

    // Annotations.
    if !drawing.annotations.is_empty() {
        ui.label(egui::RichText::new("Annotations").strong());
        for (i, a) in drawing.annotations.iter().enumerate() {
            let geom = ui_state.snapshot.drawing_annotations.get(i).filter(|g| g.id == a.id).cloned();
            ui.horizontal(|ui| {
                let selected = ui_state.drawing_tab.selected_annotation == Some(a.id);
                let r = ui.selectable_label(selected, annotation_name(a, geom.as_ref()));
                if r.clicked() {
                    ui_state.drawing_tab.selected_annotation = (!selected).then_some(a.id);
                    ui_state.drawing_tab.selected_view = None;
                }
                let is_label = matches!(a.kind, DrawingAnnotationKind::Label { .. });
                if is_label && ui.add_enabled(!read_only, egui::Button::new("Edit").small()).clicked() {
                    ui_state.drawing_tab.label_edit = Some(a.clone());
                }
                if ui.add_enabled(!read_only, egui::Button::new("[x]").small()).on_hover_text("Delete annotation").clicked() {
                    rpc.send(ClientRequest::DeleteDrawingAnnotation { annotation_id: a.id });
                    ui_state.drawing_tab.selected_annotation = None;
                }
            });
            if let Some(err) = geom.and_then(|g| g.error) {
                ui.colored_label(egui::Color32::from_rgb(220, 70, 60), format!("  {err}"));
            }
        }
        ui.separator();
    }

    // Add view.
    ui.label(egui::RichText::new("Add view").strong());
    let sources = view_sources(&ui_state.snapshot);
    let st = &mut ui_state.drawing_tab;
    if st.add_source.is_some_and(|s| !sources.iter().any(|(x, _)| *x == s)) {
        st.add_source = None;
    }
    if st.add_source.is_none() {
        st.add_source = sources.first().map(|(s, _)| *s);
    }
    let mut add_clicked = false;
    ui.add_enabled_ui(!read_only, |ui| {
        let current = sources.iter().find(|(s, _)| Some(*s) == st.add_source).map(|(_, l)| l.clone());
        egui::ComboBox::from_id_salt("drawing_add_source")
            .width(200.0)
            .selected_text(current.unwrap_or_else(|| "(no parts)".into()))
            .show_ui(ui, |ui| {
                for (s, label) in &sources {
                    ui.selectable_value(&mut st.add_source, Some(*s), label);
                }
            });
        ui.horizontal_wrapped(|ui| {
            for (k, d) in DIRECTIONS.iter().enumerate() {
                ui.checkbox(&mut st.add_directions[k], direction_name(*d));
            }
        });
        ui.horizontal(|ui| {
            ui.label("Scale");
            egui::ComboBox::from_id_salt("drawing_add_scale").selected_text(scale_label(st.add_scale)).show_ui(ui, |ui| {
                for v in SCALES {
                    ui.selectable_value(&mut st.add_scale, v, scale_label(v));
                }
            });
        });
        let ready = st.add_source.is_some() && st.add_directions.iter().any(|b| *b);
        add_clicked = ui.add_enabled(ready, egui::Button::new("Add view")).clicked();
    });
    if add_clicked && !read_only && let Some(source) = st.add_source {
        let label = sources.iter().find(|(s, _)| *s == source).map(|(_, l)| l.as_str()).unwrap_or("View");
        // Part views are named after the part only.
        let label = label.rsplit(" / ").next().unwrap_or(label);
        let dirs: Vec<DrawingViewDirection> =
            DIRECTIONS.iter().zip(st.add_directions).filter(|(_, on)| *on).map(|(d, _)| *d).collect();
        for req in add_view_requests(&drawing.sheet, source, label, &dirs, st.add_scale) {
            rpc.send(req);
        }
    }
    ui.separator();
    ui.weak("Model geometry is read-only here: edit it in its Part Studio / Assembly.");
}

/// The sheet: paper, border, every view's visible (solid) and hidden (dashed) curves, its
/// dimensions with tolerance, its name and evaluation error, and the annotations. With the
/// Select tool a click selects a view or annotation, dragging one moves it (not read-only),
/// dragging empty paper pans and Delete removes the selection; the other tools place
/// annotations. The wheel zooms at the pointer. Ctrl+Z / Ctrl+Y undo and redo.
pub fn draw_sheet(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let read_only = ui_state.is_read_only();
    let Some(drawing) = ui_state.snapshot.drawing.clone() else {
        return;
    };
    let typing = ctx.wants_keyboard_input() || ui_state.drawing_tab.label_edit.is_some();
    if read_only {
        ui_state.drawing_tab.tool = DrawingTool::Select;
    }
    draw_label_window(ctx, ui_state, rpc);
    if !typing {
        use egui::{Key, Modifiers};
        // The longer shortcut first: egui matches Ctrl+Shift+Z as Ctrl+Z too.
        let (redo, undo, esc) = ctx.input_mut(|i| {
            let redo = i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z) | i.consume_key(Modifiers::COMMAND, Key::Y);
            (redo, i.consume_key(Modifiers::COMMAND, Key::Z), i.key_pressed(Key::Escape))
        });
        if !read_only && (redo || undo) {
            rpc.send(if redo { ClientRequest::Redo } else { ClientRequest::Undo });
            ui_state.drawing_tab.picks.clear();
        }
        if esc {
            let st = &mut ui_state.drawing_tab;
            if st.picks.is_empty() {
                st.tool = DrawingTool::Select;
                st.selected_annotation = None;
                st.selected_view = None;
            }
            st.picks.clear();
        }
    }
    let frame = egui::Frame::central_panel(&ctx.style()).fill(egui::Color32::from_gray(70));
    egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
        let rect = ui.max_rect();
        let resp = ui.allocate_rect(rect, egui::Sense::click_and_drag());
        let st = &mut ui_state.drawing_tab;

        // Zoom (wheel over the sheet): the paper point under the pointer stays there.
        if let Some(p) = resp.hover_pos() {
            let dy = ui.input(|i| i.smooth_scroll_delta.y);
            if dy != 0.0 {
                let zoom = (st.zoom * (1.0 + dy * 0.0015)).clamp(0.1, 50.0);
                let from_center = p - rect.center();
                st.pan = from_center - (from_center - st.pan) * (zoom / st.zoom);
                st.zoom = zoom;
            }
        }
        let sheet_mm = drawing.sheet.dimensions_mm();
        let xf = SheetTransform::fit(rect, sheet_mm, st.zoom, st.pan);
        let selecting = st.tool == DrawingTool::Select;

        // Pointer: select / move views and annotations, pan.
        // Other buttons move the sheet, also from on top of a view.
        if resp.drag_started_by(egui::PointerButton::Primary)
            && selecting
            && let Some(p) = ui.input(|i| i.pointer.press_origin())
        {
            if let Some(id) = annotation_at(&ui_state.snapshot, &xf, p) {
                let st = &mut ui_state.drawing_tab;
                (st.selected_annotation, st.selected_view) = (Some(id), None);
                if !read_only {
                    st.drag_annotation = Some((id, [0.0, 0.0]));
                }
            } else if let Some(id) = view_at(&ui_state.snapshot, xf.to_sheet(p)) {
                let st = &mut ui_state.drawing_tab;
                (st.selected_view, st.selected_annotation) = (Some(id), None);
                if !read_only {
                    st.drag = Some((id, [0.0, 0.0]));
                }
            }
        }
        let st = &mut ui_state.drawing_tab;
        if resp.dragged() {
            let d = resp.drag_delta();
            if let Some((_, off)) = st.drag.as_mut().or(st.drag_annotation.as_mut()) {
                off[0] += (d.x / xf.px_per_mm) as f64;
                off[1] -= (d.y / xf.px_per_mm) as f64;
            } else {
                st.pan += d;
            }
        }
        if resp.drag_stopped() {
            let moved = |off: [f64; 2]| off[0] != 0.0 || off[1] != 0.0;
            if let Some((id, off)) = st.drag_annotation.take()
                && moved(off)
                && let Some(annotation) = drawing.annotations.iter().find(|a| a.id == id).and_then(|a| moved_annotation(&drawing, a, off))
            {
                // Shown moved until the node answers.
                if let Some(t) = ui_state.snapshot.drawing_annotations.iter_mut().find(|g| g.id == id).and_then(|g| g.text.as_mut()) {
                    t.0 = [t.0[0] + off[0], t.0[1] + off[1]];
                }
                rpc.send(ClientRequest::UpsertDrawingAnnotation { annotation });
            }
            if let Some((id, off)) = st.drag.take()
                && moved(off)
                && let Some(d) = &mut ui_state.snapshot.drawing
                && let Some(v) = d.views.iter_mut().find(|v| v.id == id)
            {
                v.position_mm = [v.position_mm[0] + off[0], v.position_mm[1] + off[1]];
                rpc.send(ClientRequest::UpsertDrawingView { view: v.clone() });
                for g in ui_state.snapshot.drawing_annotations.iter_mut().filter(|g| g.view_id == Some(id)) {
                    shift_annotation(g, off);
                }
            }
        }
        if let Some(p) = resp.interact_pointer_pos().filter(|_| resp.clicked()) {
            if !selecting {
                if ui_state.drawing_tab.label_edit.is_none()
                    && let Some(kind) = tool_click(ui_state, &xf, p)
                {
                    rpc.send(ClientRequest::UpsertDrawingAnnotation { annotation: DrawingAnnotation { id: 0, kind } });
                }
            } else {
                let annotation = annotation_at(&ui_state.snapshot, &xf, p);
                let view = if annotation.is_some() { None } else { view_at(&ui_state.snapshot, xf.to_sheet(p)) };
                let st = &mut ui_state.drawing_tab;
                (st.selected_annotation, st.selected_view) = (annotation, view);
                if resp.double_clicked()
                    && !read_only
                    && let Some(a) = drawing.annotations.iter().find(|a| Some(a.id) == annotation)
                    && matches!(a.kind, DrawingAnnotationKind::Label { .. })
                {
                    st.label_edit = Some(a.clone());
                }
            }
        }
        if !read_only && !typing && ctx.input(|i| i.key_pressed(egui::Key::Delete)) {
            let st = &mut ui_state.drawing_tab;
            if let Some(annotation_id) = st.selected_annotation.take() {
                rpc.send(ClientRequest::DeleteDrawingAnnotation { annotation_id });
            } else if let Some(view_id) = st.selected_view.take() {
                rpc.send(ClientRequest::DeleteDrawingView { view_id });
            }
        }

        let painter = ui.painter_at(rect);
        paint_sheet(painter.clone(), &xf, &ui_state.snapshot, &mut ui_state.drawing_tab);
        paint_annotations(&painter, &xf, &ui_state.snapshot, &ui_state.drawing_tab);
        if !selecting {
            paint_tool(&painter, &xf, &ui_state.snapshot, &ui_state.drawing_tab, resp.hover_pos());
            let hint = ui_state.drawing_tab.tool.hint(&ui_state.drawing_tab.picks);
            painter.text(rect.center_top() + egui::vec2(0.0, 4.0), egui::Align2::CENTER_TOP, hint, egui::FontId::proportional(13.0), egui::Color32::WHITE);
        }
    });
}

fn shift_annotation(g: &mut DrawingAnnotationGeometry, off: [f64; 2]) {
    let shift = |p: &mut [f64; 2]| *p = [p[0] + off[0], p[1] + off[1]];
    for l in g.lines.iter_mut().chain(&mut g.center_lines).chain(&mut g.arrows) {
        l.iter_mut().for_each(shift);
    }
    if let Some((p, _)) = &mut g.text {
        shift(p);
    }
}

const SELECT_COLOR: egui::Color32 = egui::Color32::from_rgb(52, 152, 219);

fn paint_annotations(painter: &egui::Painter, xf: &SheetTransform, snapshot: &DocumentSnapshot, st: &DrawingTabState) {
    let font_px = (3.5 * xf.px_per_mm).clamp(8.0, 40.0);
    for g in &snapshot.drawing_annotations {
        let mut g = g.clone();
        if let Some((_, off)) = st.drag.filter(|(id, _)| Some(*id) == g.view_id) {
            shift_annotation(&mut g, off);
        }
        if let (Some((_, off)), Some((p, _))) = (st.drag_annotation.filter(|(id, _)| *id == g.id), &mut g.text) {
            *p = [p[0] + off[0], p[1] + off[1]];
        }
        let color = if st.selected_annotation == Some(g.id) {
            SELECT_COLOR
        } else if g.error.is_some() {
            egui::Color32::from_rgb(200, 40, 40)
        } else {
            egui::Color32::from_gray(20)
        };
        let stroke = egui::Stroke::new(1.0_f32, color);
        for [a, b] in &g.lines {
            painter.line_segment([xf.to_screen(*a), xf.to_screen(*b)], stroke);
        }
        for [a, b] in &g.center_lines {
            let mm = xf.px_per_mm.max(1.0);
            painter.extend(egui::Shape::dashed_line_with_offset(
                &[xf.to_screen(*a), xf.to_screen(*b)],
                stroke,
                &[6.0 * mm, 1.0 * mm],
                &[1.2 * mm, 1.2 * mm],
                0.0,
            ));
        }
        for [tip, from] in &g.arrows {
            paint_arrow(painter, xf.to_screen(*tip), xf.to_screen(*from), font_px, color);
        }
        if let Some((p, text)) = &g.text {
            let align = if g.left { egui::Align2::LEFT_BOTTOM } else { egui::Align2::CENTER_BOTTOM };
            for (i, line) in text.lines().enumerate() {
                painter.text(xf.to_screen([p[0], p[1] - i as f64 * LINE_PITCH_MM]), align, line, egui::FontId::proportional(font_px), color);
            }
        }
    }
}

/// The picks so far, what a click would pick, and the dimension being placed.
fn paint_tool(painter: &egui::Painter, xf: &SheetTransform, snapshot: &DocumentSnapshot, st: &DrawingTabState, pointer: Option<egui::Pos2>) {
    let Some(drawing) = &snapshot.drawing else { return };
    let color = egui::Color32::from_rgb(230, 126, 34);
    let stroke = egui::Stroke::new(2.0_f32, color);
    let mark = |view_id: u64, pick: &Pick| {
        let Some(v) = drawing.views.iter().find(|v| v.id == view_id) else { return };
        let at = |p: [f64; 2]| xf.to_screen(view_to_sheet(v.position_mm, v.scale, p));
        match pick {
            Pick::Point(s) => {
                painter.circle_stroke(at(s.pos), 5.0, stroke);
            }
            Pick::Circle(s) => {
                painter.circle_stroke(at(s.pos), (s.circle.map_or(0.0, |c| c.0) * v.scale) as f32 * xf.px_per_mm, stroke);
            }
            Pick::Edge(s) => {
                if let Some([a, b]) = s.ends {
                    painter.line_segment([at(a), at(b)], stroke);
                }
            }
        }
    };
    for (view_id, pick) in &st.picks {
        mark(*view_id, pick);
    }
    let Some(p) = pointer.filter(|_| st.label_edit.is_none()) else { return };
    let first = st.picks.first();
    let placing = st.tool == DrawingTool::Dimension && (measured_points(&st.picks).is_some() || matches!(first, Some((_, Pick::Circle(_)))));
    if !placing {
        if let Some((view_id, pick)) = pick_at(snapshot, xf, p, st.tool, first.map(|x| x.0)) {
            mark(view_id, &pick);
        }
        return;
    }
    let Some(v) = drawing.views.iter().find(|v| Some(v.id) == first.map(|x| x.0)) else { return };
    let q = xf.to_sheet(p);
    let label_pos = [(q[0] - v.position_mm[0]) / v.scale, (q[1] - v.position_mm[1]) / v.scale];
    let mut d = DrawingDimension {
        sketch_id: 0,
        dimension_id: 0,
        kind: DrawingDimensionKind::Linear,
        a: [0.0; 2],
        b: [0.0; 2],
        direction: [0.0; 2],
        label_pos,
        value: 0.0,
        text: String::new(),
        tolerance: None,
    };
    if let Some((_, Pick::Circle(c))) = first {
        let (r, full) = c.circle.unwrap_or((0.0, true));
        let u = [label_pos[0] - c.pos[0], label_pos[1] - c.pos[1]];
        let l = u[0].hypot(u[1]).max(1e-9);
        let rim = |s: f64| [c.pos[0] + s * r * u[0] / l, c.pos[1] + s * r * u[1] / l];
        d.kind = if full { DrawingDimensionKind::Diameter } else { DrawingDimensionKind::Radius };
        d.a = if full { rim(-1.0) } else { c.pos };
        d.b = rim(1.0);
        d.text = if full { format!("Ø{:.2}", 2.0 * r) } else { format!("R{r:.2}") };
    } else if let Some([a, b]) = measured_points(&st.picks) {
        let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
        let len = dx.hypot(dy).max(1e-9);
        (d.a, d.b) = (a, b);
        d.direction = match measure_for_label(a, b, label_pos) {
            DrawingMeasure::Horizontal => [1.0, 0.0],
            DrawingMeasure::Vertical => [0.0, 1.0],
            DrawingMeasure::Aligned => [dx / len, dy / len],
        };
        d.text = format!("{:.2}", (dx * d.direction[0] + dy * d.direction[1]).abs());
    }
    let to_screen = |p: [f64; 2]| xf.to_screen(view_to_sheet(v.position_mm, v.scale, p));
    paint_dimension(painter, &d, &to_screen, egui::Stroke::new(1.0_f32, color), (3.5 * xf.px_per_mm).clamp(8.0, 40.0));
}

fn paint_arrow(painter: &egui::Painter, tip: egui::Pos2, from: egui::Pos2, font_px: f32, color: egui::Color32) {
    let dir = (tip - from).normalized();
    if !dir.x.is_finite() {
        return;
    }
    let n = egui::vec2(-dir.y, dir.x);
    let len = (font_px * 0.6).clamp(4.0, 14.0);
    let back = tip - dir * len;
    painter.add(egui::Shape::convex_polygon(vec![tip, back + n * len * 0.3, back - n * len * 0.3], color, egui::Stroke::NONE));
}

fn paint_sheet(painter: egui::Painter, xf: &SheetTransform, snapshot: &DocumentSnapshot, st: &mut DrawingTabState) {
    let Some(drawing) = &snapshot.drawing else {
        return;
    };
    st.ink.keep(|id| drawing.views.iter().any(|v| v.id == id));
    let [w, h] = drawing.sheet.dimensions_mm();
    let ink = egui::Color32::from_gray(20);
    let paper = egui::Rect::from_two_pos(xf.to_screen([0.0, 0.0]), xf.to_screen([w, h]));
    painter.rect_filled(paper.translate(egui::vec2(3.0, 3.0)), 0.0, egui::Color32::from_black_alpha(90));
    painter.rect_filled(paper, 0.0, egui::Color32::WHITE);
    // Border frame 10 mm inside the paper edge.
    let border = egui::Rect::from_two_pos(xf.to_screen([10.0, 10.0]), xf.to_screen([w - 10.0, h - 10.0]));
    painter.rect_stroke(border, 0.0, egui::Stroke::new(1.5_f32, ink), egui::StrokeKind::Middle);

    let font_px = (3.5 * xf.px_per_mm).clamp(8.0, 40.0);
    let visible_stroke = egui::Stroke::new(1.4_f32, ink);
    let hidden_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_gray(110));
    let dim_color = egui::Color32::from_rgb(25, 70, 170);
    let dim_stroke = egui::Stroke::new(1.0_f32, dim_color);

    for (i, view) in drawing.views.iter().enumerate() {
        let mut view = view.clone();
        if let Some((id, off)) = st.drag
            && id == view.id
        {
            view.position_mm = [view.position_mm[0] + off[0], view.position_mm[1] + off[1]];
        }
        let geom = geometry_of(snapshot, i, &view);
        let to_screen = |p: [f64; 2]| xf.to_screen(view_to_sheet(view.position_mm, view.scale, p));
        let mut bounds = None;
        if let Some(g) = geom {
            let ppp = painter.ctx().pixels_per_point();
            let (shape, b) = st.ink.view(snapshot.epoch, g, to_screen([0.0; 2]), xf.px_per_mm * view.scale as f32, ppp, (visible_stroke, hidden_stroke));
            painter.add(shape);
            if st.ink.unsettled() {
                painter.ctx().request_repaint();
            }
            bounds = b.map(|(a, b)| (view_to_sheet(view.position_mm, view.scale, a), view_to_sheet(view.position_mm, view.scale, b)));
            for d in &g.dimensions {
                paint_dimension(&painter, d, &to_screen, dim_stroke, font_px);
            }
        }
        let (min, max) = bounds.unwrap_or((view.position_mm, view.position_mm));
        if st.selected_view == Some(view.id) {
            let r = egui::Rect::from_two_pos(xf.to_screen([min[0] - 3.0, min[1] - 3.0]), xf.to_screen([max[0] + 3.0, max[1] + 3.0]));
            painter.rect_stroke(r, 2.0, egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(52, 152, 219)), egui::StrokeKind::Middle);
        }
        let name_pos = xf.to_screen([0.5 * (min[0] + max[0]), min[1] - 5.0]);
        painter.text(
            name_pos,
            egui::Align2::CENTER_TOP,
            format!("{}  {}", view.name, scale_label(view.scale)),
            egui::FontId::proportional(font_px * 0.9),
            ink,
        );
        if let Some(err) = geom.and_then(|g| g.error.as_ref()) {
            painter.text(
                xf.to_screen(view.position_mm),
                egui::Align2::CENTER_CENTER,
                format!("{}: {err}", view.name),
                egui::FontId::proportional(font_px),
                egui::Color32::from_rgb(200, 40, 40),
            );
        }
    }
}

fn paint_dimension(
    painter: &egui::Painter,
    d: &DrawingDimension,
    to_screen: &dyn Fn([f64; 2]) -> egui::Pos2,
    stroke: egui::Stroke,
    font_px: f32,
) {
    let arrow = |tip: egui::Pos2, from: egui::Pos2| paint_arrow(painter, tip, from, font_px, stroke.color);
    match d.kind {
        DrawingDimensionKind::Linear => {
            let u = d.direction;
            let n = [-u[1], u[0]];
            let off = (d.label_pos[0] - d.a[0]) * n[0] + (d.label_pos[1] - d.a[1]) * n[1];
            let off_b = (d.label_pos[0] - d.b[0]) * n[0] + (d.label_pos[1] - d.b[1]) * n[1];
            let a2 = [d.a[0] + n[0] * off, d.a[1] + n[1] * off];
            let b2 = [d.b[0] + n[0] * off_b, d.b[1] + n[1] * off_b];
            let (sa, sb, sa2, sb2) = (to_screen(d.a), to_screen(d.b), to_screen(a2), to_screen(b2));
            painter.line_segment([sa, sa2], stroke);
            painter.line_segment([sb, sb2], stroke);
            painter.line_segment([sa2, sb2], stroke);
            arrow(sa2, sb2);
            arrow(sb2, sa2);
        }
        DrawingDimensionKind::Diameter => {
            let (sa, sb) = (to_screen(d.a), to_screen(d.b));
            painter.line_segment([sa, sb], stroke);
            arrow(sa, sb);
            arrow(sb, sa);
        }
        DrawingDimensionKind::Radius => {
            let (sc, sp) = (to_screen(d.a), to_screen(d.b));
            painter.line_segment([sc, sp], stroke);
            arrow(sp, sc);
        }
        DrawingDimensionKind::Angle => {
            let l = to_screen(d.label_pos);
            painter.line_segment([to_screen(d.a), l], egui::Stroke::new(0.6_f32, stroke.color));
            painter.line_segment([to_screen(d.b), l], egui::Stroke::new(0.6_f32, stroke.color));
        }
    }
    painter.text(
        to_screen(d.label_pos),
        egui::Align2::CENTER_BOTTOM,
        dimension_label(d),
        egui::FontId::proportional(font_px),
        stroke.color,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::LauncherState;
    use crate::profiler_window::ProfilerTelemetry;
    use crate::test_ui::UiHarness;
    use crate::ui_panels::draw_ui;
    use inventia_protocol::{CatalogPartEntry, DrawingDef, PartBody, StudioTabSummary};
    use inventia_render::OrbitCamera;

    fn part(tab_id: u64, tab_name: &str, part_id: u32, name: &str) -> CatalogPartEntry {
        CatalogPartEntry {
            tab_id,
            tab_name: tab_name.into(),
            part: PartBody {
                part_id,
                name: name.into(),
                color_rgba: [0.7, 0.7, 0.7, 1.0],
                visible: true,
                mesh: Default::default(),
                material: None,
                mass_props: Default::default(),
                transparent: false,
                mate_references: Vec::new(),
                info: Default::default(),
            },
            instance_id: None,
        }
    }

    /// A document whose active tab is "Drawing 1" with one front view of "Bracket" showing a
    /// 20 x 10 rectangle (one hidden line) and a `20 ±0.1` sketch dimension.
    fn drawing_state() -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let s = &mut ui.snapshot;
        s.tabs = vec![
            StudioTabSummary { id: 1, name: "Part Studio 1".into(), kind: StudioTabKind::PartStudio },
            StudioTabSummary { id: 2, name: "Assembly 1".into(), kind: StudioTabKind::Assembly },
            StudioTabSummary { id: 3, name: "Drawing 1".into(), kind: StudioTabKind::Drawing },
        ];
        s.active_tab_id = 3;
        s.part_catalog = vec![part(1, "Part Studio 1", 7, "Bracket")];
        let view = DrawingView {
            id: 11,
            name: "Bracket - Front".into(),
            source: DrawingViewSource::Part { tab_id: 1, part_id: 7 },
            direction: DrawingViewDirection::Front,
            scale: 2.0,
            position_mm: [100.0, 80.0],
        };
        s.drawing = Some(DrawingDef { sheet: DrawingSheet::default(), views: vec![view], annotations: Vec::new() });
        let line = |a: [f64; 2], b: [f64; 2]| DrawingCurve::Line { a, b };
        s.drawing_views = vec![DrawingViewGeometry {
            view_id: 11,
            visible: vec![
                line([0.0, 0.0], [20.0, 0.0]),
                line([20.0, 0.0], [20.0, 10.0]),
                line([20.0, 10.0], [0.0, 10.0]),
                line([0.0, 10.0], [0.0, 0.0]),
            ],
            hidden: vec![line([5.0, 0.0], [5.0, 10.0])],
            dimensions: vec![DrawingDimension {
                sketch_id: 4,
                dimension_id: 1,
                kind: DrawingDimensionKind::Linear,
                a: [0.0, 0.0],
                b: [20.0, 0.0],
                direction: [1.0, 0.0],
                label_pos: [10.0, -6.0],
                value: 20.0,
                text: "20".into(),
                tolerance: Some("±0.1".into()),
            }],
            snaps: snaps(),
            error: None,
        }];
        ui
    }

    /// The bottom edge (its two ends and midpoint) and a Ø4 hole at (10, 5).
    fn snaps() -> Vec<DrawingSnap> {
        let snap = |edge_id, kind, end, pos| DrawingSnap { instance_id: None, edge_id, kind, end, pos, circle: None, ends: None };
        vec![
            snap(1, MateAnchorKind::EdgeEndpoint, 0, [0.0, 0.0]),
            snap(1, MateAnchorKind::EdgeEndpoint, 1, [20.0, 0.0]),
            DrawingSnap { ends: Some([[0.0, 0.0], [20.0, 0.0]]), ..snap(1, MateAnchorKind::EdgeMidpoint, 0, [10.0, 0.0]) },
            DrawingSnap { circle: Some((2.0, true)), ..snap(2, MateAnchorKind::CircularEdgeCenter, 0, [10.0, 5.0]) },
        ]
    }

    /// Draws the sheet alone in the harness window.
    struct Sheet {
        ui: ClientUiState,
        rpc: RpcClientHandle,
        h: UiHarness,
    }

    impl Sheet {
        fn new() -> Self {
            let mut ui = drawing_state();
            ui.snapshot.drawing_views[0].visible.push(DrawingCurve::Circle { center: [10.0, 5.0], radius: 2.0 });
            let mut s = Self { ui, rpc: RpcClientHandle::detached_for_test(), h: UiHarness::new() };
            s.frame(Vec::new());
            s
        }

        fn frame(&mut self, events: Vec<egui::Event>) {
            let (ui, rpc) = (&mut self.ui, &self.rpc);
            self.h.frame(events, |ctx| draw_sheet(ctx, ui, rpc));
        }

        fn xf(&self) -> SheetTransform {
            let rect = egui::Frame::central_panel(&self.h.ctx().style()).total_margin();
            let rect = self.h.ctx().screen_rect() - rect;
            SheetTransform::fit(rect, [420.0, 297.0], self.ui.drawing_tab.zoom, self.ui.drawing_tab.pan)
        }

        /// Screen position of a point of the view (position [100, 80], scale 2).
        fn at(&self, p: [f64; 2]) -> egui::Pos2 {
            self.xf().to_screen(view_to_sheet([100.0, 80.0], 2.0, p))
        }

        fn click(&mut self, p: [f64; 2]) {
            let pos = self.at(p);
            let (ui, rpc) = (&mut self.ui, &self.rpc);
            self.h.click_at(pos, |ctx| draw_sheet(ctx, ui, rpc));
        }

        fn key(&mut self, key: egui::Key, modifiers: egui::Modifiers) {
            self.frame(vec![egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }]);
        }

        fn annotation(&self) -> DrawingAnnotationKind {
            let reqs = sent(&self.rpc);
            let mut kinds = reqs.into_iter().filter_map(|r| match r {
                ClientRequest::UpsertDrawingAnnotation { annotation } => Some(annotation.kind),
                _ => None,
            });
            let kind = kinds.next().expect("an annotation was sent");
            assert!(kinds.next().is_none(), "only one");
            kind
        }
    }

    #[test]
    fn ctrl_z_and_ctrl_y_undo_and_redo_in_a_drawing() {
        let mut s = Sheet::new();
        sent(&s.rpc);
        s.key(egui::Key::Z, egui::Modifiers::COMMAND);
        assert!(matches!(sent(&s.rpc).as_slice(), [ClientRequest::Undo]));
        s.key(egui::Key::Z, egui::Modifiers::COMMAND | egui::Modifiers::SHIFT);
        assert!(matches!(sent(&s.rpc).as_slice(), [ClientRequest::Redo]));
        s.key(egui::Key::Y, egui::Modifiers::COMMAND);
        assert!(matches!(sent(&s.rpc).as_slice(), [ClientRequest::Redo]));
    }

    #[test]
    fn the_wheel_zooms_at_the_pointer() {
        let mut s = Sheet::new();
        let p = s.at([20.0, 10.0]);
        let before = s.xf().to_sheet(p);
        s.frame(vec![egui::Event::PointerMoved(p)]);
        let wheel = egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, 200.0), modifiers: Default::default() };
        s.frame(vec![wheel]);
        (0..20).for_each(|_| s.frame(Vec::new()));
        assert!(s.ui.drawing_tab.zoom > 1.1, "zoomed in: {}", s.ui.drawing_tab.zoom);
        let after = s.xf().to_sheet(p);
        assert!((before[0] - after[0]).abs() < 0.05 && (before[1] - after[1]).abs() < 0.05, "{before:?} {after:?}");
    }

    #[test]
    fn annotation_tools_place_marks_lines_dimensions_and_labels() {
        let mut s = Sheet::new();
        // Zoomed in, so that the test view's points are further apart than the pick radius.
        s.ui.drawing_tab.zoom = 4.0;
        let c = s.h.ctx().screen_rect().center();
        s.ui.drawing_tab.pan = c - s.at([10.0, 5.0]);
        sent(&s.rpc);

        // A circle by its rim.
        s.ui.drawing_tab.tool = DrawingTool::CenterMark;
        s.click([12.0, 5.0]);
        let DrawingAnnotationKind::CenterMark { view_id: 11, at } = s.annotation() else { panic!() };
        assert_eq!((at.anchor.kind, at.anchor.edge_id), (MateAnchorKind::CircularEdgeCenter, 2));

        s.ui.drawing_tab.tool = DrawingTool::Centerline;
        s.click([10.0, 5.0]);
        s.click([10.0, 0.0]);
        let DrawingAnnotationKind::Centerline { a, b, .. } = s.annotation() else { panic!() };
        assert_eq!((a.anchor.edge_id, b.anchor.kind), (2, MateAnchorKind::EdgeMidpoint));

        // An edge (away from its points), then the value below it.
        s.ui.drawing_tab.tool = DrawingTool::Dimension;
        s.click([5.0, 0.0]);
        s.click([10.0, -4.0]);
        let DrawingAnnotationKind::LinearDimension { a, b, measure, label_pos, .. } = s.annotation() else { panic!() };
        assert_eq!((a.anchor.param[0], b.anchor.param[0], measure), (0.0, 1.0, DrawingMeasure::Horizontal));
        assert!((label_pos[1] + 4.0).abs() < 0.05, "{label_pos:?}");

        // Two points, the value beside them: their height.
        s.click([0.0, 0.0]);
        s.click([10.0, 5.0]);
        s.click([-4.0, 2.5]);
        let DrawingAnnotationKind::LinearDimension { measure, .. } = s.annotation() else { panic!() };
        assert_eq!(measure, DrawingMeasure::Vertical);

        s.click([10.0, 7.0]);
        s.click([15.0, 8.0]);
        assert!(matches!(s.annotation(), DrawingAnnotationKind::RadialDimension { diameter: true, .. }));

        // Esc first drops the pick, then the tool.
        s.click([0.0, 0.0]);
        assert_eq!(s.ui.drawing_tab.picks.len(), 1);
        s.key(egui::Key::Escape, Default::default());
        assert!(s.ui.drawing_tab.picks.is_empty() && s.ui.drawing_tab.tool == DrawingTool::Dimension);
        s.key(egui::Key::Escape, Default::default());
        assert_eq!(s.ui.drawing_tab.tool, DrawingTool::Select);

        // A label on a point asks for its text first.
        s.ui.drawing_tab.tool = DrawingTool::Label;
        s.click([20.0, 0.0]);
        assert!(!sent(&s.rpc).iter().any(|r| matches!(r, ClientRequest::UpsertDrawingAnnotation { .. })));
        s.frame(Vec::new());
        s.frame(vec![egui::Event::Text("Break edge".into())]);
        s.frame(Vec::new());
        let (ui, rpc) = (&mut s.ui, &s.rpc);
        s.h.click_exact_text("OK", |ctx| draw_sheet(ctx, ui, rpc));
        let DrawingAnnotationKind::Label { text, leader, .. } = s.annotation() else { panic!() };
        assert_eq!(text, "Break edge");
        assert!(leader.is_some());
    }

    #[test]
    fn a_dimension_can_be_selected_moved_and_deleted() {
        let mut s = Sheet::new();
        let snaps = snaps();
        let annotation = DrawingAnnotation {
            id: 30,
            kind: DrawingAnnotationKind::LinearDimension {
                view_id: 11,
                a: snaps[0].anchor(),
                b: snaps[1].anchor(),
                measure: DrawingMeasure::Horizontal,
                label_pos: [10.0, 30.0],
            },
        };
        s.ui.snapshot.drawing.as_mut().unwrap().annotations.push(annotation);
        s.ui.snapshot.drawing_annotations = vec![DrawingAnnotationGeometry {
            id: 30,
            view_id: Some(11),
            text: Some(([120.0, 140.0], "20".into())),
            ..Default::default()
        }];
        sent(&s.rpc);
        let from = s.at([10.0, 30.5]);
        let to = from + egui::vec2(0.0, -20.0 * s.xf().px_per_mm);
        let button = |pos, pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        s.frame(vec![egui::Event::PointerMoved(from)]);
        s.frame(vec![button(from, true)]);
        s.frame(vec![egui::Event::PointerMoved(from + (to - from) * 0.5)]);
        s.frame(vec![egui::Event::PointerMoved(to)]);
        s.frame(vec![button(to, false)]);
        let DrawingAnnotationKind::LinearDimension { label_pos, .. } = s.annotation() else { panic!() };
        assert!((label_pos[0] - 10.0).abs() < 0.05 && (label_pos[1] - 40.0).abs() < 0.05, "20 sheet mm = 10 view mm: {label_pos:?}");
        assert_eq!(s.ui.drawing_tab.selected_annotation, Some(30));
        s.key(egui::Key::Delete, Default::default());
        assert!(matches!(sent(&s.rpc).as_slice(), [ClientRequest::DeleteDrawingAnnotation { annotation_id: 30 }]));
    }

    #[test]
    fn only_the_left_button_moves_a_view() {
        let mut s = Sheet::new();
        sent(&s.rpc);
        let at = s.ui.snapshot.drawing.as_ref().unwrap().views[0].position_mm;
        let mut drag = |button, by: egui::Vec2| {
            let from = s.at([1.0, 1.0]);
            let press = |pos, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
            s.frame(vec![egui::Event::PointerMoved(from)]);
            s.frame(vec![press(from, true)]);
            s.frame(vec![egui::Event::PointerMoved(from + by * 0.5)]);
            s.frame(vec![egui::Event::PointerMoved(from + by)]);
            s.frame(vec![press(from + by, false)]);
            (sent(&s.rpc).len(), s.ui.drawing_tab.pan)
        };
        assert_eq!(drag(egui::PointerButton::Secondary, egui::vec2(40.0, 20.0)), (0, egui::vec2(40.0, 20.0)), "the sheet moves");
        assert_eq!(drag(egui::PointerButton::Primary, egui::vec2(30.0, 0.0)), (1, egui::vec2(40.0, 20.0)), "the view moves");
        assert!(s.ui.snapshot.drawing.as_ref().unwrap().views[0].position_mm[0] > at[0]);
    }

    struct Env {
        cam: OrbitCamera,
        launcher: LauncherState,
        telemetry: ProfilerTelemetry,
        rpc: RpcClientHandle,
    }

    fn env() -> Env {
        let mut launcher = LauncherState::load();
        launcher.in_launcher = false;
        Env { cam: OrbitCamera::default(), launcher, telemetry: ProfilerTelemetry::new(), rpc: RpcClientHandle::detached_for_test() }
    }

    fn sent(rpc: &RpcClientHandle) -> Vec<ClientRequest> {
        rpc.take_queued().0
    }

    #[test]
    fn opening_a_drawing_tab_shows_the_sheet_with_views_and_toleranced_dimensions() {
        let mut ui = drawing_state();
        let mut e = env();
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry));
        assert!(h.has_text("Bracket - Front  2:1"), "the view is drawn on the sheet with its name and scale");
        assert!(h.has_text("20 ±0.1"), "the sketch dimension shows its tolerance");
        assert!(h.has_text("Add view") && h.has_text("Export DXF...") && h.has_text("Export PDF..."));
        // The Part Studio UI is gone: no feature toolbar, no feature tree, no view cube buttons.
        assert!(h.find_exact("Extrude").is_none() && h.find_exact("Sketch").is_none(), "no modelling tools in a drawing");
        assert!(!h.has_text("Features ("), "no feature tree in a drawing");
        // Control: the same document on a Part Studio tab shows both.
        ui.snapshot.drawing = None;
        ui.snapshot.active_tab_id = 1;
        h.settle(|ctx| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry));
        assert!(h.find_exact("Extrude").is_some() && h.has_text("Features ("));
        assert!(!h.has_text("Export DXF..."));
    }

    #[test]
    fn view_geometry_lands_on_the_sheet_at_position_plus_scaled_point() {
        assert_eq!(view_to_sheet([100.0, 80.0], 2.0, [20.0, 10.0]), [140.0, 100.0]);
        let ui = drawing_state();
        let d = ui.snapshot.drawing.as_ref().unwrap();
        let (min, max) = view_bounds(&d.views[0], ui.snapshot.drawing_views.first()).unwrap();
        assert_eq!((min, max), ([100.0, 80.0], [140.0, 100.0]));
        let xf = SheetTransform::fit(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(452.0, 329.0)), [420.0, 297.0], 1.0, egui::Vec2::ZERO);
        assert!((xf.px_per_mm - 1.0).abs() < 1e-4);
        let p = xf.to_screen([0.0, 0.0]);
        assert!((p.x - 16.0).abs() < 1e-3 && (p.y - 313.0).abs() < 1e-3, "lower-left corner at the bottom: {p:?}");
        let back = xf.to_sheet(xf.to_screen([12.5, 40.0]));
        assert!((back[0] - 12.5).abs() < 1e-3 && (back[1] - 40.0).abs() < 1e-3);
    }

    #[test]
    fn add_view_places_front_top_right_and_iso_views_of_the_chosen_part() {
        let mut ui = drawing_state();
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        h.click_exact_text("Add view", &mut draw);
        drop(draw);
        let views: Vec<DrawingView> = sent(&e.rpc)
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::UpsertDrawingView { view } => Some(view),
                _ => None,
            })
            .collect();
        assert_eq!(views.len(), 4, "one view per standard direction");
        let dirs: Vec<_> = views.iter().map(|v| v.direction).collect();
        assert_eq!(dirs, DIRECTIONS.to_vec());
        for v in &views {
            assert_eq!(v.id, 0, "new views");
            assert_eq!(v.source, DrawingViewSource::Part { tab_id: 1, part_id: 7 });
            assert!(v.name.starts_with("Bracket - "), "{}", v.name);
            assert!(v.is_valid());
            let [w, hh] = DrawingSheet::default().dimensions_mm();
            assert!(v.position_mm[0] > 0.0 && v.position_mm[0] < w && v.position_mm[1] > 0.0 && v.position_mm[1] < hh);
        }
        let front = views[0].position_mm;
        assert!(views[1].position_mm[1] > front[1] && views[1].position_mm[0] == front[0], "top above front");
        assert!(views[2].position_mm[0] > front[0] && views[2].position_mm[1] == front[1], "right beside front");
    }

    #[test]
    fn view_sources_list_part_studio_parts_and_assemblies() {
        let ui = drawing_state();
        let sources = view_sources(&ui.snapshot);
        assert_eq!(
            sources,
            vec![
                (DrawingViewSource::Part { tab_id: 1, part_id: 7 }, "Part Studio 1 / Bracket".to_string()),
                (DrawingViewSource::Assembly { tab_id: 2 }, "Assembly 1 (assembly)".to_string()),
            ]
        );
    }

    #[test]
    fn export_dxf_and_pdf_send_export_drawing() {
        let mut ui = drawing_state();
        ui.drawing_tab.pick_export_path = |name, format| {
            Some(format!("C:/out/{name}.{}", if format == DrawingExportFormat::Dxf { "dxf" } else { "pdf" }))
        };
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        h.click_exact_text("Export DXF...", &mut draw);
        h.click_exact_text("Export PDF...", &mut draw);
        drop(draw);
        let exports: Vec<_> = sent(&e.rpc)
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::ExportDrawing { path, format } => Some((path, format)),
                _ => None,
            })
            .collect();
        assert_eq!(
            exports,
            vec![
                ("C:/out/Drawing 1.dxf".to_string(), DrawingExportFormat::Dxf),
                ("C:/out/Drawing 1.pdf".to_string(), DrawingExportFormat::Pdf),
            ]
        );
    }

    #[test]
    fn deleting_a_view_from_the_list_sends_delete_drawing_view() {
        let mut ui = drawing_state();
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        h.click_exact_text("[x]", &mut draw);
        drop(draw);
        assert!(sent(&e.rpc).iter().any(|r| matches!(r, ClientRequest::DeleteDrawingView { view_id: 11 })));
    }

    #[test]
    fn read_only_drawing_sends_no_edits_but_still_exports() {
        let mut ui = drawing_state();
        ui.snapshot.read_only = true;
        ui.drawing_tab.pick_export_path = |_, _| Some("C:/out/d.pdf".into());
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        e.rpc.take_diverted();
        h.click_exact_text("Add view", &mut draw);
        h.click_exact_text("[x]", &mut draw);
        h.click_exact_text("Export PDF...", &mut draw);
        drop(draw);
        let reqs = sent(&e.rpc);
        let diverted = e.rpc.take_diverted();
        let is_edit = |r: &ClientRequest| {
            matches!(r, ClientRequest::UpsertDrawingView { .. } | ClientRequest::DeleteDrawingView { .. } | ClientRequest::SetDrawingSheet { .. })
        };
        assert!(!reqs.iter().chain(&diverted).any(is_edit), "disabled editing controls send nothing: {reqs:?} {diverted:?}");
        assert!(reqs.iter().any(|r| matches!(r, ClientRequest::ExportDrawing { .. })), "export is not an edit");
    }

    #[test]
    fn dimension_label_appends_the_tolerance() {
        let ui = drawing_state();
        let mut d = ui.snapshot.drawing_views[0].dimensions[0].clone();
        assert_eq!(dimension_label(&d), "20 ±0.1");
        d.tolerance = None;
        assert_eq!(dimension_label(&d), "20");
        assert_eq!(scale_label(0.5), "1:2");
        assert_eq!(scale_label(1.0), "1:1");
        assert_eq!(scale_label(5.0), "5:1");
    }
}
