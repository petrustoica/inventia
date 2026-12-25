#![forbid(unsafe_code)]
//! Drawing tabs: the tab kind and the drawing data model, a sheet plus projected views
//! of Part Studio parts or whole assemblies. Data only: the hidden-line projection is
//! inventia-kernel's job, view evaluation the node's, the sheet editor the client's.
//!
//! Sheet coordinates are mm on the paper, origin at the lower-left corner, `+x` right, `+y`
//! up. A view is placed by the sheet position of its projected model origin and drawn at
//! `scale` (paper mm per model mm, `0.5` = 1:2).

use serde::{Deserialize, Serialize};

use inventia_math::assembly_solver::{MateAnchor, MateAnchorKind};

use crate::features::PartId;
use crate::scene::StudioTabId;

/// What a document tab is. Every tab has exactly one kind; only Drawing tabs carry a
/// [`DrawingDef`], only Simulation tabs a `SimulationDef`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StudioTabKind {
    #[default]
    PartStudio,
    Assembly,
    Drawing,
    /// A static FEA study of a Part Studio or Assembly tab (see `crate::simulation`).
    Simulation,
}

impl StudioTabKind {
    pub fn is_part_studio(self) -> bool {
        self == Self::PartStudio
    }
    pub fn is_assembly(self) -> bool {
        self == Self::Assembly
    }
    pub fn is_drawing(self) -> bool {
        self == Self::Drawing
    }
    pub fn is_simulation(self) -> bool {
        self == Self::Simulation
    }
}

/// Paper size. ISO A sizes are given portrait (`width < height`) and turned by
/// [`DrawingSheet::orientation`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum SheetSize {
    A4,
    A3,
    A2,
    A1,
    A0,
    /// Any paper, mm, used as given (orientation is ignored).
    Custom { width_mm: f64, height_mm: f64 },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SheetOrientation {
    #[default]
    Landscape,
    Portrait,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrawingSheet {
    pub size: SheetSize,
    pub orientation: SheetOrientation,
}

impl Default for DrawingSheet {
    /// A3 landscape.
    fn default() -> Self {
        Self { size: SheetSize::A3, orientation: SheetOrientation::Landscape }
    }
}

impl DrawingSheet {
    /// Paper `[width, height]` in mm after orientation.
    pub fn dimensions_mm(&self) -> [f64; 2] {
        let (short, long) = match self.size {
            SheetSize::A4 => (210.0, 297.0),
            SheetSize::A3 => (297.0, 420.0),
            SheetSize::A2 => (420.0, 594.0),
            SheetSize::A1 => (594.0, 841.0),
            SheetSize::A0 => (841.0, 1189.0),
            SheetSize::Custom { width_mm, height_mm } => return [width_mm, height_mm],
        };
        match self.orientation {
            SheetOrientation::Landscape => [long, short],
            SheetOrientation::Portrait => [short, long],
        }
    }

    /// `true` when both paper dimensions are finite and positive.
    pub fn is_valid(&self) -> bool {
        self.dimensions_mm().iter().all(|d| d.is_finite() && *d > 0.0)
    }
}

/// What a view shows: one part of a Part Studio tab, or a whole Assembly tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DrawingViewSource {
    Part { tab_id: StudioTabId, part_id: PartId },
    Assembly { tab_id: StudioTabId },
}

impl DrawingViewSource {
    pub fn tab_id(&self) -> StudioTabId {
        match *self {
            Self::Part { tab_id, .. } | Self::Assembly { tab_id } => tab_id,
        }
    }
}

/// Standard view directions (third-angle naming, world `+Z` up).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DrawingViewDirection {
    /// Looking along `+Y` (from the front, `-Y` side).
    #[default]
    Front,
    /// Looking down `-Z`.
    Top,
    /// Looking along `-X` (from the right, `+X` side).
    Right,
    /// Isometric from front-right-top (`(1, -1, 1)`).
    Iso,
}

impl DrawingViewDirection {
    /// `(toward_viewer, up)` unit vectors in world space: the projection looks along
    /// `-toward_viewer`, and `up` is the sheet's `+y`.
    pub fn view_axes(self) -> ([f64; 3], [f64; 3]) {
        match self {
            Self::Front => ([0.0, -1.0, 0.0], [0.0, 0.0, 1.0]),
            Self::Top => ([0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
            Self::Right => ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
            Self::Iso => {
                let s = 1.0 / 3f64.sqrt();
                // World +Z projected perpendicular to the view direction, normalized.
                let k = 1.0 / 6f64.sqrt();
                ([s, -s, s], [-k, k, 2.0 * k])
            }
        }
    }
}

/// One projected view on the sheet.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrawingView {
    /// Document-unique id (0 in an upsert = allocate).
    pub id: u64,
    pub name: String,
    pub source: DrawingViewSource,
    pub direction: DrawingViewDirection,
    /// Paper mm per model mm (`> 0`).
    pub scale: f64,
    /// Sheet position (mm) of the projected model origin.
    pub position_mm: [f64; 2],
}

impl DrawingView {
    /// `true` when the scale is finite and positive and the position finite.
    pub fn is_valid(&self) -> bool {
        self.scale.is_finite() && self.scale > 0.0 && self.position_mm.iter().all(|p| p.is_finite())
    }
}

/// The content of a Drawing tab.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DrawingDef {
    pub sheet: DrawingSheet,
    /// In creation order.
    pub views: Vec<DrawingView>,
    /// Centre marks, centrelines, dimensions and labels, in creation order.
    pub annotations: Vec<DrawingAnnotation>,
}

/// A model point an annotation is attached to: a point of an edge of the viewed part, or of
/// the part of `instance_id` in an assembly view. It follows the model like a mate reference.
///
/// A client that picked a [`DrawingSnap`] fills in the anchor's `kind`, `edge_id` and
/// `param[0]` only; the node completes the rest when the annotation is stored.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrawingAnchor {
    pub instance_id: Option<u64>,
    pub anchor: MateAnchor,
}

/// How a linear drawing dimension measures, in the view plane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrawingMeasure {
    #[default]
    Aligned,
    Horizontal,
    Vertical,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DrawingAnnotationKind {
    /// Crossed centre lines through a circular edge.
    CenterMark { view_id: u64, at: DrawingAnchor },
    /// A centre line through two points.
    Centerline { view_id: u64, a: DrawingAnchor, b: DrawingAnchor },
    /// The distance between two points as projected in the view. `label_pos`: view mm.
    LinearDimension { view_id: u64, a: DrawingAnchor, b: DrawingAnchor, measure: DrawingMeasure, label_pos: [f64; 2] },
    /// The size of a circular edge that faces the view. `label_pos`: view mm.
    RadialDimension { view_id: u64, at: DrawingAnchor, diameter: bool, label_pos: [f64; 2] },
    /// Free text at a sheet position (mm); with `leader`, an arrow from the text to a model
    /// point, and `position_mm` counts from that point so the text moves with the view.
    Label { text: String, position_mm: [f64; 2], leader: Option<(u64, DrawingAnchor)> },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrawingAnnotation {
    /// Document-unique id (0 in an upsert = allocate).
    pub id: u64,
    pub kind: DrawingAnnotationKind,
}

/// Longest label text accepted.
pub const MAX_LABEL_CHARS: usize = 4000;
/// Height of the letters on a sheet, and from one line to the next.
pub const TEXT_HEIGHT_MM: f64 = 3.5;
pub const LINE_PITCH_MM: f64 = 5.5;

/// About how wide a line of text is.
pub fn text_width_mm(line: &str) -> f64 {
    line.chars().count() as f64 * 0.55 * TEXT_HEIGHT_MM
}

/// `text` with line breaks between words, so that no line is much wider than `width_mm`.
pub fn wrap_text(text: &str, width_mm: f64) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for (i, line) in text.trim().lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let mut now = String::new();
        for word in line.split_whitespace() {
            if !now.is_empty() && text_width_mm(&now) + text_width_mm(word) + text_width_mm(" ") > width_mm {
                out.push_str(&now);
                out.push('\n');
                now.clear();
            }
            if !now.is_empty() {
                now.push(' ');
            }
            now.push_str(word);
        }
        out.push_str(&now);
    }
    out
}

impl DrawingAnnotation {
    /// The view the annotation belongs to (`None`: a label on the sheet).
    pub fn view_id(&self) -> Option<u64> {
        match &self.kind {
            DrawingAnnotationKind::CenterMark { view_id, .. }
            | DrawingAnnotationKind::Centerline { view_id, .. }
            | DrawingAnnotationKind::LinearDimension { view_id, .. }
            | DrawingAnnotationKind::RadialDimension { view_id, .. } => Some(*view_id),
            DrawingAnnotationKind::Label { leader, .. } => leader.as_ref().map(|l| l.0),
        }
    }

    pub fn anchors_mut(&mut self) -> Vec<&mut DrawingAnchor> {
        match &mut self.kind {
            DrawingAnnotationKind::CenterMark { at, .. } | DrawingAnnotationKind::RadialDimension { at, .. } => vec![at],
            DrawingAnnotationKind::Centerline { a, b, .. } | DrawingAnnotationKind::LinearDimension { a, b, .. } => vec![a, b],
            DrawingAnnotationKind::Label { leader, .. } => leader.iter_mut().map(|l| &mut l.1).collect(),
        }
    }

    /// What is wrong with the annotation's own values, if anything.
    pub fn problem(&self) -> Option<&'static str> {
        let finite = |p: &[f64; 2]| p.iter().all(|v| v.is_finite() && v.abs() < 1e7);
        match &self.kind {
            DrawingAnnotationKind::LinearDimension { label_pos, .. } | DrawingAnnotationKind::RadialDimension { label_pos, .. } => {
                (!finite(label_pos)).then_some("the label position is not a number")
            }
            DrawingAnnotationKind::Label { text, position_mm, .. } => {
                if text.trim().is_empty() {
                    Some("the label has no text")
                } else if text.chars().count() > MAX_LABEL_CHARS {
                    Some("the label text is too long")
                } else {
                    (!finite(position_mm)).then_some("the label position is not a number")
                }
            }
            _ => None,
        }
    }
}

/// A point of a view that annotations can attach to (view mm).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrawingSnap {
    pub instance_id: Option<u64>,
    pub edge_id: u32,
    /// `CircularEdgeCenter`, `EdgeEndpoint` or `EdgeMidpoint`.
    pub kind: MateAnchorKind,
    /// `EdgeEndpoint`: 0 = start, 1 = end.
    pub end: u8,
    pub pos: [f64; 2],
    /// Circular edge facing the view: its radius (mm), and whether it is a full circle.
    pub circle: Option<(f64, bool)>,
    /// `EdgeMidpoint` of a straight edge: its projected ends.
    pub ends: Option<[[f64; 2]; 2]>,
}

impl DrawingSnap {
    /// The anchor to send for this point (completed by the node).
    pub fn anchor(&self) -> DrawingAnchor {
        self.anchor_of(self.kind, self.end)
    }

    /// Another point of the same edge.
    pub fn anchor_of(&self, kind: MateAnchorKind, end: u8) -> DrawingAnchor {
        DrawingAnchor {
            instance_id: self.instance_id,
            anchor: MateAnchor { kind, edge_id: self.edge_id, param: [f64::from(end), 0.0], ..Default::default() },
        }
    }
}

/// An evaluated annotation, ready to draw: everything in sheet mm (runtime, never saved). The
/// sheet editor and the DXF / PDF export draw the same one.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DrawingAnnotationGeometry {
    pub id: u64,
    pub view_id: Option<u64>,
    /// Solid thin lines.
    pub lines: Vec<[[f64; 2]; 2]>,
    /// Long-short dashed centre lines.
    pub center_lines: Vec<[[f64; 2]; 2]>,
    /// Arrow heads: tip and a point the arrow comes from.
    pub arrows: Vec<[[f64; 2]; 2]>,
    /// Text at the baseline of its first line; further lines go down by [`LINE_PITCH_MM`].
    pub text: Option<([f64; 2], String)>,
    /// The text starts at its position instead of being centred on it.
    pub left: bool,
    /// Why the annotation is not up to date (its edge is gone); it stays where it last was.
    pub error: Option<String>,
}

/// One projected curve of a view, in view mm (model scale 1): `x` = view up x toward-viewer,
/// `y` = view up, world origin at `(0, 0)`. Clients place it on the sheet with
/// [`DrawingView::scale`] and [`DrawingView::position_mm`] (`sheet = position + p * scale`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum DrawingCurve {
    Line { a: [f64; 2], b: [f64; 2] },
    Circle { center: [f64; 2], radius: f64 },
    /// Counter-clockwise from `start_rad` to `end_rad` (radians).
    Arc { center: [f64; 2], radius: f64, start_rad: f64, end_rad: f64 },
    Polyline(Vec<[f64; 2]>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrawingDimensionKind {
    /// Distance between `a` and `b` measured along `direction`.
    Linear,
    /// `a` / `b`: the two ends of a diameter.
    Diameter,
    /// `a` = center, `b` = a point on the circle.
    Radius,
    /// Angle between two sketch lines; `a` / `b` are points on them.
    Angle,
}

/// A driving sketch dimension shown in a view: only dimensions whose measured
/// direction lies in the view plane (radial / angular: whose sketch plane faces the view) and
/// that belong to the viewed part. Points are view mm like [`DrawingCurve`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrawingDimension {
    pub sketch_id: u64,
    /// `SketchConstraint::Dimension::id` within that sketch.
    pub dimension_id: u32,
    pub kind: DrawingDimensionKind,
    pub a: [f64; 2],
    pub b: [f64; 2],
    /// Linear: unit measuring direction in the view; otherwise zero.
    pub direction: [f64; 2],
    /// The sketch label position projected into the view.
    pub label_pos: [f64; 2],
    /// mm, or degrees for `Angle`.
    pub value: f64,
    /// Display text without tolerance (`"20"`, `"Ø10"`, `"R5"`, `"30°"`).
    pub text: String,
    /// The sketch dimension's tolerance text (`"±0.1"`, `"+0.2/-0"`, ...), shown after `text`.
    pub tolerance: Option<String>,
}

/// Evaluated content of one view of the active Drawing tab (runtime, never saved).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DrawingViewGeometry {
    pub view_id: u64,
    pub visible: Vec<DrawingCurve>,
    /// Hidden edges (drawn dashed).
    pub hidden: Vec<DrawingCurve>,
    pub dimensions: Vec<DrawingDimension>,
    /// Points annotations can attach to; points that coincide in the view are listed once.
    pub snaps: Vec<DrawingSnap>,
    /// Why the view could not be evaluated (missing source tab / part, projection failure).
    pub error: Option<String>,
}

/// File format of `ClientRequest::ExportDrawing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrawingExportFormat {
    Dxf,
    Pdf,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> DrawingDef {
        DrawingDef {
            sheet: DrawingSheet { size: SheetSize::A2, orientation: SheetOrientation::Portrait },
            views: vec![
                DrawingView {
                    id: 7,
                    name: "Front".into(),
                    source: DrawingViewSource::Part { tab_id: 1, part_id: 3 },
                    direction: DrawingViewDirection::Front,
                    scale: 0.5,
                    position_mm: [120.0, 200.5],
                },
                DrawingView {
                    id: 8,
                    name: "Iso".into(),
                    source: DrawingViewSource::Assembly { tab_id: 2 },
                    direction: DrawingViewDirection::Iso,
                    scale: 2.0,
                    position_mm: [300.0, 400.0],
                },
            ],
            annotations: vec![DrawingAnnotation {
                id: 9,
                kind: DrawingAnnotationKind::Label { text: "Note".into(), position_mm: [10.0, 20.0], leader: None },
            }],
        }
    }

    #[test]
    fn drawing_round_trips_through_bincode_and_json() {
        let d = sample();
        let bin = bincode::serialize(&d).expect("bincode");
        assert_eq!(bincode::deserialize::<DrawingDef>(&bin).expect("decode"), d);
        let json = serde_json::to_string(&d).expect("json");
        assert_eq!(serde_json::from_str::<DrawingDef>(&json).expect("parse"), d);
        let kind = bincode::serialize(&StudioTabKind::Drawing).expect("bincode kind");
        assert_eq!(bincode::deserialize::<StudioTabKind>(&kind).expect("decode kind"), StudioTabKind::Drawing);
    }

    #[test]
    fn sheet_sizes_follow_orientation() {
        assert_eq!(DrawingSheet::default().dimensions_mm(), [420.0, 297.0], "A3 landscape");
        assert_eq!(sample().sheet.dimensions_mm(), [420.0, 594.0], "A2 portrait");
        let custom = DrawingSheet { size: SheetSize::Custom { width_mm: 100.0, height_mm: 50.0 }, orientation: SheetOrientation::Portrait };
        assert_eq!(custom.dimensions_mm(), [100.0, 50.0]);
        assert!(custom.is_valid());
        let bad = DrawingSheet { size: SheetSize::Custom { width_mm: 0.0, height_mm: 50.0 }, ..custom };
        assert!(!bad.is_valid());
    }

    #[test]
    fn view_axes_are_orthonormal_and_z_up() {
        for d in [DrawingViewDirection::Front, DrawingViewDirection::Top, DrawingViewDirection::Right, DrawingViewDirection::Iso] {
            let (t, u) = d.view_axes();
            let dot = t[0] * u[0] + t[1] * u[1] + t[2] * u[2];
            let len = |v: [f64; 3]| (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
            assert!(dot.abs() < 1e-12 && (len(t) - 1.0).abs() < 1e-12 && (len(u) - 1.0).abs() < 1e-12, "{d:?}");
            if d != DrawingViewDirection::Top {
                assert!(u[2] > 0.0, "{d:?}: world +Z is up on the sheet");
            }
        }
        let mut v = sample().views[0].clone();
        assert!(v.is_valid());
        v.scale = 0.0;
        assert!(!v.is_valid());
    }
}
