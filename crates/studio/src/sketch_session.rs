#![forbid(unsafe_code)]

use inventia_math::{
    DVec2, DimensionKind, PlaneFrame3, SketchConstraint, SketchCurve, is_curve_fixed, is_point_fixed,
};
use inventia_protocol::{
    DocumentSnapshot, ExternalRefBinding, ExternalRefSource, FeatureNode, SketchData, SketchPlaneRef,
    SketchSegment,
};

use inventia_render::pick_sketch_dimension_2d;
use inventia_render::sketch_render::{
    BADGE_HALF_UNITS, BADGE_OFFSET_UNITS, BADGE_PITCH_UNITS, BadgeVisibility, pick_visible_constraint_badge,
    sketch_overlay_pt_scale,
};

#[allow(unused_imports)]
use crate::sketch_refs::{
    ExternalRefCurve, ExternalRefCurveKind, ExternalRefEntity, ExternalRefPoint, ProjectedSketchRefs,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum SketchTool {
    Select,
    Line,
    Rectangle,
    Circle,
    Arc,
    Point,
    Slot,
    Offset,
    SmartDimension,
    UseProject,
    Mirror,
    Construction,
    CenterPointArc,
    /// Click the end of a line / arc, then where the arc ends; continues from there.
    TangentArc,
    /// Click point after point; a smooth curve goes through all of them.
    Spline,
    Trim,
    Polygon,
    LinearPattern,
    CircularPattern,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ConstraintTool {
    Fix,
    Coincident,
    Concentric,
    Horizontal,
    Vertical,
    Parallel,
    Midpoint,
    Tangent,
    Equal,
    Symmetric,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SnapKind {
    Origin,
    Endpoint(usize),
    Center(usize),
    Midpoint(u32),
    Quadrant(u32),
    OnCurve(u32),
    ExternalPoint(ExternalRefEntity),
    ExternalCurve(ExternalRefEntity),
    PlaneAxis,
    HorizontalGuide,
    VerticalGuide,
    Grid,
    /// The drawn line / arc is inferred tangent to this arc / circle.
    Tangent(u32),
    /// The drawn line ends where it touches this arc / circle tangentially: the click adds a
    /// point on the curve there and the `Tangent` constraint.
    TangentPoint(u32),
}

/// Tangent inference while drawing: the line / 3-point arc being drawn starts at
/// `at_point` (an end point of, or a point on, curve `curve_id`) and its direction there is
/// within [`TANGENT_INFER_DEG`] of the tangent; the click adds `Tangent { new, curve_id }`.
/// A line can also come up to a curve it does not start on ([`ActiveSketchSession::infer_tangent_touch`]):
/// `at_point` is then the end of the line that already exists.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct TangentHint {
    pub curve_id: u32,
    pub at_point: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SnapResult {
    pub kind: SnapKind,
    pub pos: DVec2,
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum DimStage {
    Idle,
    PickedPoint(usize),
    PickedLine { line_id: u32, click_uv: DVec2 },
    PickedCircle { circle_id: u32, click_uv: DVec2 },
    /// Both entities are picked; the next click places the label (and, for two points,
    /// chooses the horizontal / vertical / aligned orientation) and commits.
    Placing(PendingDim),
}

/// A dimension whose entities are chosen and which waits for its label position.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum PendingDim {
    /// Point-to-point distance: orientation follows the placement click.
    PointPoint { p0: usize, p1: usize },
    /// Any other dimension: fully determined, only the label position is open.
    Kind(DimensionKind),
}

/// What the Smart Dimension tool would commit if the user clicked at the current cursor
/// position: the preview draws exactly this kind at exactly this label position.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct DimensionPreview {
    pub kind: DimensionKind,
    pub label_pos_uv: DVec2,
    pub value_mm: f64,
}

#[derive(Clone, Debug, PartialEq)]
enum DragState {
    None,
    Point { pt_idx: usize, start_uv: DVec2, moved: bool },
    CircleRadius { curve_id: u32, center_idx: usize, start_uv: DVec2, moved: bool },
    CurveTranslate { curve_id: u32, last_uv: DVec2, start_uv: DVec2, moved: bool },
    DimensionLabel { constraint_idx: usize, start_uv: DVec2, moved: bool },
    /// Rectangle selection started on empty space (Select tool, no constraint tool). `region`
    /// is the screen rectangle on the sketch plane set by the viewport (`None` = the uv rect).
    Box { start_uv: DVec2, current_uv: DVec2, moved: bool, region: Option<([DVec2; 4], bool)> },
}

/// Line tool, line or tangent arc: every return of the cursor to the segment's start point
/// (after leaving it) switches. Belongs to one start point, so each segment begins as a line.
#[derive(Clone, Copy, Debug)]
struct ChainArc {
    start: usize,
    left: bool,
    arc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializedRef {
    Point(usize),
    Curve(u32),
}

/// Residual (mm) above which a solved sketch counts as not matching its dimensions.
pub const UNMET_TOLERANCE_MM: f64 = 1e-3;

/// Value of a text typed into a dimension; `Err` = why it cannot be used.
pub fn check_dimension_text(text: &str, vars: &[inventia_math::StudioVariable]) -> Result<f64, String> {
    let text = text.trim().trim_start_matches('=').trim();
    if text.is_empty() {
        return Err("Type a size".into());
    }
    let pairs: Vec<(String, f64)> = vars.iter().map(|v| (v.name.clone(), v.value_mm)).collect();
    inventia_math::eval_cad_expression(text, &pairs, false)
}

pub struct ActiveSketchSession {
    pub sketch: SketchData,
    pub tool: SketchTool,
    pub pending_constraint: Option<ConstraintTool>,
    pub active_constraint_tool: Option<ConstraintTool>,
    pub construction_mode: bool,
    pub ctrl_held: bool,
    /// Shift held: box selection adds, and drawing takes no snaps or automatic constraints.
    /// Change it with [`Self::set_shift_held`].
    pub shift_held: bool,
    pub changing_plane: bool,
    pub cursor_uv: Option<(DVec2, bool)>,
    pub active_snap: Option<SnapKind>,
    pub last_snap: Option<SnapResult>,
    pub snap_grid_mm: Option<f64>,
    pub snap_hv: bool,
    pub selected_curves: Vec<u32>,
    pub selected_points: Vec<usize>,
    pub selected_constraints: Vec<usize>,
    pub hovered_curve: Option<u32>,
    pub hovered_point: Option<usize>,
    pub hovered_constraint: Option<usize>,
    pub inference_lines: Vec<(DVec2, DVec2)>,
    pub external_hover_lines: Vec<(DVec2, DVec2)>,
    pub editing_dimension_id: Option<u32>,
    pub editing_dim_buffers: std::collections::HashMap<u32, String>,
    /// How far the last [`Self::solve`] stayed off the dimensions and constraints (mm). Above
    /// [`UNMET_TOLERANCE_MM`] the sketch window says so.
    pub unmet_mm: f64,
    pub woken_points: Vec<usize>,
    pub woken_curves: Vec<u32>,
    pub last_snap_ref_point: Option<usize>,
    pub last_snap_ref_curve: Option<u32>,
    pub last_snap_h_ref: Option<usize>,
    pub last_snap_v_ref: Option<usize>,
    /// Tangent inferred for the line / arc being drawn (shown as a "Tangent" badge).
    pub tangent_hint: Option<TangentHint>,
    pub pattern_count_x: u32,
    pub pattern_spacing_x_mm: f64,
    pub pattern_count_y: u32,
    pub pattern_spacing_y_mm: f64,
    pub pattern_angle_deg: f64,
    pub pattern_center_pt: Option<usize>,
    pub offset_distance_mm: f64,
    pub offset_flipped: bool,
    pub offset_bidirectional: bool,
    pub polygon_sides: u32,
    pub polygon_inscribed: bool,
    pub pending_point: Option<usize>,

    pub chain_last_idx: Option<usize>,
    /// Points of the spline being drawn (its last one is `chain_last_idx`).
    pub spline_pts: Vec<usize>,
    pub rect_start_uv: Option<DVec2>,
    pub circle_center_idx: Option<usize>,
    pub arc_state: Option<(usize, usize)>,
    /// Centerpoint arc: the cursor's last angle and how far it went round since the start point.
    arc_sweep: Option<(f64, f64)>,
    /// Line tool switched to a tangent arc by going back to the start point.
    chain_arc: Option<ChainArc>,
    pub slot_state: Option<(DVec2, Option<DVec2>)>,
    pub dim_stage: DimStage,
    pub dim_pending_point: Option<usize>,
    pub external_refs: ProjectedSketchRefs,

    undo_stack: Vec<SketchData>,
    redo_stack: Vec<SketchData>,
    drag_state: DragState,
    hovered_external: Option<ExternalRefEntity>,

    /// Screen scale used for every pick/snap tolerance (all tolerances are in pixels).
    view: SketchViewMetrics,
    view_from_hover: bool,
    /// Exact view metrics supplied by the viewport (preferred over the legacy radius estimate).
    pub view_override: Option<SketchViewMetrics>,
    /// Mirror of the UI "Show Constraints" toggle so badge hit-testing matches what is drawn.
    pub show_all_constraints: bool,
    /// Entity whose constraint badges stay visible while the cursor moves onto them.
    badge_sticky: (Option<u32>, Option<usize>),
    badge_sticky_constraint: Option<usize>,
    /// Unsnapped cursor position of the last hover update.
    last_raw_uv: Option<DVec2>,
}

impl ActiveSketchSession {
    pub fn new(mut sketch: SketchData) -> Self {
        sketch.recompute_loops();
        Self {
            sketch,
            tool: SketchTool::Select,
            pending_constraint: None,
            active_constraint_tool: None,
            construction_mode: false,
            ctrl_held: false,
            shift_held: false,
            changing_plane: false,
            cursor_uv: None,
            active_snap: None,
            last_snap: None,
            snap_grid_mm: Some(1.0),
            snap_hv: true,
            selected_curves: Vec::new(),
            selected_points: Vec::new(),
            selected_constraints: Vec::new(),
            hovered_curve: None,
            hovered_point: None,
            hovered_constraint: None,
            inference_lines: Vec::new(),
            external_hover_lines: Vec::new(),
            editing_dimension_id: None,
            editing_dim_buffers: std::collections::HashMap::new(),
            unmet_mm: 0.0,
            woken_points: Vec::new(),
            woken_curves: Vec::new(),
            last_snap_ref_point: None,
            last_snap_ref_curve: None,
            last_snap_h_ref: None,
            last_snap_v_ref: None,
            tangent_hint: None,
            pattern_count_x: 3,
            pattern_spacing_x_mm: 20.0,
            pattern_count_y: 1,
            pattern_spacing_y_mm: 20.0,
            pattern_angle_deg: 0.0,
            pattern_center_pt: None,
            offset_distance_mm: 5.0,
            offset_flipped: false,
            offset_bidirectional: false,
            polygon_sides: 6,
            polygon_inscribed: true,
            pending_point: None,

            chain_last_idx: None,
            spline_pts: Vec::new(),
            rect_start_uv: None,
            circle_center_idx: None,
            arc_state: None,
            arc_sweep: None,
            chain_arc: None,
            slot_state: None,
            dim_stage: DimStage::Idle,
            dim_pending_point: None,
            external_refs: ProjectedSketchRefs::default(),

            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            drag_state: DragState::None,
            hovered_external: None,

            view: SketchViewMetrics::from_legacy_radius(1.0),
            view_from_hover: false,
            view_override: None,
            show_all_constraints: false,
            badge_sticky: (None, None),
            badge_sticky_constraint: None,
            last_raw_uv: None,
        }
    }

    /// Supplies exact screen metrics (call before `update_cursor`); all snap/pick tolerances are
    /// then exact pixel distances at the current zoom.
    pub fn set_view_metrics(&mut self, metrics: SketchViewMetrics) {
        self.view_override = Some(metrics);
        self.view = metrics;
    }

    /// Current pick/snap screen scale.
    pub fn view_metrics(&self) -> SketchViewMetrics {
        self.view
    }

    fn refresh_view_from_radius(&mut self, snap_radius_mm: f64) {
        self.view = self.view_override.unwrap_or_else(|| SketchViewMetrics::from_legacy_radius(snap_radius_mm));
    }

    /// Clicks/presses reuse the metrics of the last hover update so picking matches what the
    /// hover highlighted; the radius argument is only used if no hover happened yet.
    fn ensure_view(&mut self, snap_radius_mm: f64) {
        if self.view_override.is_none() && !self.view_from_hover {
            self.refresh_view_from_radius(snap_radius_mm);
        }
    }

    /// Tooltip text for the hovered constraint badge / dimension.
    pub fn hovered_constraint_tooltip(&self) -> Option<String> {
        let c = self.sketch.constraints.get(self.hovered_constraint?)?;
        Some(match c {
            SketchConstraint::Dimension { .. } => describe_constraint(c),
            _ => format!(
                "{} constraint (click to select, Delete to remove)",
                inventia_render::sketch_render::constraint_display_name(c)
            ),
        })
    }

    /// Nearest sketch point or curve under the cursor, ranked in screen pixels
    /// (points within `POINT_SNAP_PX`, curves within `CURVE_SNAP_PX`, nearer hit wins).
    pub fn pick_local_entity(&self, uv: DVec2) -> Option<PickedEntity> {
        let mut cands: Vec<(SnapClass, f64, PickedEntity)> = Vec::new();
        if let Some((d, i)) = self
            .sketch
            .points
            .iter()
            .enumerate()
            .map(|(i, p)| ((*p - uv).length(), i))
            .filter(|(d, _)| d.is_finite())
            .min_by(|a, b| a.0.total_cmp(&b.0))
        {
            cands.push((SnapClass::Endpoint, d, PickedEntity::Point(i)));
        }
        if let Some((d, id)) = self.nearest_curve(uv) {
            cands.push((SnapClass::OnCurve, d, PickedEntity::Curve(id)));
        }
        let classes: Vec<(SnapClass, f64)> = cands.iter().map(|c| (c.0, c.1)).collect();
        choose_snap(&classes, self.view.mm_per_px).map(|i| cands[i].2)
    }

    fn nearest_curve(&self, uv: DVec2) -> Option<(f64, u32)> {
        self.sketch
            .curves
            .iter()
            .filter_map(|c| curve_closest_point(c, &self.sketch.points, uv).map(|(d, _)| (d, c.id())))
            .filter(|(d, _)| d.is_finite())
            .min_by(|a, b| a.0.total_cmp(&b.0))
    }

    /// Collects every snap candidate around `raw_uv` and returns the best one by screen distance
    /// plus a small per-kind priority bias (see [`choose_snap`]).
    /// `pos` on the line `a`-`b`, moved along it to the grid when the line is level or upright.
    fn grid_along(&self, pos: DVec2, a: DVec2, b: DVec2) -> DVec2 {
        let Some(s) = self.snap_grid_mm.filter(|&s| s > 0.0 && self.tool_draws()) else { return pos };
        let on = (pos / s).round() * s;
        let moved = if (a.y - b.y).abs() < 1e-9 {
            DVec2::new(on.x, pos.y)
        } else if (a.x - b.x).abs() < 1e-9 {
            DVec2::new(pos.x, on.y)
        } else {
            return pos;
        };
        // Not past its ends.
        let (lo, hi) = (a.min(b) - DVec2::splat(1e-9), a.max(b) + DVec2::splat(1e-9));
        if moved.cmpge(lo).all() && moved.cmple(hi).all() { moved } else { pos }
    }

    fn grid_on_curve(&self, curve: Option<u32>, pos: DVec2) -> DVec2 {
        match self.sketch.curves.iter().find(|c| Some(c.id()) == curve) {
            Some(&SketchCurve::Line { start_idx, end_idx, .. }) => match (self.sketch.points.get(start_idx), self.sketch.points.get(end_idx)) {
                (Some(&a), Some(&b)) => self.grid_along(pos, a, b),
                _ => pos,
            },
            _ => pos,
        }
    }

    fn best_snap_candidate(&self, raw_uv: DVec2) -> Option<SnapCandidate> {
        let point_r = self.view.px(POINT_SNAP_PX);
        let curve_r = self.view.px(CURVE_SNAP_PX);
        let mut cands: Vec<SnapCandidate> = Vec::new();
        let near = |d: f64, r: f64| d.is_finite() && d <= r;

        for (i, &pt) in self.sketch.points.iter().enumerate() {
            let d = (pt - raw_uv).length();
            if near(d, point_r) {
                let is_center = self.sketch.curves.iter().any(|c| c.center_idx() == Some(i));
                let (class, kind) =
                    if is_center { (SnapClass::Center, SnapKind::Center(i)) } else { (SnapClass::Endpoint, SnapKind::Endpoint(i)) };
                cands.push(SnapCandidate { class, dist_mm: d, kind, pos: pt, point: Some(i), curve: None, external: None });
            }
        }
        let d0 = raw_uv.length();
        if near(d0, point_r) {
            cands.push(SnapCandidate {
                class: SnapClass::Origin,
                dist_mm: d0,
                kind: SnapKind::Origin,
                pos: DVec2::ZERO,
                point: None,
                curve: None,
                external: None,
            });
        }
        for curve in &self.sketch.curves {
            if let Some(mid) = curve_midpoint(curve, &self.sketch.points) {
                let d = (mid - raw_uv).length();
                if near(d, point_r) {
                    cands.push(SnapCandidate {
                        class: SnapClass::Midpoint,
                        dist_mm: d,
                        kind: SnapKind::Midpoint(curve.id()),
                        pos: mid,
                        point: None,
                        curve: Some(curve.id()),
                        external: None,
                    });
                }
            }
            if let SketchCurve::Circle { id, center_idx, radius_mm, .. } = *curve
                && let Some(&c) = self.sketch.points.get(center_idx)
            {
                for q in [c + DVec2::X * radius_mm, c - DVec2::X * radius_mm, c + DVec2::Y * radius_mm, c - DVec2::Y * radius_mm] {
                    let d = (q - raw_uv).length();
                    if near(d, point_r) {
                        cands.push(SnapCandidate {
                            class: SnapClass::Quadrant,
                            dist_mm: d,
                            kind: SnapKind::Quadrant(id),
                            pos: q,
                            point: None,
                            curve: Some(id),
                            external: None,
                        });
                    }
                }
            }
        }
        if let Some((c, pt)) = self
            .sketch
            .curves
            .iter()
            .filter_map(|c| curve_closest_point(c, &self.sketch.points, raw_uv).map(|(d, p)| (d, c.id(), p)))
            .filter(|(d, ..)| near(*d, curve_r))
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, c, p)| (c, p))
        {
            cands.push(SnapCandidate {
                class: SnapClass::OnCurve,
                dist_mm: (pt - raw_uv).length(),
                kind: SnapKind::OnCurve(c),
                pos: pt,
                point: None,
                curve: Some(c),
                external: None,
            });
        }
        if let Some((pref, p)) = self.external_refs.find_nearest_point_ref(raw_uv, point_r) {
            let ent = ExternalRefEntity::Point { uv: p, source: pref.source };
            cands.push(SnapCandidate {
                class: SnapClass::ExternalPoint,
                dist_mm: (p - raw_uv).length(),
                kind: SnapKind::ExternalPoint(ent.clone()),
                pos: p,
                point: None,
                curve: None,
                external: Some(ent),
            });
        }
        if let Some((ec, pt)) = self.external_refs.find_nearest_curve(raw_uv, curve_r) {
            let (class, kind) = if ec.is_plane_axis() {
                (SnapClass::PlaneAxis, SnapKind::PlaneAxis)
            } else {
                (SnapClass::ExternalCurve, SnapKind::ExternalCurve(ec.clone()))
            };
            cands.push(SnapCandidate {
                class,
                dist_mm: (pt - raw_uv).length(),
                kind,
                pos: pt,
                point: None,
                curve: None,
                external: Some(ec),
            });
        }
        let classes: Vec<(SnapClass, f64)> = cands.iter().map(|c| (c.class, c.dist_mm)).collect();
        let best = choose_snap(&classes, self.view.mm_per_px)?;
        Some(cands.swap_remove(best))
    }

    /// Keeps the badge host entity "sticky" while the cursor stays within its badge band.
    fn update_badge_sticky(&mut self, raw_uv: DVec2) {
        let pt = self.view.overlay_pt_scale;
        let keep = match self.badge_sticky {
            (Some(cid), _) => self.sketch.curves.iter().find(|c| c.id() == cid).and_then(|c| {
                curve_closest_point(c, &self.sketch.points, raw_uv)
                    .map(|(d, _)| d <= pt * (BADGE_OFFSET_UNITS + 2.0 * BADGE_HALF_UNITS) + self.view.px(CURVE_SNAP_PX))
            }),
            (None, Some(pid)) => self.sketch.points.get(pid).map(|p| {
                (*p - raw_uv).length() <= pt * (BADGE_OFFSET_UNITS + BADGE_HALF_UNITS + 3.0 * BADGE_PITCH_UNITS)
            }),
            (None, None) => None,
        };
        if keep != Some(true) {
            self.badge_sticky = (None, None);
            self.badge_sticky_constraint = None;
        }
    }

    pub fn set_tool(&mut self, tool: SketchTool) {
        if tool == SketchTool::Construction {
            self.toggle_construction_key();
            return;
        }
        if tool == SketchTool::CircularPattern && self.pattern_angle_deg == 0.0 {
            self.pattern_angle_deg = 360.0;
        } else if tool == SketchTool::LinearPattern && self.pattern_angle_deg == 360.0 {
            self.pattern_angle_deg = 0.0;
        }
        self.tool = tool;
        self.clear_woken_context();
        self.reset_pending();
        // A constraint still waiting for its clicks belongs to what was done before.
        self.pending_constraint = None;
    }

    pub fn set_refs(&mut self, refs: ProjectedSketchRefs) {
        self.external_refs = refs;
    }

    /// Which constraints may take the cursor: all (badges and dimensions) only
    /// in Select without a constraint tool; badges in Trim (a click removes them); in Smart
    /// Dimension only a dimension's label text (a click opens it for editing); with a
    /// constraint tool pending / active and in every other tool, none.
    pub fn constraint_pick_mode(&self) -> ConstraintPickMode {
        if self.pending_constraint.is_some() || self.active_constraint_tool.is_some() {
            return ConstraintPickMode::None;
        }
        match self.tool {
            SketchTool::Select => ConstraintPickMode::All,
            SketchTool::Trim => ConstraintPickMode::BadgesOnly,
            SketchTool::SmartDimension => ConstraintPickMode::DimensionLabels,
            _ => ConstraintPickMode::None,
        }
    }

    /// The dimension whose label text lies under `uv`, unless a sketch point is under it (points
    /// are small, precise targets and keep priority).
    fn dimension_label_under(&self, uv: DVec2) -> Option<usize> {
        if matches!(self.pick_local_entity(uv), Some(PickedEntity::Point(_))) {
            return None;
        }
        let r = self.view.px(DIM_LABEL_PICK_PX);
        self.sketch
            .constraints
            .iter()
            .enumerate()
            .filter_map(|(i, c)| match c {
                SketchConstraint::Dimension { label_pos_uv, .. } => Some(((*label_pos_uv - uv).length(), i)),
                _ => None,
            })
            .filter(|(d, _)| *d <= r)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, i)| i)
    }

    pub fn is_dragging(&self) -> bool {
        !matches!(self.drag_state, DragState::None)
    }

    pub fn push_undo(&mut self) {
        self.push_undo_state(self.sketch.clone());
    }

    fn push_undo_state(&mut self, state: SketchData) {
        if self.undo_stack.len() >= 100 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(state);
        self.redo_stack.clear();
    }

    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(prev) = self.undo_stack.pop() else {
            return false;
        };
        if self.redo_stack.len() >= 100 {
            self.redo_stack.remove(0);
        }
        self.redo_stack.push(self.sketch.clone());
        self.restore_state(prev);
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        if self.undo_stack.len() >= 100 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.sketch.clone());
        self.restore_state(next);
        true
    }

    /// Installs an undo / redo state. Tools allocate a gesture's points before they push the
    /// undo state, so a stored state can hold points no curve uses yet; they are pruned here
    /// (the in-progress gesture is cancelled anyway).
    fn restore_state(&mut self, state: SketchData) {
        self.sketch = state;
        self.reset_pending();
        self.selected_points.clear();
        self.selected_curves.clear();
        self.selected_constraints.clear();
        self.drag_state = DragState::None;
        self.prune_orphan_points();
        self.refresh_loops();
    }

    #[allow(dead_code)]
    pub fn undo_last_segment(&mut self) -> bool {
        self.undo()
    }

    pub fn toggle_construction_key(&mut self) {
        if !self.selected_curves.is_empty() {
            self.push_undo();
            for &cid in &self.selected_curves {
                if !self.sketch.is_reference_curve(cid) {
                    toggle_vec(&mut self.sketch.construction_curves, cid);
                }
            }
            self.refresh_loops();
        } else {
            self.construction_mode = !self.construction_mode;
        }
    }

    #[allow(dead_code)]
    pub fn toggle_construction_on_selected(&mut self) -> Result<&'static str, &'static str> {
        if self.selected_curves.is_empty() {
            return Err("Select curves to toggle construction");
        }
        self.push_undo();
        for &cid in &self.selected_curves {
            if !self.sketch.is_reference_curve(cid) {
                toggle_vec(&mut self.sketch.construction_curves, cid);
            }
        }
        self.refresh_loops();
        Ok("Toggled construction")
    }

    #[allow(dead_code)]
    pub fn toggle_construction(&mut self) -> Result<&'static str, &'static str> {
        self.toggle_construction_key();
        Ok("Toggled construction")
    }

    pub fn set_sketch_plane(&mut self, new_plane: SketchPlaneRef, refs: ProjectedSketchRefs) {
        self.push_undo();
        self.sketch.plane = new_plane;
        self.changing_plane = false;
        self.set_refs(refs);
        self.refresh_loops();
    }

    pub fn set_sketch_plane_with_snapshot(
        &mut self,
        new_plane: SketchPlaneRef,
        snapshot: &DocumentSnapshot,
        show_datums: bool,
    ) {
        self.push_undo();
        self.sketch.plane = new_plane.clone();
        self.changing_plane = false;
        let refs = ProjectedSketchRefs::build_projected_sketch_refs(&self.sketch, snapshot, show_datums);
        self.set_refs(refs);
        self.rebind_external_refs(snapshot);
    }

    /// Re-projects every reference entity into the (possibly new) sketch plane using the
    /// sources' last-known geometry (the kernel refines this on the next rebuild).
    pub fn rebind_external_refs(&mut self, snapshot: &DocumentSnapshot) {
        let dst = self.sketch.plane.frame();
        for bi in 0..self.sketch.external_bindings.len() {
            let b = self.sketch.external_bindings[bi].clone();
            let local_curve = b.local_curve_id.and_then(|cid| self.sketch.curves.iter().find(|c| c.id() == cid).copied());
            let proj: Option<RefGeom> = match &b.source {
                ExternalRefSource::SketchPoint { sketch_id, pt_idx } => snapshot.features.iter().find_map(|f| match f {
                    FeatureNode::Sketch(sk) if sk.id == *sketch_id => {
                        sk.points.get(*pt_idx).map(|p| RefGeom::Point(dst.to_uv(sk.plane.frame().to_world(*p))))
                    }
                    _ => None,
                }),
                ExternalRefSource::SketchCurve { sketch_id, curve_id } => snapshot.features.iter().find_map(|f| match f {
                    FeatureNode::Sketch(sk) if sk.id == *sketch_id => {
                        let fr = sk.plane.frame();
                        let pj = |i: usize| sk.points.get(i).map(|p| dst.to_uv(fr.to_world(*p)));
                        match *sk.curves.iter().find(|c| c.id() == *curve_id)? {
                            SketchCurve::Line { start_idx, end_idx, .. } => Some(RefGeom::Line(pj(start_idx)?, pj(end_idx)?)),
                            SketchCurve::Circle { center_idx, radius_mm, .. } => Some(RefGeom::Circle(pj(center_idx)?, radius_mm)),
                            SketchCurve::Arc { center_idx, .. } => pj(center_idx).map(RefGeom::Point),
                            SketchCurve::Spline { .. } => None,
                        }
                    }
                    _ => None,
                }),
                ExternalRefSource::PartVertex { local_pos_mm, .. } => {
                    Some(RefGeom::Point(dst.to_uv(inventia_math::DVec3::from_array(*local_pos_mm))))
                }
                ExternalRefSource::PartEdge { p0_mm, p1_mm, .. } => match local_curve {
                    Some(SketchCurve::Line { .. }) => Some(RefGeom::Line(
                        dst.to_uv(inventia_math::DVec3::from_array(*p0_mm)),
                        dst.to_uv(inventia_math::DVec3::from_array(*p1_mm)),
                    )),
                    // Circle edges: keep the current fit (needs the edge polyline; kernel refreshes).
                    _ => None,
                },
                ExternalRefSource::CylinderFace { axis_origin_mm, radius_mm, .. } => {
                    Some(RefGeom::Circle(dst.to_uv(inventia_math::DVec3::from_array(*axis_origin_mm)), *radius_mm))
                }
                ExternalRefSource::CustomPlane { plane_id } => snapshot.features.iter().find_map(|f| match f {
                    FeatureNode::Plane(pl) if pl.id == *plane_id => {
                        crate::sketch_refs::plane_trace_uv(&pl.frame, &dst).map(|(a, bb)| RefGeom::Line(a, bb))
                    }
                    _ => None,
                }),
                ExternalRefSource::DatumPlane { plane } => crate::sketch_refs::plane_trace_uv(&PlaneFrame3::from_datum(*plane), &dst)
                    .map(|(a, bb)| RefGeom::Line(a, bb)),
                ExternalRefSource::DatumAxis { .. } => None,
            };
            if let Some(g) = proj {
                self.apply_ref_geom(&b, local_curve, g);
            }
        }
        inventia_math::solve_sketch_constraints(
            &mut self.sketch.points,
            &mut self.sketch.curves,
            &self.sketch.constraints,
            30,
        );
        self.refresh_loops();
    }

    fn set_ref_point(&mut self, idx: usize, uv: DVec2) {
        if idx >= self.sketch.points.len() || !uv.is_finite() {
            return;
        }
        self.sketch.points[idx] = uv;
        for c in &mut self.sketch.constraints {
            if let SketchConstraint::FixPoint { pt_idx, target_uv } = c
                && *pt_idx == idx
            {
                *target_uv = uv;
            }
        }
    }

    fn apply_ref_geom(&mut self, b: &ExternalRefBinding, local_curve: Option<SketchCurve>, g: RefGeom) {
        match (local_curve, g) {
            (Some(SketchCurve::Line { start_idx, end_idx, .. }), RefGeom::Line(a, bb)) => {
                self.set_ref_point(start_idx, a);
                self.set_ref_point(end_idx, bb);
            }
            (Some(SketchCurve::Circle { id, center_idx, .. }), RefGeom::Circle(c, r)) => {
                self.set_ref_point(center_idx, c);
                if let Some(SketchCurve::Circle { radius_mm, .. }) = self.sketch.curves.iter_mut().find(|cv| cv.id() == id)
                    && r.is_finite()
                    && r > 0.0
                {
                    *radius_mm = r;
                }
            }
            (None, RefGeom::Point(p)) | (None, RefGeom::Circle(p, _)) | (None, RefGeom::Line(p, _)) => {
                if let Some(&i) = b.local_pt_indices.first() {
                    self.set_ref_point(i, p);
                }
            }
            _ => {}
        }
    }

    pub fn delete_curve_by_id(&mut self, cid: u32) {
        self.cleanup_after_deletion(&[], &[cid], &[]);
    }

    pub fn cancel_or_escape(&mut self) {
        let had_in_progress = self.chain_last_idx.is_some()
            || self.rect_start_uv.is_some()
            || self.circle_center_idx.is_some()
            || self.arc_state.is_some()
            || self.slot_state.is_some()
            || self.dim_stage != DimStage::Idle
            || self.dim_pending_point.is_some()
            || self.pending_constraint.is_some()
            || self.active_constraint_tool.is_some()
            || self.pending_point.is_some()
            || self.changing_plane
            || self.editing_dimension_id.is_some()
            || !matches!(self.drag_state, DragState::None);

        self.chain_last_idx = None;
        self.spline_pts.clear();
        self.rect_start_uv = None;
        self.circle_center_idx = None;
        self.arc_state = None;
        self.slot_state = None;
        self.dim_stage = DimStage::Idle;
        self.dim_pending_point = None;
        self.pending_constraint = None;
        self.active_constraint_tool = None;
        self.pending_point = None;
        self.changing_plane = false;
        self.editing_dimension_id = None;
        self.drag_state = DragState::None;
        self.editing_dim_buffers.clear();
        self.pattern_center_pt = None;
        self.clear_woken_context();

        self.prune_orphan_points();

        if !had_in_progress {
            self.selected_curves.clear();
            self.selected_points.clear();
            self.selected_constraints.clear();
            self.tool = SketchTool::Select;
        }
        self.refresh_loops();
    }

    #[allow(dead_code)]
    pub fn cancel_chain(&mut self) {
        self.cancel_or_escape();
    }

    #[allow(dead_code)]
    pub fn cancel_current_chain(&mut self) {
        self.cancel_or_escape();
    }

    pub fn clear_woken_context(&mut self) {
        self.woken_points.clear();
        self.woken_curves.clear();
        self.last_snap_ref_point = None;
        self.last_snap_ref_curve = None;
        self.last_snap_h_ref = None;
        self.last_snap_v_ref = None;
    }

    pub fn reset_in_progress(&mut self) {
        self.reset_pending();
    }

    pub fn reset_pending(&mut self) {
        self.chain_last_idx = None;
        self.spline_pts.clear();
        self.rect_start_uv = None;
        self.circle_center_idx = None;
        self.arc_state = None;
        self.slot_state = None;
        self.dim_stage = DimStage::Idle;
        self.dim_pending_point = None;
        self.pending_point = None;
        self.active_constraint_tool = None;
        self.drag_state = DragState::None;
        self.pattern_center_pt = None;
        self.clear_woken_context();
    }

    pub fn prune_orphan_points(&mut self) {
        self.cleanup_after_deletion(&[], &[], &[]);
    }

    pub fn delete_selected_or_hovered(&mut self) -> bool {
        if !self.selected_constraints.is_empty()
            || !self.selected_curves.is_empty()
            || !self.selected_points.is_empty()
        {
            self.delete_selected();
            return true;
        }
        if let Some(ci) = self.hovered_constraint {
            self.hovered_constraint = None;
            return self.delete_constraint_at(ci);
        }
        if let Some(cid) = self.hovered_curve {
            self.hovered_curve = None;
            self.delete_with_undo(&[], &[cid], &[]);
            self.refresh_loops();
            return true;
        }
        if let Some(pid) = self.hovered_point {
            self.hovered_point = None;
            self.delete_with_undo(&[], &[], &[pid]);
            self.refresh_loops();
            return true;
        }
        false
    }

    pub fn delete_selected(&mut self) {
        if self.selected_constraints.is_empty()
            && self.selected_curves.is_empty()
            && self.selected_points.is_empty()
        {
            return;
        }
        let sel_constraints = std::mem::take(&mut self.selected_constraints);
        let sel_curves = std::mem::take(&mut self.selected_curves);
        let sel_points = std::mem::take(&mut self.selected_points);
        if self.delete_with_undo(&sel_constraints, &sel_curves, &sel_points) {
            self.solve();
        }
    }

    /// Runs [`Self::cleanup_after_deletion`] and records an undo state only when the sketch
    /// changed (deleting a curve's endpoint alone is a no-op). Returns whether it changed.
    fn delete_with_undo(&mut self, constraint_indices: &[usize], curve_ids: &[u32], point_indices: &[usize]) -> bool {
        let before = self.sketch.clone();
        self.cleanup_after_deletion(constraint_indices, curve_ids, point_indices);
        let changed = self.sketch != before;
        if changed {
            self.push_undo_state(before);
        }
        changed
    }

    pub fn delete_selected_constraints(&mut self) -> bool {
        if self.selected_constraints.is_empty() {
            return false;
        }
        self.push_undo();
        let mut sorted = std::mem::take(&mut self.selected_constraints);
        sorted.sort_unstable();
        sorted.dedup();
        for &idx in sorted.iter().rev() {
            if idx < self.sketch.constraints.len() {
                self.sketch.constraints.remove(idx);
            }
        }
        self.hovered_constraint = None;
        self.badge_sticky_constraint = None;
        self.solve();
        true
    }

    pub fn delete_constraint_at(&mut self, idx: usize) -> bool {
        if idx >= self.sketch.constraints.len() {
            return false;
        }
        self.push_undo();
        self.sketch.constraints.remove(idx);
        self.hovered_constraint = None;
        self.badge_sticky_constraint = None;
        self.selected_constraints.retain(|&c| c != idx);
        for c in &mut self.selected_constraints {
            if *c > idx {
                *c -= 1;
            }
        }
        self.solve();
        true
    }

    pub fn delete_dimension_by_id(&mut self, dim_id: u32) -> bool {
        if let Some(pos) = self.sketch.constraints.iter().position(|c| {
            matches!(c, SketchConstraint::Dimension { id, .. } if *id == dim_id)
        }) {
            self.delete_constraint_at(pos)
        } else {
            false
        }
    }

    fn cleanup_after_deletion(
        &mut self,
        constraint_indices: &[usize],
        curve_ids: &[u32],
        point_indices: &[usize],
    ) {
        let mut del_constraints: std::collections::HashSet<usize> =
            constraint_indices.iter().copied().collect();
        let mut del_curves: std::collections::HashSet<u32> = curve_ids.iter().copied().collect();
        let mut del_points_extra: Vec<usize> = Vec::new();

        // 0. Curves with out-of-range indices are corrupt: drop them instead of panicking later.
        let n_pts_before = self.sketch.points.len();
        for curve in &self.sketch.curves {
            let bad = curve.points_used().any(|p| p >= n_pts_before);
            if bad {
                del_curves.insert(curve.id());
            }
        }
        // Coincident endpoints share one point index, so deleting a point that a surviving
        // curve uses would delete every curve through it. Such a point belongs to its curves:
        // deleting it only removes its user-point flag (a Point placed on the endpoint).
        let curve_owned: std::collections::HashSet<usize> = self
            .sketch
            .curves
            .iter()
            .filter(|c| !del_curves.contains(&c.id()))
            .flat_map(SketchCurve::points_used)
            .collect();
        let mut del_points: std::collections::HashSet<usize> = std::collections::HashSet::new();
        for &p in point_indices {
            if curve_owned.contains(&p) {
                self.sketch.user_points.retain(|&u| u != p);
            } else {
                del_points.insert(p);
            }
        }
        // Deleting a lone reference point removes its binding; deleting a reference curve too.
        for b in &self.sketch.external_bindings {
            if b.local_curve_id.is_none() && b.local_pt_indices.iter().any(|p| del_points.contains(p)) {
                for &p in &b.local_pt_indices {
                    del_points_extra.push(p);
                }
            }
        }

        del_points.extend(del_points_extra);

        // 1. Any curve referencing a deleted (reference) point must be deleted
        for curve in &self.sketch.curves {
            if curve.points_used().any(|p| del_points.contains(&p)) {
                del_curves.insert(curve.id());
            }
        }

        // 2. Remove deleted curves from curves & construction_curves
        self.sketch.curves.retain(|c| !del_curves.contains(&c.id()));
        self.sketch.construction_curves.retain(|id| !del_curves.contains(id));

        // 3. Mark constraints referencing deleted or non-existent curves for deletion
        let surviving_curve_ids: std::collections::HashSet<u32> =
            self.sketch.curves.iter().map(SketchCurve::id).collect();
        for (idx, c) in self.sketch.constraints.iter().enumerate() {
            let (c_ids, _) = constraint_entities(c);
            if c_ids.iter().any(|cid| !surviving_curve_ids.contains(cid)) {
                del_constraints.insert(idx);
            }
        }

        // 4. Remove deleted constraints
        let mut new_constraints = Vec::with_capacity(self.sketch.constraints.len());
        for (idx, c) in self.sketch.constraints.drain(..).enumerate() {
            if !del_constraints.contains(&idx) {
                new_constraints.push(c);
            }
        }
        self.sketch.constraints = new_constraints;

        // 5. Remove deleted points from user_points
        self.sketch.user_points.retain(|p| !del_points.contains(p));

        // 6. Compact points: point survives iff NOT in del_points AND (used by curve OR in user_points)
        let num_pts = self.sketch.points.len();
        let mut pt_referenced = vec![false; num_pts];
        for c in &self.sketch.curves {
            for p in c.points_used().filter(|&p| p < num_pts) {
                pt_referenced[p] = true;
            }
        }
        for &up in &self.sketch.user_points {
            if up < num_pts {
                pt_referenced[up] = true;
            }
        }
        // Lone reference points are kept (they are bound to upstream geometry).
        for b in &self.sketch.external_bindings {
            if b.local_curve_id.is_none() {
                for &p in &b.local_pt_indices {
                    if p < num_pts {
                        pt_referenced[p] = true;
                    }
                }
            }
        }

        let mut remap: Vec<Option<usize>> = vec![None; num_pts];
        let mut new_points = Vec::new();
        for (old_idx, &pt) in self.sketch.points.iter().enumerate() {
            if !del_points.contains(&old_idx) && pt_referenced[old_idx] {
                remap[old_idx] = Some(new_points.len());
                new_points.push(pt);
            }
        }
        self.sketch.points = new_points;

        // Remap user_points
        self.sketch.user_points = self
            .sketch
            .user_points
            .iter()
            .filter_map(|&p| remap.get(p).copied().flatten())
            .collect();

        // Remap / drop external reference bindings (stale indices would corrupt kernel refresh).
        let surviving: std::collections::HashSet<u32> = self.sketch.curves.iter().map(SketchCurve::id).collect();
        let mut bindings = std::mem::take(&mut self.sketch.external_bindings);
        bindings.retain_mut(|b| {
            if let Some(cid) = b.local_curve_id
                && !surviving.contains(&cid)
            {
                return false;
            }
            let mapped: Vec<Option<usize>> = b.local_pt_indices.iter().map(|&p| remap.get(p).copied().flatten()).collect();
            if b.local_curve_id.is_none() && mapped.iter().any(Option::is_none) {
                return false;
            }
            b.local_pt_indices = mapped.into_iter().flatten().collect();
            true
        });
        self.sketch.external_bindings = bindings;

        // Indices held by the UI are stale after compaction.
        self.selected_points.clear();
        self.selected_constraints.clear();
        self.selected_curves.retain(|c| surviving.contains(c));
        self.hovered_point = None;
        self.hovered_curve = None;
        self.hovered_constraint = None;
        self.woken_points.clear();
        self.badge_sticky = (None, None);
        self.badge_sticky_constraint = None;
        self.pattern_center_pt = None;
        self.chain_last_idx = self.chain_last_idx.and_then(|i| remap.get(i).copied().flatten());
        let pts: Option<Vec<usize>> = self.spline_pts.iter().map(|&i| remap.get(i).copied().flatten()).collect();
        self.spline_pts = pts.unwrap_or_default();
        self.circle_center_idx = self.circle_center_idx.and_then(|i| remap.get(i).copied().flatten());
        self.pending_point = self.pending_point.and_then(|i| remap.get(i).copied().flatten());
        self.arc_state = None;
        self.dim_stage = DimStage::Idle;
        self.dim_pending_point = None;
        self.last_snap = None;

        // Remap SketchCurves
        for c in &mut self.sketch.curves {
            match c {
                SketchCurve::Line { start_idx, end_idx, .. } => {
                    *start_idx = remap[*start_idx].unwrap();
                    *end_idx = remap[*end_idx].unwrap();
                }
                SketchCurve::Spline { before_idx, start_idx, end_idx, after_idx, .. } => {
                    for p in [before_idx, start_idx, end_idx, after_idx] {
                        *p = remap[*p].unwrap();
                    }
                }
                SketchCurve::Circle { center_idx, .. } => {
                    *center_idx = remap[*center_idx].unwrap();
                }
                SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                    *center_idx = remap[*center_idx].unwrap();
                    *start_idx = remap[*start_idx].unwrap();
                    *end_idx = remap[*end_idx].unwrap();
                }
            }
        }

        // Remap SketchConstraints, dropping any constraint referencing a point that was removed
        let mut remapped_constraints = Vec::new();
        for c in self.sketch.constraints.drain(..) {
            let valid = match c {
                SketchConstraint::FixPoint { pt_idx, target_uv } => {
                    remap.get(pt_idx).copied().flatten().map(|new_p| SketchConstraint::FixPoint {
                        pt_idx: new_p,
                        target_uv,
                    })
                }
                SketchConstraint::FixCurve { curve_id } => Some(SketchConstraint::FixCurve { curve_id }),
                SketchConstraint::Coincident { p0, p1 } => {
                    if let (Some(np0), Some(np1)) =
                        (remap.get(p0).copied().flatten(), remap.get(p1).copied().flatten())
                        && np0 != np1
                    {
                        Some(SketchConstraint::Coincident { p0: np0, p1: np1 })
                    } else {
                        None
                    }
                }
                SketchConstraint::PointOnCurve { pt_idx, curve_id } => {
                    remap.get(pt_idx).copied().flatten().map(|np| SketchConstraint::PointOnCurve {
                        pt_idx: np,
                        curve_id,
                    })
                }
                SketchConstraint::Concentric { curve_a, curve_b } => {
                    Some(SketchConstraint::Concentric { curve_a, curve_b })
                }
                SketchConstraint::Horizontal { p0, p1 } => {
                    if let (Some(np0), Some(np1)) =
                        (remap.get(p0).copied().flatten(), remap.get(p1).copied().flatten())
                        && np0 != np1
                    {
                        Some(SketchConstraint::Horizontal { p0: np0, p1: np1 })
                    } else {
                        None
                    }
                }
                SketchConstraint::Vertical { p0, p1 } => {
                    if let (Some(np0), Some(np1)) =
                        (remap.get(p0).copied().flatten(), remap.get(p1).copied().flatten())
                        && np0 != np1
                    {
                        Some(SketchConstraint::Vertical { p0: np0, p1: np1 })
                    } else {
                        None
                    }
                }
                SketchConstraint::Tangent { curve_a, curve_b } => {
                    Some(SketchConstraint::Tangent { curve_a, curve_b })
                }
                SketchConstraint::Equal { curve_a, curve_b } => {
                    Some(SketchConstraint::Equal { curve_a, curve_b })
                }
                SketchConstraint::Parallel { curve_a, curve_b } => {
                    Some(SketchConstraint::Parallel { curve_a, curve_b })
                }
                SketchConstraint::Midpoint { pt_idx, curve_id } => {
                    remap.get(pt_idx).copied().flatten().map(|np| SketchConstraint::Midpoint { pt_idx: np, curve_id })
                }
                SketchConstraint::Symmetric { p0, p1, axis_curve_id } => {
                    if let (Some(np0), Some(np1)) =
                        (remap.get(p0).copied().flatten(), remap.get(p1).copied().flatten())
                        && np0 != np1
                    {
                        Some(SketchConstraint::Symmetric { p0: np0, p1: np1, axis_curve_id })
                    } else {
                        None
                    }
                }
                SketchConstraint::Dimension { id, kind, value_mm, label_pos_uv, driven, tolerance, expression } => {
                    let remapped_kind = match kind {
                        DimensionKind::Horizontal { p0, p1 } => {
                            if let (Some(np0), Some(np1)) =
                                (remap.get(p0).copied().flatten(), remap.get(p1).copied().flatten())
                                && np0 != np1
                            {
                                Some(DimensionKind::Horizontal { p0: np0, p1: np1 })
                            } else {
                                None
                            }
                        }
                        DimensionKind::Vertical { p0, p1 } => {
                            if let (Some(np0), Some(np1)) =
                                (remap.get(p0).copied().flatten(), remap.get(p1).copied().flatten())
                                && np0 != np1
                            {
                                Some(DimensionKind::Vertical { p0: np0, p1: np1 })
                            } else {
                                None
                            }
                        }
                        DimensionKind::Direct { p0, p1 } => {
                            if let (Some(np0), Some(np1)) =
                                (remap.get(p0).copied().flatten(), remap.get(p1).copied().flatten())
                                && np0 != np1
                            {
                                Some(DimensionKind::Direct { p0: np0, p1: np1 })
                            } else {
                                None
                            }
                        }
                        DimensionKind::LinePointDistance { line_id, pt_idx } => {
                            remap.get(pt_idx).copied().flatten().map(|np| {
                                DimensionKind::LinePointDistance { line_id, pt_idx: np }
                            })
                        }
                        DimensionKind::Diameter { .. }
                        | DimensionKind::Radius { .. }
                        | DimensionKind::LineLineDistance { .. }
                        | DimensionKind::Angle { .. }
                        | DimensionKind::CircleLineDistance { .. }
                        | DimensionKind::CircleCircleDistance { .. } => Some(kind),
                        DimensionKind::CirclePointDistance { circle_id, pt_idx, circle_anchor } => {
                            remap.get(pt_idx).copied().flatten().map(|np| {
                                DimensionKind::CirclePointDistance { circle_id, pt_idx: np, circle_anchor }
                            })
                        }
                    };
                    remapped_kind.map(|k| SketchConstraint::Dimension {
                        id,
                        kind: k,
                        value_mm,
                        label_pos_uv,
                        driven,
                        tolerance,
                        expression,
                    })
                }
            };
            if let Some(c) = valid {
                remapped_constraints.push(c);
            }
        }
        self.sketch.constraints = remapped_constraints;
    }

    pub fn pick_point_at(&self, uv: DVec2, snap_radius: f64) -> Option<usize> {
        self.sketch
            .points
            .iter()
            .enumerate()
            .filter_map(|(i, &pt)| {
                let d = (pt - uv).length();
                (d <= snap_radius).then_some((d, i))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, i)| i)
    }

    pub fn pick_curve_at(&self, uv: DVec2, snap_radius: f64) -> Option<u32> {
        self.find_curve_near(uv, snap_radius).map(|(_, id)| id)
    }

    pub fn pick_constraint_at(&self, uv: DVec2, snap_radius: f64) -> Option<usize> {
        pick_sketch_dimension_2d(&self.sketch, uv, snap_radius)
    }

    pub fn find_snap(&self, uv: DVec2, snap_radius: f64) -> Option<SnapResult> {
        let mut best: Option<(f64, SnapResult)> = None;

        if uv.length() <= snap_radius {
            best = Some((uv.length(), SnapResult { kind: SnapKind::Origin, pos: DVec2::ZERO }));
        }

        for (i, &pt) in self.sketch.points.iter().enumerate() {
            let d = (pt - uv).length();
            if d <= snap_radius && best.as_ref().is_none_or(|b| d < b.0) {
                let kind = if self.sketch.curves.iter().any(|c| c.center_idx() == Some(i)) {
                    SnapKind::Center(i)
                } else {
                    SnapKind::Endpoint(i)
                };
                best = Some((d, SnapResult { kind, pos: pt }));
            }
        }

        for curve in &self.sketch.curves {
            if let Some(mid) = curve_midpoint(curve, &self.sketch.points) {
                let d = (mid - uv).length();
                if d <= snap_radius && best.as_ref().is_none_or(|b| d < b.0) {
                    best = Some((d, SnapResult { kind: SnapKind::Midpoint(curve.id()), pos: mid }));
                }
            }
            if let SketchCurve::Circle { id, center_idx, radius_mm, .. } = *curve
                && let Some(&c) = self.sketch.points.get(center_idx)
            {
                for q in [
                    c + DVec2::X * radius_mm,
                    c - DVec2::X * radius_mm,
                    c + DVec2::Y * radius_mm,
                    c - DVec2::Y * radius_mm,
                ] {
                    let d = (q - uv).length();
                    if d <= snap_radius && best.as_ref().is_none_or(|b| d < b.0) {
                        best = Some((d, SnapResult { kind: SnapKind::Quadrant(id), pos: q }));
                    }
                }
            }
        }

        if let Some((_, snap)) = best {
            return Some(snap);
        }

        if let Some((pref, p)) = self.external_refs.find_nearest_point_ref(uv, snap_radius) {
            let ent = ExternalRefEntity::Point { uv: p, source: pref.source };
            return Some(SnapResult { kind: SnapKind::ExternalPoint(ent), pos: p });
        }

        if let Some((ec, pt)) = self.external_refs.find_nearest_curve(uv, snap_radius) {
            let is_plane = ec.is_plane_axis();
            let kind = if is_plane { SnapKind::PlaneAxis } else { SnapKind::ExternalCurve(ec) };
            return Some(SnapResult { kind, pos: pt });
        }

        if let Some((c, pt)) = self
            .sketch
            .curves
            .iter()
            .filter_map(|c| curve_closest_point(c, &self.sketch.points, uv).map(|(d, p)| (d, c, p)))
            .filter(|(d, ..)| *d <= snap_radius)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, c, p)| (c, p))
        {
            return Some(SnapResult { kind: SnapKind::OnCurve(c.id()), pos: pt });
        }

        None
    }

    pub fn update_cursor(&mut self, raw_uv: DVec2, snap_radius_mm: f64) {
        self.tangent_hint = None;
        self.update_cursor_snaps(raw_uv, snap_radius_mm);
        self.update_chain_arc(raw_uv);
        if !self.draws_free() && !self.drawing_tangent_arc() {
            self.infer_tangent(raw_uv);
            if self.tangent_hint.is_none() {
                self.infer_tangent_touch(raw_uv, snap_radius_mm);
            }
        }
        self.update_arc_sweep();
    }

    /// Shift pressed / released: the cursor's snap follows at once. `true` when that changed it.
    pub fn set_shift_held(&mut self, held: bool) -> bool {
        if std::mem::replace(&mut self.shift_held, held) == held || !self.tool_draws() {
            return false;
        }
        if let Some(raw) = self.last_raw_uv {
            self.update_cursor(raw, self.view.px(LEGACY_SNAP_RADIUS_PX));
        }
        true
    }

    fn tool_draws(&self) -> bool {
        use SketchTool::*;
        matches!(self.tool, Line | Rectangle | Circle | Arc | CenterPointArc | TangentArc | Spline | Point | Slot | Polygon)
    }

    /// Shift while drawing: only the grid applies, nothing is inferred or constrained. The
    /// start of a tangent arc is always picked on a curve.
    pub fn draws_free(&self) -> bool {
        self.shift_held && self.tool_draws() && !(self.tool == SketchTool::TangentArc && self.chain_last_idx.is_none())
    }

    fn update_chain_arc(&mut self, raw_uv: DVec2) {
        let start = self.chain_last_idx.filter(|_| self.tool == SketchTool::Line);
        let Some((start, &at)) = start.and_then(|p| Some((p, self.sketch.points.get(p)?))) else {
            self.chain_arc = None;
            return;
        };
        let mut state = self.chain_arc.filter(|c| c.start == start).unwrap_or(ChainArc { start, left: false, arc: false });
        let d = (raw_uv - at).length();
        if d > self.view.px(1.5 * POINT_SNAP_PX) {
            state.left = true;
        } else if state.left && d <= self.view.px(POINT_SNAP_PX) && !self.leaving_directions(start).is_empty() {
            state.left = false;
            state.arc = !state.arc;
        }
        self.chain_arc = Some(state);
    }

    /// The next click ends a tangent arc that starts at `chain_last_idx`.
    pub fn drawing_tangent_arc(&self) -> bool {
        match self.tool {
            SketchTool::TangentArc => self.chain_last_idx.is_some(),
            SketchTool::Line => self.chain_arc.is_some_and(|c| c.arc && Some(c.start) == self.chain_last_idx),
            _ => false,
        }
    }

    /// Directions in which a tangent curve can leave point `p`, with the curve it continues:
    /// on from an end of a line / arc, both ways from a point on a curve.
    fn leaving_directions(&self, p: usize) -> Vec<(u32, DVec2)> {
        let pts = &self.sketch.points;
        let Some(&at) = pts.get(p) else { return Vec::new() };
        let mut out = Vec::new();
        let mut push = |id: u32, dir: DVec2| {
            if let Some(dir) = dir.try_normalize() {
                out.push((id, dir));
            }
        };
        for curve in &self.sketch.curves {
            let on_it = || {
                self.sketch.constraints.iter().any(|k| {
                    matches!(*k, SketchConstraint::PointOnCurve { pt_idx, curve_id } | SketchConstraint::Midpoint { pt_idx, curve_id }
                        if pt_idx == p && curve_id == curve.id())
                })
            };
            match *curve {
                SketchCurve::Line { id, start_idx, end_idx } => {
                    let (Some(&a), Some(&b)) = (pts.get(start_idx), pts.get(end_idx)) else { continue };
                    if p == start_idx {
                        push(id, a - b);
                    } else if p == end_idx {
                        push(id, b - a);
                    } else if on_it() {
                        push(id, b - a);
                        push(id, a - b);
                    }
                }
                SketchCurve::Arc { id, center_idx, start_idx, end_idx, ccw } => {
                    let Some(&c) = pts.get(center_idx) else { continue };
                    let along = if ccw { (at - c).perp() } else { -(at - c).perp() };
                    if p == start_idx {
                        push(id, -along);
                    } else if p == end_idx {
                        push(id, along);
                    } else if on_it() {
                        push(id, along);
                        push(id, -along);
                    }
                }
                // An arc starts where the drawn curve ends; splines are left by a Tangent constraint.
                SketchCurve::Spline { .. } => {}
                SketchCurve::Circle { id, center_idx, .. } => {
                    if let Some(&c) = pts.get(center_idx).filter(|_| on_it()) {
                        push(id, (at - c).perp());
                        push(id, -(at - c).perp());
                    }
                }
            }
        }
        out
    }

    /// The arc from `chain_last_idx` to `end`, tangent to the curve there: that curve, the
    /// centre and the direction. `None` straight ahead (that is a line) or without a curve.
    fn tangent_arc_to(&self, end: DVec2) -> Option<(u32, DVec2, bool)> {
        let p = self.chain_last_idx?;
        let start = *self.sketch.points.get(p)?;
        let v = end - start;
        let (id, dir) = self.leaving_directions(p).into_iter().max_by(|a, b| a.1.dot(v).total_cmp(&b.1.dot(v)))?;
        // Centre on the normal at the start, equally far from both ends.
        let n = dir.perp();
        let side = n.dot(v);
        if side.abs() < 1e-4 * v.length() || v.length() < 1e-6 {
            return None;
        }
        let s = v.length_squared() / (2.0 * side);
        Some((id, start + n * s, s > 0.0))
    }

    fn commit_tangent_arc(&mut self, uv: DVec2) -> bool {
        let Some((prev, &start)) = self.chain_last_idx.and_then(|p| Some((p, self.sketch.points.get(p)?))) else { return false };
        if (uv - start).length() <= 0.1 || self.tangent_arc_to(uv).is_none() {
            return false;
        }
        let known = self.sketch.points.len();
        let end = self.alloc_or_snap_point(uv);
        let Some((from, center, ccw)) = self.tangent_arc_to(self.sketch.points[end]).filter(|_| end != prev) else { return false };
        self.push_undo();
        let center_idx = self.sketch.points.len();
        self.sketch.points.push(center);
        let id = self.sketch.alloc_curve_id();
        self.sketch.curves.push(SketchCurve::Arc { id, center_idx, start_idx: prev, end_idx: end, ccw });
        if self.construction_mode {
            self.sketch.construction_curves.push(id);
        }
        self.add_inferred_tangent(Some(TangentHint { curve_id: from, at_point: prev }), id, &[prev]);
        self.chain_last_idx = (end >= known).then_some(end);
        self.clear_woken_context();
        self.solve_sketch();
        self.refresh_loops();
        true
    }

    /// Follows the cursor round the centre, so an arc can go either way and past 180 degrees.
    fn update_arc_sweep(&mut self) {
        let Some((pc, ps)) = self.center_arc_start() else {
            self.arc_sweep = None;
            return;
        };
        let Some(dir) = self.cursor_uv.and_then(|(uv, _)| (uv - pc).try_normalize()) else { return };
        let (last, sweep) = self.arc_sweep.unwrap_or(((ps - pc).to_angle(), 0.0));
        let step = DVec2::from_angle(last).angle_to(dir);
        self.arc_sweep = Some((dir.to_angle(), (sweep + step) % std::f64::consts::TAU));
    }

    /// Centre and start point of the centerpoint arc whose end is being placed.
    fn center_arc_start(&self) -> Option<(DVec2, DVec2)> {
        let (c, s) = self.arc_state.filter(|_| self.tool == SketchTool::CenterPointArc)?;
        Some((*self.sketch.points.get(c)?, *self.sketch.points.get(s)?))
    }

    /// End point (on the circle) and direction of the centerpoint arc for the cursor at `uv`.
    fn center_arc_end(&self, pc: DVec2, ps: DVec2, uv: DVec2) -> (DVec2, bool) {
        let end = pc + (uv - pc).try_normalize().unwrap_or(DVec2::X) * (ps - pc).length();
        (end, self.arc_sweep.map_or((ps - pc).perp_dot(end - pc), |(_, sweep)| sweep) >= 0.0)
    }

    /// A line drawn up to, or past, an arc / circle it does not start on: when it runs within
    /// the snap radius of tangency, it snaps onto the exact tangent from its start. Near the
    /// touch point the end lands on it; past it the end stays on the tangent line. Ending on an
    /// arc's end point keeps that snap, and only a line whose start is still free turns tangent.
    fn infer_tangent_touch(&mut self, raw_uv: DVec2, snap_radius: f64) {
        if self.tool != SketchTool::Line || self.is_dragging() || self.hovered_constraint.is_some() {
            return;
        }
        let Some(p) = self.chain_last_idx else { return };
        let Some(&start) = self.sketch.points.get(p) else { return };
        if (raw_uv - start).length() < self.view.px(WAKE_PX) {
            return;
        }
        let snap = self.last_snap.as_ref().map(|s| s.kind.clone());
        if let Some(SnapKind::Endpoint(end)) = snap {
            let Some(&at) = self.sketch.points.get(end) else { return };
            if end == p || !self.point_is_free(p) {
                return;
            }
            let dir = (at - start).normalize_or_zero();
            let max_sin = TANGENT_INFER_DEG.to_radians().sin();
            self.tangent_hint = self
                .tangent_candidates(end)
                .into_iter()
                .map(|(curve_id, c)| (dir.dot((at - c).normalize_or_zero()).abs(), curve_id))
                .filter(|(sin, _)| *sin <= max_sin)
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, curve_id)| TangentHint { curve_id, at_point: p });
            return;
        }
        let own: Vec<u32> = self.tangent_candidates(p).into_iter().map(|(id, _)| id).collect();
        // (miss distance, curve, touch point)
        let mut best: Option<(f64, u32, DVec2)> = None;
        for curve in self.sketch.curves.iter().filter(|c| !own.contains(&c.id())) {
            let free_snap = match snap {
                None | Some(SnapKind::Grid | SnapKind::HorizontalGuide | SnapKind::VerticalGuide) => true,
                Some(SnapKind::OnCurve(id) | SnapKind::Quadrant(id)) => id == curve.id(),
                _ => false,
            };
            let (Some(c), Some(r)) = (curve.center_idx().and_then(|i| self.sketch.points.get(i)), curve.radius(&self.sketch.points)) else { continue };
            let to = *c - start;
            let d = to.length();
            if !free_snap || d <= r * (1.0 + 1e-6) || r < 1e-6 {
                continue;
            }
            // Tangent from `start`: length t, at angle asin(r / d) to the line to the centre.
            let (t, phi) = ((d * d - r * r).sqrt(), (r / d).asin());
            for side in [phi, -phi] {
                let dir = DVec2::from_angle(side).rotate(to / d);
                let touch = start + dir * t;
                let along = (raw_uv - start).dot(dir);
                let miss = if along < t { (raw_uv - touch).length() } else { dir.perp_dot(raw_uv - start).abs() };
                // Only where the arc really is.
                let on_arc = curve_closest_point(curve, &self.sketch.points, touch).is_some_and(|(e, _)| e < 1e-6 * (1.0 + r));
                if on_arc && miss <= snap_radius * 1.5 && best.is_none_or(|b| miss < b.0) {
                    best = Some((miss, curve.id(), touch));
                }
            }
        }
        let Some((_, curve_id, touch)) = best else { return };
        let dir = (touch - start).normalize_or_zero();
        let (kind, pos) = if (raw_uv - touch).length() <= snap_radius * 1.5 {
            (SnapKind::TangentPoint(curve_id), touch)
        } else {
            (SnapKind::Tangent(curve_id), start + dir * (raw_uv - start).dot(dir))
        };
        self.tangent_hint = Some(TangentHint { curve_id, at_point: p });
        self.set_tangent_snap(kind, pos, (start, pos));
    }

    /// The next point of a spline. Its last point again ends it; its first one closes it, smoothly
    /// or (with Shift) with a corner.
    fn add_spline_point(&mut self, uv: DVec2) -> bool {
        let p = self.alloc_or_snap_point(uv);
        let n = self.spline_pts.len();
        let Some(&last) = self.spline_pts.last() else {
            self.spline_pts.push(p);
            self.chain_last_idx = Some(p);
            return false;
        };
        if p == last {
            self.spline_pts.clear();
            self.chain_last_idx = None;
            return n > 1;
        }
        self.push_undo();
        let first = self.spline_pts[0];
        let closes = p == first && n > 2;
        let smooth = closes && !self.shift_held;
        let id = self.sketch.alloc_curve_id();
        let before_idx = if n > 1 { self.spline_pts[n - 2] } else { last };
        let after_idx = if smooth { self.spline_pts[1] } else { p };
        // The spans next to the new one bend with it.
        let (second, one_but_last) = (self.spline_pts.get(1).copied(), before_idx);
        for c in &mut self.sketch.curves {
            if let SketchCurve::Spline { before_idx, start_idx, end_idx, after_idx, .. } = c {
                if n > 1 && *start_idx == one_but_last && *end_idx == last && *after_idx == last {
                    *after_idx = p;
                }
                if smooth && *start_idx == first && Some(*end_idx) == second && *before_idx == first {
                    *before_idx = last;
                }
            }
        }
        self.sketch.curves.push(SketchCurve::Spline { id, before_idx, start_idx: last, end_idx: p, after_idx });
        if self.construction_mode {
            self.sketch.construction_curves.push(id);
        }
        if closes {
            self.spline_pts.clear();
            self.chain_last_idx = None;
        } else {
            self.spline_pts.push(p);
            self.chain_last_idx = Some(p);
        }
        self.clear_woken_context();
        self.refresh_loops();
        true
    }

    /// No curve other than the one being drawn, and no constraint, uses point `p`.
    fn point_is_free(&self, p: usize) -> bool {
        let uses = |c: &SketchCurve| c.points_used().any(|i| i == p);
        !self.sketch.curves.iter().any(uses)
            && !self.sketch.constraints.iter().any(|k| constraint_entities(k).1.contains(&p))
    }

    fn set_tangent_snap(&mut self, kind: SnapKind, pos: DVec2, guide: (DVec2, DVec2)) {
        self.cursor_uv = Some((pos, true));
        self.active_snap = Some(kind.clone());
        self.last_snap = Some(SnapResult { kind, pos });
        self.inference_lines = vec![guide];
        self.last_snap_ref_point = None;
        self.last_snap_h_ref = None;
        self.last_snap_v_ref = None;
    }

    /// Arcs / circles a new curve starting at point `p` can be tangent to, with their centre:
    /// arcs ending at `p`, and arcs / circles `p` lies on (`PointOnCurve`).
    fn tangent_candidates(&self, p: usize) -> Vec<(u32, DVec2)> {
        let pts = &self.sketch.points;
        let mut out: Vec<(u32, DVec2)> = Vec::new();
        let mut push = |curve: &SketchCurve| {
            if let Some(c) = curve.center_idx()
                && c != p
                && let Some(&cp) = pts.get(c)
                && !out.iter().any(|(id, _)| *id == curve.id())
            {
                out.push((curve.id(), cp));
            }
        };
        for curve in &self.sketch.curves {
            if let SketchCurve::Arc { start_idx, end_idx, .. } = *curve
                && (start_idx == p || end_idx == p)
            {
                push(curve);
            }
        }
        for k in &self.sketch.constraints {
            if let SketchConstraint::PointOnCurve { pt_idx, curve_id } = *k
                && pt_idx == p
                && let Some(curve) = self.sketch.curves.iter().find(|c| c.id() == curve_id)
                && matches!(curve, SketchCurve::Arc { .. } | SketchCurve::Circle { .. })
            {
                push(curve);
            }
        }
        out
    }

    /// Tangent inference on top of the free-cursor snaps (grid / H-V guides; a
    /// point or curve snap wins): a line drawn from an arc end point / a point on a circle,
    /// or a 3-point arc whose first or second point is one, within [`TANGENT_INFER_DEG`] of
    /// tangency snaps exactly tangent and records [`TangentHint`].
    fn infer_tangent(&mut self, raw_uv: DVec2) {
        if self.is_dragging()
            || !matches!(
                self.last_snap.as_ref().map(|s| &s.kind),
                None | Some(SnapKind::Grid | SnapKind::HorizontalGuide | SnapKind::VerticalGuide)
            )
            || self.hovered_constraint.is_some()
        {
            return;
        }
        let max_sin = TANGENT_INFER_DEG.to_radians().sin();
        let min_len = self.view.px(WAKE_PX);
        // (sin of the angle off tangency, hint, snapped position, inference line)
        type Cand = (f64, TangentHint, DVec2, (DVec2, DVec2));
        let mut best: Option<Cand> = None;
        let mut consider = |cand: Cand| {
            if cand.0 <= max_sin && best.as_ref().is_none_or(|b| cand.0 < b.0) {
                best = Some(cand);
            }
        };
        match self.tool {
            SketchTool::Line => {
                let Some(p) = self.chain_last_idx else { return };
                let Some(&start) = self.sketch.points.get(p) else { return };
                let d = raw_uv - start;
                if d.length() < min_len {
                    return;
                }
                for (curve_id, center) in self.tangent_candidates(p) {
                    let radial = start - center;
                    if radial.length() < 1e-9 {
                        continue;
                    }
                    let n = radial.normalize();
                    let t = n.perp();
                    let pos = start + t * d.dot(t);
                    consider((d.normalize().dot(n).abs(), TangentHint { curve_id, at_point: p }, pos, (start, pos)));
                }
            }
            SketchTool::Arc => {
                let Some((p1, p2)) = self.arc_state.filter(|&(_, p2)| p2 != usize::MAX) else { return };
                let (Some(&a), Some(&b)) = (self.sketch.points.get(p1), self.sketch.points.get(p2)) else { return };
                if (raw_uv - a).length() < min_len || (raw_uv - b).length() < min_len {
                    return;
                }
                // Centre of the arc being drawn (through a, b and the cursor).
                let (c_cur, _) = compute_circumcenter_and_ccw(a, b, raw_uv);
                if !c_cur.is_finite() {
                    return;
                }
                for (p, at, other) in [(p1, a, b), (p2, b, a)] {
                    let r_cur = at - c_cur;
                    if r_cur.length() < 1e-9 {
                        continue;
                    }
                    for (curve_id, center) in self.tangent_candidates(p) {
                        let radial = at - center;
                        if radial.length() < 1e-9 {
                            continue;
                        }
                        let n = radial.normalize();
                        // Tangent at `at` <=> the new centre lies on the radial line there:
                        // c = at + s n with |c - other| = |s|.
                        let q = at - other;
                        let denom = 2.0 * n.dot(q);
                        if denom.abs() < 1e-9 {
                            continue;
                        }
                        let s = -q.length_squared() / denom;
                        let c = at + n * s;
                        let r = s.abs();
                        let dir = raw_uv - c;
                        if r < 1e-6 || dir.length() < 1e-9 {
                            continue;
                        }
                        let pos = c + dir.normalize() * r;
                        let sin = r_cur.normalize().perp_dot(n).abs();
                        let guide = (at, at + n.perp() * r.min(raw_uv.distance(at)));
                        consider((sin, TangentHint { curve_id, at_point: p }, pos, guide));
                    }
                }
            }
            _ => return,
        }
        if let Some((_, hint, pos, guide)) = best {
            self.tangent_hint = Some(hint);
            self.set_tangent_snap(SnapKind::Tangent(hint.curve_id), pos, guide);
        }
    }

    /// Adds the inferred `Tangent { new_curve, hint.curve_id }` when the hint belongs to one of
    /// `start_points` (the drawn curve's end points), unless an equal one exists.
    fn add_inferred_tangent(&mut self, hint: Option<TangentHint>, new_curve: u32, start_points: &[usize]) -> bool {
        let Some(h) = hint.filter(|h| start_points.contains(&h.at_point)) else { return false };
        let exists = self.sketch.constraints.iter().any(|k| {
            matches!(*k, SketchConstraint::Tangent { curve_a, curve_b }
                if (curve_a == new_curve && curve_b == h.curve_id) || (curve_a == h.curve_id && curve_b == new_curve))
        });
        if !exists {
            self.sketch.constraints.push(SketchConstraint::Tangent { curve_a: new_curve, curve_b: h.curve_id });
        }
        true
    }

    fn update_cursor_snaps(&mut self, raw_uv: DVec2, snap_radius_mm: f64) {
        self.refresh_view_from_radius(snap_radius_mm);
        self.view_from_hover = true;
        self.last_raw_uv = Some(raw_uv);
        self.inference_lines.clear();
        self.external_hover_lines.clear();
        self.hovered_point = None;
        self.hovered_curve = None;
        self.hovered_external = None;
        self.hovered_constraint = None;
        self.active_snap = None;
        self.last_snap = None;
        self.last_snap_ref_point = None;
        self.last_snap_ref_curve = None;
        self.last_snap_h_ref = None;
        self.last_snap_v_ref = None;

        if self.is_dragging() {
            self.cursor_uv = Some((raw_uv, false));
            return;
        }
        if self.draws_free() {
            let grid = self.snap_grid_mm.filter(|&s| s > 0.0);
            self.cursor_uv = Some((grid.map_or(raw_uv, |s| (raw_uv / s).round() * s), false));
            return;
        }

        // Wake on hover (screen-space radius)
        let wake_r = self.view.px(WAKE_PX);
        let wake_r2 = wake_r * wake_r;
        for (i, &pt) in self.sketch.points.iter().enumerate() {
            if (pt - raw_uv).length_squared() <= wake_r2 && !self.woken_points.contains(&i) {
                self.woken_points.push(i);
            }
        }
        for curve in &self.sketch.curves {
            if let Some((d, _)) = curve_closest_point(curve, &self.sketch.points, raw_uv)
                && d <= wake_r {
                    let cid = curve.id();
                    if !self.woken_curves.contains(&cid) {
                        self.woken_curves.push(cid);
                    }
                    match *curve {
                        SketchCurve::Line { start_idx, end_idx, .. } => {
                            for p in [start_idx, end_idx] {
                                if p < self.sketch.points.len() && !self.woken_points.contains(&p) {
                                    self.woken_points.push(p);
                                }
                            }
                        }
                        SketchCurve::Spline { start_idx, end_idx, .. } => {
                            for p in [start_idx, end_idx] {
                                if p < self.sketch.points.len() && !self.woken_points.contains(&p) {
                                    self.woken_points.push(p);
                                }
                            }
                        }
                        SketchCurve::Circle { center_idx, .. } => {
                            if center_idx < self.sketch.points.len() && !self.woken_points.contains(&center_idx) {
                                self.woken_points.push(center_idx);
                            }
                        }
                        SketchCurve::Arc { center_idx, start_idx, end_idx, .. } => {
                            for p in [center_idx, start_idx, end_idx] {
                                if p < self.sketch.points.len() && !self.woken_points.contains(&p) {
                                    self.woken_points.push(p);
                                }
                            }
                        }
                    }
                }
        }

        // 1. Constraint badges (screen-fixed size, beside their entity). Visibility follows the
        //    renderer's rule; the host entity stays sticky while the cursor moves onto a badge.
        //    Only Select (no constraint tool) and Trim hover them.
        self.update_badge_sticky(raw_uv);
        let pick_mode = self.constraint_pick_mode();
        let badge_hit = if !matches!(pick_mode, ConstraintPickMode::All | ConstraintPickMode::BadgesOnly) {
            None
        } else {
            let vis = BadgeVisibility {
                show_all: self.show_all_constraints,
                hovered_curve: self.badge_sticky.0,
                hovered_point: self.badge_sticky.1,
                selected_curves: &self.selected_curves,
                selected_points: &self.selected_points,
                hovered_constraint: self.badge_sticky_constraint,
                selected_constraints: &self.selected_constraints,
            };
            pick_visible_constraint_badge(&self.sketch, raw_uv, self.view.overlay_pt_scale, &vis)
        };
        if let Some(ci) = badge_hit {
            self.hovered_constraint = Some(ci);
            self.badge_sticky_constraint = Some(ci);
            self.hovered_curve = self.badge_sticky.0;
            self.hovered_point = self.badge_sticky.1;
            self.cursor_uv = Some((raw_uv, false));
            return;
        }
        self.badge_sticky_constraint = None;
        self.hovered_constraint = match pick_mode {
            // Same hit shape as the drawn dimension (`sketch_render`): one implementation.
            ConstraintPickMode::All => pick_sketch_dimension_2d(&self.sketch, raw_uv, self.view.px(CURVE_SNAP_PX)),
            ConstraintPickMode::DimensionLabels => self.dimension_label_under(raw_uv),
            ConstraintPickMode::BadgesOnly | ConstraintPickMode::None => None,
        };

        // 2. Geometry snaps ranked by screen distance + small priority bias.
        if let Some(mut c) = self.best_snap_candidate(raw_uv) {
            // Along an axis of the sketch, or any level or upright line, the grid still counts.
            // It is a line of the sketch once something was drawn on it.
            match (&c.class, &c.external) {
                (SnapClass::PlaneAxis, Some(ExternalRefEntity::Line { p0, p1, .. })) => c.pos = self.grid_along(c.pos, *p0, *p1),
                (SnapClass::OnCurve, _) => c.pos = self.grid_on_curve(c.curve, c.pos),
                _ => {}
            }
            self.cursor_uv = Some((c.pos, true));
            self.active_snap = Some(c.kind.clone());
            self.last_snap = Some(SnapResult { kind: c.kind.clone(), pos: c.pos });
            match c.class {
                SnapClass::Endpoint | SnapClass::Center => {
                    self.hovered_point = c.point;
                    self.last_snap_ref_point = c.point;
                    if let Some(i) = c.point {
                        self.last_snap_ref_curve =
                            self.sketch.curves.iter().find(|cv| cv.center_idx() == Some(i)).map(|cv| cv.id());
                    }
                }
                SnapClass::OnCurve | SnapClass::Midpoint | SnapClass::Quadrant => self.hovered_curve = c.curve,
                SnapClass::ExternalPoint | SnapClass::ExternalCurve | SnapClass::PlaneAxis => {
                    if let Some(e) = c.external {
                        self.external_hover_lines = self.external_refs.hover_preview_lines(&e);
                        self.hovered_external = Some(e);
                    }
                }
                SnapClass::Origin => {}
            }
            if self.hovered_curve.is_some() || self.hovered_point.is_some() {
                self.badge_sticky = (self.hovered_curve, self.hovered_point);
            }
            return;
        }

        let (mut uv, mut sx, mut sy) = (raw_uv, false, false);
        if self.snap_hv {
            let tol = self.view.px(INFERENCE_SNAP_PX);
            let mut anchors: Vec<(Option<usize>, DVec2)> = Vec::new();

            if let Some(i) = self.chain_last_idx.or(self.circle_center_idx)
                && let Some(&p) = self.sketch.points.get(i)
            {
                anchors.push((Some(i), p));
            }
            if let Some((c, s)) = self.arc_state {
                if let Some(&p) = self.sketch.points.get(c) {
                    anchors.push((Some(c), p));
                }
                if s != usize::MAX && let Some(&p) = self.sketch.points.get(s) {
                    anchors.push((Some(s), p));
                }
            }
            if let Some(p) = self.rect_start_uv {
                anchors.push((None, p));
            }

            // Origin / index 0
            if !self.sketch.points.is_empty() {
                if !anchors.iter().any(|(idx, _)| *idx == Some(0)) {
                    anchors.push((Some(0), self.sketch.points[0]));
                }
            } else if !anchors.iter().any(|(_, p)| p.length_squared() < 1e-6) {
                anchors.push((None, DVec2::ZERO));
            }

            // Restrict remote inferences to woken entities only!
            for &w_idx in &self.woken_points {
                if w_idx < self.sketch.points.len() && !anchors.iter().any(|(idx, _)| *idx == Some(w_idx)) {
                    anchors.push((Some(w_idx), self.sketch.points[w_idx]));
                }
            }

            let mut h_ref = None;
            let mut v_ref = None;

            for (ref_pt_opt, a) in anchors {
                if !sy && (raw_uv.y - a.y).abs() < tol {
                    uv.y = a.y;
                    sy = true;
                    self.inference_lines.push((a, uv));
                    self.active_snap = Some(SnapKind::HorizontalGuide);
                    self.last_snap = Some(SnapResult { kind: SnapKind::HorizontalGuide, pos: uv });
                    h_ref = ref_pt_opt;
                }
                if !sx && (raw_uv.x - a.x).abs() < tol {
                    uv.x = a.x;
                    sx = true;
                    self.inference_lines.push((a, uv));
                    self.active_snap = Some(SnapKind::VerticalGuide);
                    self.last_snap = Some(SnapResult { kind: SnapKind::VerticalGuide, pos: uv });
                    v_ref = ref_pt_opt;
                }
            }
            self.last_snap_h_ref = h_ref;
            self.last_snap_v_ref = v_ref;
            self.last_snap_ref_point = h_ref.or(v_ref);
        }
        if !sx && !sy
            && let Some((c, pt)) = self
                .sketch
                .curves
                .iter()
                .filter_map(|c| curve_closest_point(c, &self.sketch.points, raw_uv).map(|(d, p)| (d, c, p)))
                .filter(|(d, ..)| *d <= self.view.px(CURVE_SNAP_PX))
                .min_by(|a, b| a.0.total_cmp(&b.0))
                .map(|(_, c, p)| (c, p))
        {
            let pt = self.grid_on_curve(Some(c.id()), pt);
            self.cursor_uv = Some((pt, true));
            self.active_snap = Some(SnapKind::OnCurve(c.id()));
            self.last_snap = Some(SnapResult { kind: SnapKind::OnCurve(c.id()), pos: pt });
            self.hovered_curve = Some(c.id());
            return;
        }
        if let Some(s) = self.snap_grid_mm.filter(|&s| s > 0.0) {
            if !sx {
                uv.x = (uv.x / s).round() * s;
            }
            if !sy {
                uv.y = (uv.y / s).round() * s;
            }
            if self.active_snap.is_none() && (uv - raw_uv).length_squared() > 1e-9 {
                self.active_snap = Some(SnapKind::Grid);
                self.last_snap = Some(SnapResult { kind: SnapKind::Grid, pos: uv });
            }
        }
        self.cursor_uv = Some((uv, self.active_snap.is_some()));
    }

    pub fn alloc_or_snap_point(&mut self, uv: DVec2) -> usize {
        if let Some(snap) = self.last_snap.take() {
            match snap.kind {
                SnapKind::Endpoint(idx) | SnapKind::Center(idx) => idx,
                SnapKind::Midpoint(curve_id) => {
                    let pt_idx = self.sketch.points.len();
                    self.sketch.points.push(snap.pos);
                    self.sketch.constraints.push(SketchConstraint::Midpoint { pt_idx, curve_id });
                    pt_idx
                }
                SnapKind::OnCurve(curve_id) | SnapKind::Quadrant(curve_id) | SnapKind::TangentPoint(curve_id) => {
                    let pt_idx = self.sketch.points.len();
                    self.sketch.points.push(snap.pos);
                    self.sketch.constraints.push(SketchConstraint::PointOnCurve { pt_idx, curve_id });
                    pt_idx
                }
                SnapKind::ExternalPoint(ref ent) => {
                    match self.materialize_external_ref(ent, true) {
                        MaterializedRef::Point(p_ext) => {
                            let pt_idx = self.sketch.points.len();
                            self.sketch.points.push(snap.pos);
                            self.sketch.constraints.push(SketchConstraint::Coincident { p0: pt_idx, p1: p_ext });
                            pt_idx
                        }
                        MaterializedRef::Curve(cid) => {
                            let pt_idx = self.sketch.points.len();
                            self.sketch.points.push(snap.pos);
                            self.sketch.constraints.push(SketchConstraint::PointOnCurve { pt_idx, curve_id: cid });
                            pt_idx
                        }
                    }
                }
                SnapKind::ExternalCurve(ref ent) => {
                    let cid = match self.materialize_external_ref(ent, true) {
                        MaterializedRef::Curve(id) => id,
                        MaterializedRef::Point(_) => {
                            let pt_idx = self.sketch.points.len();
                            self.sketch.points.push(snap.pos);
                            return pt_idx;
                        }
                    };
                    let pt_idx = self.sketch.points.len();
                    self.sketch.points.push(snap.pos);
                    self.sketch.constraints.push(SketchConstraint::PointOnCurve { pt_idx, curve_id: cid });
                    pt_idx
                }
                SnapKind::PlaneAxis => {
                    let ext_opt = self.hovered_external.clone();
                    if let Some(ext) = ext_opt {
                        let cid = match self.materialize_external_ref(&ext, true) {
                            MaterializedRef::Curve(id) => id,
                            MaterializedRef::Point(p) => return p,
                        };
                        let pt_idx = self.sketch.points.len();
                        self.sketch.points.push(snap.pos);
                        self.sketch.constraints.push(SketchConstraint::PointOnCurve { pt_idx, curve_id: cid });
                        pt_idx
                    } else {
                        let pt_idx = self.sketch.points.len();
                        self.sketch.points.push(snap.pos);
                        pt_idx
                    }
                }
                SnapKind::Origin => {
                    let pt_idx = match self.sketch.points.iter().position(|&p| p.length_squared() < 1e-6) {
                        Some(pos) => pos,
                        None => {
                            self.sketch.points.push(DVec2::ZERO);
                            self.sketch.points.len() - 1
                        }
                    };
                    // Snapping to the origin makes the point coincident with it (the same
                    // constraint the Coincident-to-origin command adds), so it stays there.
                    if !is_point_fixed(pt_idx, &self.sketch.curves, &self.sketch.constraints) {
                        self.sketch.points[pt_idx] = DVec2::ZERO;
                        self.sketch.constraints.push(SketchConstraint::FixPoint { pt_idx, target_uv: DVec2::ZERO });
                    }
                    pt_idx
                }
                SnapKind::HorizontalGuide => {
                    let pt_idx = self.sketch.points.len();
                    let pos = DVec2::new(uv.x, snap.pos.y);
                    self.sketch.points.push(pos);
                    if let Some(ref_pt) = self.last_snap_ref_point.or(self.last_snap_h_ref)
                        && ref_pt != pt_idx && (pos.y - self.sketch.points[ref_pt].y).abs() < 1e-3
                        && !self.sketch.constraints.iter().any(|c| match *c {
                            SketchConstraint::Horizontal { p0, p1 } => (p0 == ref_pt && p1 == pt_idx) || (p0 == pt_idx && p1 == ref_pt),
                            _ => false,
                        }) {
                            self.sketch.constraints.push(SketchConstraint::Horizontal { p0: ref_pt, p1: pt_idx });
                        }
                    if let Some(v_pt) = self.last_snap_v_ref
                        && v_pt != pt_idx && (pos.x - self.sketch.points[v_pt].x).abs() < 1e-3
                        && !self.sketch.constraints.iter().any(|c| match *c {
                            SketchConstraint::Vertical { p0, p1 } => (p0 == v_pt && p1 == pt_idx) || (p0 == pt_idx && p1 == v_pt),
                            _ => false,
                        }) {
                            self.sketch.constraints.push(SketchConstraint::Vertical { p0: v_pt, p1: pt_idx });
                        }
                    self.last_snap_ref_point = None;
                    self.last_snap_h_ref = None;
                    self.last_snap_v_ref = None;
                    pt_idx
                }
                SnapKind::VerticalGuide => {
                    let pt_idx = self.sketch.points.len();
                    let pos = DVec2::new(snap.pos.x, uv.y);
                    self.sketch.points.push(pos);
                    if let Some(ref_pt) = self.last_snap_ref_point.or(self.last_snap_v_ref)
                        && ref_pt != pt_idx && (pos.x - self.sketch.points[ref_pt].x).abs() < 1e-3
                        && !self.sketch.constraints.iter().any(|c| match *c {
                            SketchConstraint::Vertical { p0, p1 } => (p0 == ref_pt && p1 == pt_idx) || (p0 == pt_idx && p1 == ref_pt),
                            _ => false,
                        }) {
                            self.sketch.constraints.push(SketchConstraint::Vertical { p0: ref_pt, p1: pt_idx });
                        }
                    if let Some(h_pt) = self.last_snap_h_ref
                        && h_pt != pt_idx && (pos.y - self.sketch.points[h_pt].y).abs() < 1e-3
                        && !self.sketch.constraints.iter().any(|c| match *c {
                            SketchConstraint::Horizontal { p0, p1 } => (p0 == h_pt && p1 == pt_idx) || (p0 == pt_idx && p1 == h_pt),
                            _ => false,
                        }) {
                            self.sketch.constraints.push(SketchConstraint::Horizontal { p0: h_pt, p1: pt_idx });
                        }
                    self.last_snap_ref_point = None;
                    self.last_snap_h_ref = None;
                    self.last_snap_v_ref = None;
                    pt_idx
                }
                _ => {
                    let pt_idx = self.sketch.points.len();
                    self.sketch.points.push(snap.pos);
                    pt_idx
                }
            }
        } else {
            let own = self.chain_last_idx.filter(|_| self.draws_free());
            if let Some(idx) = self.pick_point_at(uv, 1e-3).filter(|&i| !self.draws_free() || own == Some(i)) {
                return idx;
            }
            let pt_idx = self.sketch.points.len();
            self.sketch.points.push(uv);
            pt_idx
        }
    }

    pub fn project_external_entity_into_sketch(&mut self, ent: &ExternalRefEntity) -> MaterializedRef {
        self.materialize_external_ref(ent, false)
    }

    pub fn project_external_entity_into_sketch_as_construction(&mut self, ent: &ExternalRefEntity) -> MaterializedRef {
        self.materialize_external_ref(ent, true)
    }

    /// Hover an upstream entity picked on the 3D geometry itself (part edge / vertex /
    /// cylinder face, upstream sketch curve), wherever its projection lies in the sketch plane.
    /// Local sketch geometry under the cursor keeps priority. The next click that projects
    /// references (Use/Project, Select, constraints, Smart Dimension) uses this entity.
    /// Returns `true` when the source is a projectable upstream entity and is now hovered.
    pub fn hover_external_source(&mut self, source: &ExternalRefSource) -> bool {
        self.external_refs.entity_for_source(source).is_some_and(|ent| self.hover_external_entity(ent))
    }

    fn hover_external_entity(&mut self, ent: ExternalRefEntity) -> bool {
        if self.is_dragging()
            || self.hovered_point.is_some()
            || self.hovered_curve.is_some()
            || self.hovered_constraint.is_some()
            || self.last_raw_uv.is_some_and(|uv| self.pick_local_entity(uv).is_some())
        {
            return false;
        }
        self.external_hover_lines = self.external_refs.hover_preview_lines(&ent);
        self.hovered_external = Some(ent);
        true
    }

    /// Projects the upstream entity identified by `source` (as picked in 3D) into the sketch
    /// as a reference, independent of the 2D cursor. `None` when it is not referencable
    /// (downstream, hidden, or not projectable onto this plane).
    pub fn project_external_source(&mut self, source: &ExternalRefSource) -> Option<MaterializedRef> {
        let ent = self.external_refs.entity_for_source(source)?;
        self.push_undo();
        let m = self.project_external_entity_into_sketch(&ent);
        self.refresh_loops();
        Some(m)
    }

    /// Creates (or reuses) the projected REFERENCE entity for an upstream entity: a fixed,
    /// construction-styled sketch entity bound to its source via `ExternalRefBinding`. The
    /// solver treats it as fixed input (FixCurve / FixPoint); the kernel refreshes its
    /// coordinates from upstream on every rebuild. Referencing the same source twice reuses it.
    fn materialize_external_ref(&mut self, ent: &ExternalRefEntity, _construction: bool) -> MaterializedRef {
        let source = ent.source().clone();
        let want = match ent {
            ExternalRefEntity::Point { .. } => RefKind::Point,
            ExternalRefEntity::Line { .. } => RefKind::Line,
            ExternalRefEntity::Circle { .. } => RefKind::Circle,
        };
        if let Some(existing) = self.find_reference(&source, want) {
            return existing;
        }

        match ent {
            ExternalRefEntity::Point { uv, .. } => {
                let p = self.sketch.points.len();
                self.sketch.points.push(*uv);
                self.sketch.constraints.push(SketchConstraint::FixPoint { pt_idx: p, target_uv: *uv });
                self.sketch.external_bindings.push(ExternalRefBinding {
                    source,
                    local_pt_indices: vec![p],
                    local_curve_id: None,
                    dangling: false,
                });
                MaterializedRef::Point(p)
            }
            ExternalRefEntity::Line { p0, p1, .. } => {
                let s = self.sketch.points.len();
                self.sketch.points.push(*p0);
                let e = self.sketch.points.len();
                self.sketch.points.push(*p1);
                let id = self.sketch.alloc_curve_id();
                self.sketch.curves.push(SketchCurve::Line { id, start_idx: s, end_idx: e });
                self.sketch.construction_curves.push(id);
                self.sketch.constraints.push(SketchConstraint::FixCurve { curve_id: id });
                self.sketch.external_bindings.push(ExternalRefBinding {
                    source,
                    local_pt_indices: vec![s, e],
                    local_curve_id: Some(id),
                    dangling: false,
                });
                MaterializedRef::Curve(id)
            }
            ExternalRefEntity::Circle { center, radius_mm, .. } => {
                let c = self.sketch.points.len();
                self.sketch.points.push(*center);
                let id = self.sketch.alloc_curve_id();
                self.sketch.curves.push(SketchCurve::Circle { id, center_idx: c, radius_mm: radius_mm.max(1e-3) });
                self.sketch.construction_curves.push(id);
                self.sketch.constraints.push(SketchConstraint::FixCurve { curve_id: id });
                self.sketch.external_bindings.push(ExternalRefBinding {
                    source,
                    local_pt_indices: vec![c],
                    local_curve_id: Some(id),
                    dangling: false,
                });
                MaterializedRef::Curve(id)
            }
        }
    }

    /// Existing live reference entity for `source` of the wanted kind.
    fn find_reference(&self, source: &ExternalRefSource, want: RefKind) -> Option<MaterializedRef> {
        for b in &self.sketch.external_bindings {
            if !b.source.same_entity(source) {
                continue;
            }
            let curve = b.local_curve_id.and_then(|cid| self.sketch.curves.iter().find(|c| c.id() == cid));
            match (want, curve) {
                (RefKind::Line, Some(SketchCurve::Line { id, .. })) | (RefKind::Circle, Some(SketchCurve::Circle { id, .. })) => {
                    return Some(MaterializedRef::Curve(*id));
                }
                (RefKind::Point, None) => {
                    if let Some(&p) = b.local_pt_indices.first()
                        && p < self.sketch.points.len()
                    {
                        return Some(MaterializedRef::Point(p));
                    }
                }
                _ => {}
            }
        }
        None
    }

    pub fn on_left_press(&mut self, raw_uv: DVec2, snap_radius_mm: f64) {
        self.ensure_view(snap_radius_mm);
        // Trim acts on click (release) only; acting on press too trimmed twice per click.
        if self.tool != SketchTool::Select || self.pending_constraint.is_some() {
            self.drag_state = DragState::None;
            return;
        }
        // A hovered glyph badge is clicked, never dragged.
        let hovered = self.hovered_constraint.and_then(|ci| self.sketch.constraints.get(ci).map(|c| (ci, c)));
        if let Some((ci, c)) = hovered {
            self.drag_state = if matches!(c, SketchConstraint::Dimension { .. }) && self.pick_local_entity(raw_uv).is_none() {
                self.selected_constraints = vec![ci];
                DragState::DimensionLabel { constraint_idx: ci, start_uv: raw_uv, moved: false }
            } else {
                DragState::None
            };
            if !matches!(c, SketchConstraint::Dimension { .. }) {
                return;
            }
            if !matches!(self.drag_state, DragState::None) {
                return;
            }
        }
        self.drag_state = match self.pick_local_entity(raw_uv) {
            Some(PickedEntity::Point(p)) if !is_point_fixed(p, &self.sketch.curves, &self.sketch.constraints)
                && !self.sketch.is_reference_point(p) =>
            {
                DragState::Point { pt_idx: p, start_uv: raw_uv, moved: false }
            }
            Some(PickedEntity::Curve(cid))
                if !is_curve_fixed(cid, &self.sketch.constraints) && !self.sketch.is_reference_curve(cid) =>
            {
                match self.sketch.curves.iter().find(|c| c.id() == cid).copied() {
                    Some(SketchCurve::Circle { id, center_idx, .. }) => DragState::CircleRadius {
                        curve_id: id,
                        center_idx,
                        start_uv: raw_uv,
                        moved: false,
                    },
                    Some(_) => DragState::CurveTranslate { curve_id: cid, last_uv: raw_uv, start_uv: raw_uv, moved: false },
                    None => DragState::None,
                }
            }
            // Empty space (nothing local, no reference, no badge / dimension): a drag becomes a
            // rectangle selection, a click without drag still clears the selection.
            None if hovered.is_none()
                && self.active_constraint_tool.is_none()
                && self.hovered_external.is_none()
                && pick_external_ref(raw_uv, self.view.px(POINT_SNAP_PX), &self.external_refs).is_none() =>
            {
                DragState::Box { start_uv: raw_uv, current_uv: raw_uv, moved: false, region: None }
            }
            _ => DragState::None,
        };
    }

    /// A rectangle selection is armed (press on empty space in Select).
    pub fn is_box_selecting(&self) -> bool {
        matches!(self.drag_state, DragState::Box { .. })
    }

    /// The armed rectangle selection became a drag.
    pub fn box_moved(&self) -> bool {
        matches!(self.drag_state, DragState::Box { moved: true, .. })
    }

    /// Sets the selection region of the armed box: the screen rectangle's corners on the sketch
    /// plane (a convex quad in uv) and whether it is a crossing (right -> left) selection.
    pub fn set_box_region(&mut self, quad_uv: [DVec2; 4], crossing: bool) {
        if let DragState::Box { region, .. } = &mut self.drag_state {
            *region = Some((quad_uv, crossing));
        }
    }

    /// Region of the armed box: the viewport's, else the uv rectangle (left -> right = window).
    pub fn box_region(&self) -> Option<([DVec2; 4], bool)> {
        let DragState::Box { start_uv: a, current_uv: b, region, .. } = self.drag_state else { return None };
        Some(region.unwrap_or_else(|| {
            let (lo, hi) = (a.min(b), a.max(b));
            ([lo, DVec2::new(hi.x, lo.y), hi, DVec2::new(lo.x, hi.y)], b.x < a.x)
        }))
    }

    /// Points and curves a region selects: window = completely inside, crossing = touched.
    pub fn region_hits(&self, quad_uv: &[DVec2; 4], crossing: bool) -> (Vec<usize>, Vec<u32>) {
        let points: Vec<usize> =
            (0..self.sketch.points.len()).filter(|&i| point_in_quad(self.sketch.points[i], quad_uv)).collect();
        let curves: Vec<u32> = self
            .sketch
            .curves
            .iter()
            .filter(|c| {
                let poly = c.sample_polyline(&self.sketch.points, 64);
                if poly.is_empty() {
                    return false;
                }
                if crossing {
                    poly.iter().any(|&p| point_in_quad(p, quad_uv))
                        || poly.windows(2).any(|w| (0..4).any(|k| segments_intersect(w[0], w[1], quad_uv[k], quad_uv[(k + 1) % 4])))
                } else {
                    poly.iter().all(|&p| point_in_quad(p, quad_uv))
                }
            })
            .map(|c| c.id())
            .collect();
        (points, curves)
    }

    /// Applies a rectangle selection with Part Studio modifier semantics (plain replaces,
    /// Shift adds, Ctrl toggles).
    pub fn select_in_region(&mut self, quad_uv: &[DVec2; 4], crossing: bool, combine: crate::box_select::SelectCombine) {
        let (points, curves) = self.region_hits(quad_uv, crossing);
        crate::box_select::combine_ids(&mut self.selected_points, &points, combine);
        crate::box_select::combine_ids(&mut self.selected_curves, &curves, combine);
        if combine == crate::box_select::SelectCombine::Replace {
            self.selected_constraints.clear();
        }
    }

    pub fn on_left_drag(&mut self, raw_uv: DVec2, snap_radius_mm: f64) -> bool {
        let drag_start = self.view.px(DRAG_START_PX);
        let should_push_undo = match &mut self.drag_state {
            DragState::None => return false,
            DragState::Box { start_uv, current_uv, moved, .. } => {
                *current_uv = raw_uv;
                if (*start_uv - raw_uv).length() > drag_start {
                    *moved = true;
                }
                return *moved;
            }
            DragState::Point { start_uv, moved, .. }
            | DragState::CircleRadius { start_uv, moved, .. }
            | DragState::CurveTranslate { start_uv, moved, .. }
            | DragState::DimensionLabel { start_uv, moved, .. } => {
                let _ = snap_radius_mm;
                if (*start_uv - raw_uv).length() > self.view.px(DRAG_START_PX) {
                    if !*moved {
                        *moved = true;
                        true
                    } else {
                        false
                    }
                } else if !*moved {
                    return false;
                } else {
                    false
                }
            }
        };

        if should_push_undo {
            self.push_undo();
        }

        match &mut self.drag_state {
            DragState::DimensionLabel { constraint_idx, .. } => {
                let ci = *constraint_idx;
                if let Some(SketchConstraint::Dimension { label_pos_uv, .. }) = self.sketch.constraints.get_mut(ci) {
                    *label_pos_uv = raw_uv;
                    return true;
                }
                false
            }
            DragState::Point { pt_idx, .. } => {
                inventia_math::solve_sketch_with_drag(
                    &mut self.sketch.points,
                    &mut self.sketch.curves,
                    &self.sketch.constraints,
                    &[(*pt_idx, raw_uv)],
                    36,
                );
                self.refresh_loops();
                true
            }
            DragState::CircleRadius { curve_id, center_idx, .. } => {
                let (cid, c) = (*curve_id, *center_idx);
                if c >= self.sketch.points.len()
                    || self.sketch.constraints.iter().any(|k| {
                        matches!(
                            *k,
                            SketchConstraint::Dimension {
                                kind: DimensionKind::Diameter { curve_id: id } | DimensionKind::Radius { curve_id: id },
                                ..
                            } if id == cid
                        )
                    })
                {
                    return false;
                }
                if let Some(SketchCurve::Circle { radius_mm, .. }) =
                    self.sketch.curves.iter_mut().find(|k| k.id() == cid)
                {
                    *radius_mm = (raw_uv - self.sketch.points[c]).length().max(0.2);
                }
                inventia_math::solve_sketch_constraints(
                    &mut self.sketch.points,
                    &mut self.sketch.curves,
                    &self.sketch.constraints,
                    20,
                );
                self.refresh_loops();
                true
            }
            DragState::CurveTranslate { curve_id, last_uv, .. } => {
                let (cid, d) = (*curve_id, raw_uv - *last_uv);
                *last_uv = raw_uv;
                let pts: Vec<usize> = match self.sketch.curves.iter().find(|c| c.id() == cid) {
                    Some(SketchCurve::Line { start_idx: s, end_idx: e, .. } | SketchCurve::Spline { start_idx: s, end_idx: e, .. }) => vec![*s, *e],
                    Some(SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, .. }) => vec![*c, *s, *e],
                    _ => vec![],
                };
                let drags: Vec<(usize, DVec2)> = pts
                    .into_iter()
                    .filter(|&p| p < self.sketch.points.len() && !is_point_fixed(p, &self.sketch.curves, &self.sketch.constraints))
                    .map(|p| (p, self.sketch.points[p] + d))
                    .collect();
                if drags.is_empty() {
                    return false;
                }
                inventia_math::solve_sketch_with_drag(
                    &mut self.sketch.points,
                    &mut self.sketch.curves,
                    &self.sketch.constraints,
                    &drags,
                    36,
                );
                self.refresh_loops();
                true
            }
            DragState::None | DragState::Box { .. } => unreachable!(),
        }
    }

    /// Forgets the press in progress (a long press that opened the hover list): its release
    /// neither drags nor clicks.
    pub fn abandon_press(&mut self) {
        self.drag_state = DragState::None;
    }

    pub fn on_left_release(&mut self, snap_radius_mm: f64) -> bool {
        match std::mem::replace(&mut self.drag_state, DragState::None) {
            DragState::Point { moved: true, .. }
            | DragState::CircleRadius { moved: true, .. }
            | DragState::CurveTranslate { moved: true, .. }
            | DragState::DimensionLabel { moved: true, .. } => {
                self.refresh_loops();
                true
            }
            state @ DragState::Box { moved: true, .. } => {
                self.drag_state = state;
                let region = self.box_region();
                self.drag_state = DragState::None;
                if let Some((quad, crossing)) = region {
                    let combine = crate::box_select::SelectCombine::from_modifiers(self.shift_held, self.ctrl_held);
                    self.select_in_region(&quad, crossing, combine);
                }
                true
            }
            _ => self.on_left_click(snap_radius_mm),
        }
    }

    /// Projects `ent` into the sketch, toggles it in the selection and runs what waits for it.
    fn select_external_entity(&mut self, ent: &ExternalRefEntity) {
        match self.project_external_entity_into_sketch_as_construction(ent) {
            MaterializedRef::Point(i) => toggle_vec(&mut self.selected_points, i),
            MaterializedRef::Curve(c) => {
                toggle_vec(&mut self.selected_curves, c);
                if self.tool == SketchTool::Mirror && self.selected_curves.len() >= 2 {
                    let _ = self.apply_mirror();
                    return;
                }
            }
        }
        self.refresh_loops();
        if let Some(k) = self.pending_constraint.or(self.active_constraint_tool) {
            let _ = self.trigger_constraint(k);
        }
    }

    pub fn on_left_click(&mut self, snap_radius_mm: f64) -> bool {
        let Some((uv, _)) = self.cursor_uv else {
            return false;
        };
        self.ensure_view(snap_radius_mm);
        let raw_uv = self.last_raw_uv.unwrap_or(uv);
        let ext_pick_r = self.view.px(POINT_SNAP_PX);

        if self.tool == SketchTool::UseProject {
            return if let Some(ent) = self
                .hovered_external
                .take()
                .or_else(|| pick_external_ref(raw_uv, ext_pick_r, &self.external_refs))
            {
                self.push_undo();
                self.project_external_entity_into_sketch(&ent);
                self.refresh_loops();
                true
            } else {
                false
            };
        }

        if (self.tool == SketchTool::Select || self.tool == SketchTool::Mirror || self.pending_constraint.is_some() || self.active_constraint_tool.is_some())
            && let Some(ent) = self.hovered_external.take()
        {
            self.select_external_entity(&ent);
            return true;
        }

        match self.tool {
            SketchTool::Select => {
                let picked = self.pick_local_entity(raw_uv);
                if let Some(ci) = self.hovered_constraint.filter(|&ci| ci < self.sketch.constraints.len()) {
                    if self.ctrl_held {
                        toggle_vec(&mut self.selected_constraints, ci);
                    } else {
                        self.selected_points.clear();
                        self.selected_curves.clear();
                        self.selected_constraints = vec![ci];
                    }
                } else if let Some(PickedEntity::Point(idx)) = picked {
                    toggle_vec(&mut self.selected_points, idx);
                } else if let Some(PickedEntity::Curve(id)) = picked {
                    toggle_vec(&mut self.selected_curves, id);
                } else if let Some(ent) = pick_external_ref(raw_uv, ext_pick_r, &self.external_refs) {
                    match self.project_external_entity_into_sketch_as_construction(&ent) {
                        MaterializedRef::Point(i) => toggle_vec(&mut self.selected_points, i),
                        MaterializedRef::Curve(c) => toggle_vec(&mut self.selected_curves, c),
                    }
                    self.refresh_loops();
                    if let Some(k) = self.pending_constraint.or(self.active_constraint_tool) {
                        let _ = self.trigger_constraint(k);
                    }
                    return true;
                } else {
                    self.selected_points.clear();
                    self.selected_curves.clear();
                    self.selected_constraints.clear();
                }

                if let Some(tool) = self.pending_constraint.or(self.active_constraint_tool) {
                    match tool {
                        ConstraintTool::Parallel => {
                            if self.selected_curves.len() >= 2 {
                                let _ = self.apply_parallel_cmd();
                                return true;
                            }
                        }
                        ConstraintTool::Midpoint => {
                            if (self.selected_points.len() == 1 && self.selected_curves.len() == 1)
                                || (self.selected_points.is_empty() && self.selected_curves.len() == 1)
                                || (self.selected_points.len() == 3 && self.selected_curves.is_empty())
                            {
                                let _ = self.apply_midpoint_cmd();
                                return true;
                            }
                        }
                        _ => {
                            let _ = self.trigger_constraint(tool);
                        }
                    }
                }
                false
            }
            SketchTool::Mirror => {
                if let Some(PickedEntity::Curve(id)) = self.pick_local_entity(raw_uv) {
                    toggle_vec(&mut self.selected_curves, id);
                    if self.selected_curves.len() >= 2 {
                        let _ = self.apply_mirror();
                        return true;
                    }
                }
                false
            }
            SketchTool::Point => {
                let pt_idx = self.alloc_or_snap_point(uv);
                self.push_undo();
                if !self.sketch.user_points.contains(&pt_idx) {
                    self.sketch.user_points.push(pt_idx);
                }
                self.clear_woken_context();
                self.refresh_loops();
                true
            }
            SketchTool::TangentArc if self.chain_last_idx.is_none() => {
                // Only where a curve gives the direction; the first click draws nothing.
                let on_curve = matches!(
                    self.last_snap.as_ref().map(|s| &s.kind),
                    Some(
                        SnapKind::Endpoint(_)
                            | SnapKind::OnCurve(_)
                            | SnapKind::Quadrant(_)
                            | SnapKind::Midpoint(_)
                            | SnapKind::ExternalCurve(_)
                            | SnapKind::PlaneAxis
                    )
                );
                if on_curve {
                    let start = self.alloc_or_snap_point(uv);
                    self.chain_last_idx = Some(start).filter(|&p| !self.leaving_directions(p).is_empty());
                }
                false
            }
            SketchTool::TangentArc => self.commit_tangent_arc(uv),
            SketchTool::Line if self.drawing_tangent_arc() => self.commit_tangent_arc(uv),
            SketchTool::Line => {
                let tangent = self.tangent_hint.take();
                let pt_idx = self.alloc_or_snap_point(uv);
                match self.chain_last_idx {
                    Some(prev) if prev != pt_idx => {
                        self.push_undo();
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Line { id, start_idx: prev, end_idx: pt_idx });
                        if self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        let p0_uv = self.sketch.points[prev];
                        let p1_uv = self.sketch.points[pt_idx];
                        if self.draws_free() {
                            // Shift: exactly as drawn, no constraint.
                        } else if (p1_uv.y - p0_uv.y).abs() < 1e-4 && (p1_uv.x - p0_uv.x).abs() > 1e-3 {
                            if !self.sketch.constraints.iter().any(|c| match *c {
                                SketchConstraint::Horizontal { p0, p1 } => (p0 == prev && p1 == pt_idx) || (p0 == pt_idx && p1 == prev),
                                _ => false,
                            }) {
                                self.sketch.constraints.push(SketchConstraint::Horizontal { p0: prev, p1: pt_idx });
                            }
                        } else if (p1_uv.x - p0_uv.x).abs() < 1e-4 && (p1_uv.y - p0_uv.y).abs() > 1e-3
                            && !self.sketch.constraints.iter().any(|c| match *c {
                                SketchConstraint::Vertical { p0, p1 } => (p0 == prev && p1 == pt_idx) || (p0 == pt_idx && p1 == prev),
                                _ => false,
                            }) {
                                self.sketch.constraints.push(SketchConstraint::Vertical { p0: prev, p1: pt_idx });
                            }
                        if self.add_inferred_tangent(tangent, id, &[prev]) {
                            self.solve_sketch();
                        }
                        let is_new = pt_idx >= self.sketch.points.len() - 1;
                        self.chain_last_idx = is_new.then_some(pt_idx);
                        self.clear_woken_context();
                        self.refresh_loops();
                        true
                    }
                    None => {
                        self.chain_last_idx = Some(pt_idx);
                        false
                    }
                    _ => false,
                }
            }
            SketchTool::Spline => self.add_spline_point(uv),
            SketchTool::Rectangle => match self.rect_start_uv.take() {
                Some(p0) if (uv.x - p0.x).abs() > 1e-3 && (uv.y - p0.y).abs() > 1e-3 => {
                    self.push_undo();
                    let s = self.find_or_insert_point(p0, 1e-3).0;
                    let e = self.alloc_or_snap_point(uv);
                    let p_c1 = DVec2::new(self.sketch.points[e].x, self.sketch.points[s].y);
                    let p_c3 = DVec2::new(self.sketch.points[s].x, self.sketch.points[e].y);
                    let c1 = self.find_or_insert_point(p_c1, 1e-3).0;
                    let c3 = self.find_or_insert_point(p_c3, 1e-3).0;
                    let pts = [s, c1, e, c3];
                    let ids = [
                        self.sketch.alloc_curve_id(),
                        self.sketch.alloc_curve_id(),
                        self.sketch.alloc_curve_id(),
                        self.sketch.alloc_curve_id(),
                    ];
                    self.sketch.curves.push(SketchCurve::Line { id: ids[0], start_idx: pts[0], end_idx: pts[1] });
                    self.sketch.curves.push(SketchCurve::Line { id: ids[1], start_idx: pts[1], end_idx: pts[2] });
                    self.sketch.curves.push(SketchCurve::Line { id: ids[2], start_idx: pts[2], end_idx: pts[3] });
                    self.sketch.curves.push(SketchCurve::Line { id: ids[3], start_idx: pts[3], end_idx: pts[0] });
                    if self.construction_mode {
                        self.sketch.construction_curves.extend(ids);
                    }
                    self.sketch.constraints.extend([
                        SketchConstraint::Horizontal { p0: pts[0], p1: pts[1] },
                        SketchConstraint::Vertical { p0: pts[1], p1: pts[2] },
                        SketchConstraint::Horizontal { p0: pts[2], p1: pts[3] },
                        SketchConstraint::Vertical { p0: pts[3], p1: pts[0] },
                    ]);
                    self.clear_woken_context();
                    self.refresh_loops();
                    true
                }
                _ => {
                    let s = self.alloc_or_snap_point(uv);
                    self.rect_start_uv = Some(self.sketch.points[s]);
                    false
                }
            },
            SketchTool::Circle => match self.circle_center_idx.take() {
                Some(c) if (uv - self.sketch.points[c]).length() > 0.1 => {
                    self.push_undo();
                    let id = self.sketch.alloc_curve_id();
                    let r = (uv - self.sketch.points[c]).length();
                    self.sketch.curves.push(SketchCurve::Circle { id, center_idx: c, radius_mm: r });
                    if self.construction_mode {
                        self.sketch.construction_curves.push(id);
                    }
                    if let Some(existing_curve) = self.sketch.curves.iter().find(|crv| crv.id() != id && crv.center_idx() == Some(c)) {
                        let ref_curve_id = existing_curve.id();
                        if !self.sketch.constraints.iter().any(|k| matches!(*k, SketchConstraint::Concentric { curve_a, curve_b } if (curve_a == ref_curve_id && curve_b == id) || (curve_a == id && curve_b == ref_curve_id))) {
                            self.sketch.constraints.push(SketchConstraint::Concentric { curve_a: ref_curve_id, curve_b: id });
                        }
                    }
                    self.clear_woken_context();
                    self.refresh_loops();
                    true
                }
                _ => {
                    let c = self.alloc_or_snap_point(uv);
                    self.circle_center_idx = Some(c);
                    false
                }
            },
            SketchTool::Arc => match self.arc_state {
                None => {
                    let p1 = self.alloc_or_snap_point(uv);
                    self.arc_state = Some((p1, usize::MAX));
                    false
                }
                Some((p1, s)) if s == usize::MAX => {
                    if (uv - self.sketch.points[p1]).length() > 0.1 {
                        let p2 = self.alloc_or_snap_point(uv);
                        self.arc_state = Some((p1, p2));
                    }
                    false
                }
                Some((p1, p2)) => {
                    let tangent = self.tangent_hint.take();
                    let (p1_uv, p2_uv) = (self.sketch.points[p1], self.sketch.points[p2]);
                    let p3_uv = uv;
                    if (p3_uv - p1_uv).length() <= 0.1 || (p3_uv - p2_uv).length() <= 0.1 {
                        false
                    } else {
                        self.push_undo();
                        let (c_uv, ccw) = compute_circumcenter_and_ccw(p1_uv, p2_uv, p3_uv);
                        let c_idx = self.sketch.points.len();
                        self.sketch.points.push(c_uv);
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Arc { id, center_idx: c_idx, start_idx: p1, end_idx: p2, ccw });
                        if self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.add_inferred_tangent(tangent, id, &[p1, p2]);
                        self.arc_state = None;
                        self.clear_woken_context();
                        self.solve_sketch();
                        self.refresh_loops();
                        true
                    }
                }
            },
            SketchTool::CenterPointArc => match self.arc_state {
                None => {
                    let c = self.alloc_or_snap_point(uv);
                    self.arc_state = Some((c, usize::MAX));
                    false
                }
                Some((c, s)) if s == usize::MAX => {
                    if (uv - self.sketch.points[c]).length() > 0.1 {
                        let s_idx = self.alloc_or_snap_point(uv);
                        self.arc_state = Some((c, s_idx));
                    }
                    false
                }
                Some((c, s)) => {
                    let (pc, ps) = (self.sketch.points[c], self.sketch.points[s]);
                    let (pe, ccw) = self.center_arc_end(pc, ps, uv);
                    if (pe - ps).length() <= 0.1 {
                        false
                    } else {
                        // The end lies on the circle: a snap elsewhere only gave the angle.
                        let near = self.view.px(POINT_SNAP_PX);
                        self.last_snap = self.last_snap.take().filter(|s| {
                            (s.pos - pe).length() <= near
                                && !matches!(s.kind, SnapKind::Grid | SnapKind::HorizontalGuide | SnapKind::VerticalGuide)
                        });
                        let e = self.alloc_or_snap_point(pe);
                        self.push_undo();
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Arc { id, center_idx: c, start_idx: s, end_idx: e, ccw });
                        if self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.arc_state = None;
                        self.clear_woken_context();
                        self.solve_sketch();
                        self.refresh_loops();
                        true
                    }
                }
            },
            SketchTool::Slot => match self.slot_state {
                None => {
                    let (pt_idx, _) = self.find_or_insert_point(uv, self.view.px(4.0));
                    let c0 = self.sketch.points[pt_idx];
                    self.slot_state = Some((c0, None));
                    false
                }
                Some((c0, None)) => {
                    if (uv - c0).length() > 1e-3 {
                        self.slot_state = Some((c0, Some(uv)));
                    }
                    false
                }
                Some((c0, Some(c1))) => {
                    let half_w = dist_to_segment(uv, c0, c1).max(1.0);
                    let t = (c1 - c0).normalize();
                    let n = DVec2::new(-t.y, t.x);

                    self.push_undo();

                    let (p_c0, _) = self.find_or_insert_point(c0, 1e-3);
                    let (p_c1, _) = self.find_or_insert_point(c1, 1e-3);

                    let center_id = self.sketch.alloc_curve_id();
                    self.sketch.curves.push(SketchCurve::Line { id: center_id, start_idx: p_c0, end_idx: p_c1 });
                    self.sketch.construction_curves.push(center_id);

                    let a0_uv = c0 + n * half_w;
                    let a1_uv = c1 + n * half_w;
                    let b1_uv = c1 - n * half_w;
                    let b0_uv = c0 - n * half_w;

                    let (p_a0, _) = self.find_or_insert_point(a0_uv, 1e-3);
                    let (p_a1, _) = self.find_or_insert_point(a1_uv, 1e-3);
                    let (p_b1, _) = self.find_or_insert_point(b1_uv, 1e-3);
                    let (p_b0, _) = self.find_or_insert_point(b0_uv, 1e-3);

                    let line_top = self.sketch.alloc_curve_id();
                    self.sketch.curves.push(SketchCurve::Line { id: line_top, start_idx: p_a0, end_idx: p_a1 });

                    let line_bot = self.sketch.alloc_curve_id();
                    self.sketch.curves.push(SketchCurve::Line { id: line_bot, start_idx: p_b1, end_idx: p_b0 });

                    let arc_right = self.sketch.alloc_curve_id();
                    self.sketch.curves.push(SketchCurve::Arc { id: arc_right, center_idx: p_c1, start_idx: p_b1, end_idx: p_a1, ccw: true });

                    let arc_left = self.sketch.alloc_curve_id();
                    self.sketch.curves.push(SketchCurve::Arc { id: arc_left, center_idx: p_c0, start_idx: p_a0, end_idx: p_b0, ccw: true });

                    if self.construction_mode {
                        self.sketch.construction_curves.extend([line_top, line_bot, arc_right, arc_left]);
                    }

                    self.sketch.constraints.extend([
                        SketchConstraint::Tangent { curve_a: line_top, curve_b: arc_right },
                        SketchConstraint::Tangent { curve_a: arc_right, curve_b: line_bot },
                        SketchConstraint::Tangent { curve_a: line_bot, curve_b: arc_left },
                        SketchConstraint::Tangent { curve_a: arc_left, curve_b: line_top },
                        SketchConstraint::Equal { curve_a: arc_right, curve_b: arc_left },
                    ]);

                    inventia_math::solve_sketch_constraints(&mut self.sketch.points, &mut self.sketch.curves, &self.sketch.constraints, 30);
                    self.clear_woken_context();
                    self.refresh_loops();
                    self.slot_state = None;
                    true
                }
            },
            SketchTool::Offset => {
                if let Some(PickedEntity::Curve(id)) = self.pick_local_entity(raw_uv) {
                    let chain = self.find_connected_curve_chain(id);
                    if chain.iter().all(|cid| self.selected_curves.contains(cid)) {
                        self.selected_curves.retain(|cid| !chain.contains(cid));
                    } else {
                        for cid in chain {
                            if !self.selected_curves.contains(&cid) {
                                self.selected_curves.push(cid);
                            }
                        }
                    }
                    true
                } else if !self.selected_curves.is_empty() {
                    let _ = self.apply_offset_to_selection();
                    true
                } else {
                    false
                }
            }
            SketchTool::LinearPattern => {
                if let Some(PickedEntity::Curve(id)) = self.pick_local_entity(raw_uv) {
                    toggle_vec(&mut self.selected_curves, id);
                    true
                } else if !self.selected_curves.is_empty() {
                    let _ = self.apply_linear_pattern();
                    true
                } else {
                    false
                }
            }
            SketchTool::CircularPattern => {
                let picked = self.pick_local_entity(raw_uv);
                if let Some(PickedEntity::Point(pt_idx)) = picked {
                    self.pattern_center_pt = Some(pt_idx);
                    true
                } else if let Some(PickedEntity::Curve(id)) = picked {
                    toggle_vec(&mut self.selected_curves, id);
                    true
                } else if !self.selected_curves.is_empty() {
                    let _ = self.apply_circular_pattern();
                    true
                } else {
                    false
                }
            }
            SketchTool::Trim => {
                // Clicking a constraint badge with Trim removes that constraint.
                if let Some(ci) = self
                    .hovered_constraint
                    .filter(|&ci| matches!(self.sketch.constraints.get(ci), Some(c) if !matches!(c, SketchConstraint::Dimension { .. })))
                {
                    return self.delete_constraint_at(ci);
                }
                match self.nearest_curve(raw_uv) {
                    Some((d, cid)) if d <= self.view.px(TRIM_PICK_PX) && !self.sketch.is_reference_curve(cid) => {
                        self.push_undo();
                        self.trim_curve_at(cid, raw_uv);
                        self.prune_orphan_points();
                        self.refresh_loops();
                        true
                    }
                    _ => false,
                }
            }
            SketchTool::Polygon => match self.pending_point.take() {
                Some(c) => {
                    let center_uv = self.sketch.points[c];
                    let r = (uv - center_uv).length();
                    if r < 1e-3 {
                        self.pending_point = Some(c);
                        false
                    } else {
                        self.push_undo();
                        let theta0 = (uv.y - center_uv.y).atan2(uv.x - center_uv.x);
                        let n = self.polygon_sides.clamp(3, 64) as usize;
                        // Inscribed: the drawn circle passes through the corners. Circumscribed: the
                        // drawn circle is the incircle; corners then lie on a larger circumcircle.
                        let r_corner = if self.polygon_inscribed {
                            r
                        } else {
                            r / (std::f64::consts::PI / (n as f64)).cos()
                        };
                        let circum_id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Circle { id: circum_id, center_idx: c, radius_mm: r_corner });
                        self.sketch.construction_curves.push(circum_id);
                        let incircle_id = (!self.polygon_inscribed).then(|| {
                            let id = self.sketch.alloc_curve_id();
                            self.sketch.curves.push(SketchCurve::Circle { id, center_idx: c, radius_mm: r });
                            self.sketch.construction_curves.push(id);
                            id
                        });

                        // Fresh corner points: welding a corner onto unrelated existing geometry
                        // would silently tie the polygon to it.
                        let mut corner_indices = Vec::with_capacity(n);
                        for i in 0..n {
                            let angle = theta0 + (i as f64) * std::f64::consts::TAU / (n as f64);
                            corner_indices.push(self.sketch.points.len());
                            self.sketch.points.push(center_uv + DVec2::new(angle.cos(), angle.sin()) * r_corner);
                        }

                        let mut line_ids = Vec::with_capacity(n);
                        for i in 0..n {
                            let lid = self.sketch.alloc_curve_id();
                            self.sketch.curves.push(SketchCurve::Line {
                                id: lid,
                                start_idx: corner_indices[i],
                                end_idx: corner_indices[(i + 1) % n],
                            });
                            if self.construction_mode {
                                self.sketch.construction_curves.push(lid);
                            }
                            line_ids.push(lid);
                        }

                        // Regular-polygon set: corners on the circumcircle + all sides equal
                        // (+ incircle tangent to one side). 4 DOF, no redundant equations.
                        self.sketch.constraints.extend(inventia_math::sketch_solver::regular_polygon_constraints(
                            &line_ids,
                            &corner_indices,
                            circum_id,
                            incircle_id,
                        ));
                        self.solve_sketch();

                        self.pending_point = None;
                        self.clear_woken_context();
                        self.sketch.recompute_loops();
                        self.refresh_loops();
                        true
                    }
                }
                None => {
                    let c = self.alloc_or_snap_point(uv);
                    self.pending_point = Some(c);
                    false
                }
            },
            SketchTool::SmartDimension => {
                // Third click: place the label of a dimension whose entities are already picked.
                // Whatever lies under the cursor is ignored; only the position counts.
                if let DimStage::Placing(pending) = self.dim_stage {
                    self.commit_pending_dimension(pending, raw_uv);
                    return true;
                }
                // A click on an existing dimension's label text opens it for editing;
                // anywhere else dimensions are ignored and the geometry is picked.
                if let Some(ci) = self.dimension_label_under(raw_uv)
                    && let Some(SketchConstraint::Dimension { id, .. }) = self.sketch.constraints.get(ci)
                {
                    self.editing_dimension_id = Some(*id);
                    return true;
                }
                // Local geometry first (screen-space ranking); otherwise the snapped/nearest
                // external entity is projected as ONE reference (never point and curve both).
                let mut clicked_pt: Option<usize> = None;
                let mut clicked_curve: Option<(SketchCurve, u32)> = None;
                match self.pick_local_entity(raw_uv) {
                    Some(PickedEntity::Point(p)) => clicked_pt = Some(p),
                    Some(PickedEntity::Curve(cid)) => {
                        clicked_curve = self.sketch.curves.iter().find(|c| c.id() == cid).map(|c| (*c, cid));
                    }
                    None => {
                        if let Some(ent) =
                            self.hovered_external.take().or_else(|| pick_external_ref(raw_uv, ext_pick_r, &self.external_refs))
                        {
                            match self.project_external_entity_into_sketch_as_construction(&ent) {
                                MaterializedRef::Point(p_mat) => clicked_pt = Some(p_mat),
                                MaterializedRef::Curve(cid) => {
                                    clicked_curve = self.sketch.curves.iter().find(|c| c.id() == cid).map(|c| (*c, cid));
                                }
                            }
                        }
                    }
                }

                match self.dim_stage {
                    DimStage::Idle => {
                        if let Some(p0) = clicked_pt {
                            self.dim_stage = DimStage::PickedPoint(p0);
                            self.dim_pending_point = Some(p0);
                            false
                        } else if let Some((curve, cid)) = clicked_curve {
                            match curve {
                                SketchCurve::Circle { id, .. } | SketchCurve::Arc { id, .. } => {
                                    self.dim_stage = DimStage::PickedCircle { circle_id: id, click_uv: uv };
                                    false
                                }
                                // Sized by its points.
                                SketchCurve::Spline { .. } => false,
                                SketchCurve::Line { .. } => {
                                    self.dim_stage = DimStage::PickedLine { line_id: cid, click_uv: uv };
                                    false
                                }
                            }
                        } else {
                            false
                        }
                    }
                    DimStage::PickedPoint(p0) => {
                        if let Some(p1) = clicked_pt {
                            if p1 != p0 {
                                self.dim_stage = DimStage::Placing(PendingDim::PointPoint { p0, p1 });
                                false
                            } else {
                                false
                            }
                        } else if let Some((curve, cid)) = clicked_curve {
                            match curve {
                                SketchCurve::Spline { .. } => false,
                                SketchCurve::Line { .. } => {
                                    self.await_dimension_placement(DimensionKind::LinePointDistance { line_id: cid, pt_idx: p0 })
                                }
                                SketchCurve::Circle { center_idx, radius_mm, .. } => {
                                    let center = self.sketch.points.get(center_idx).copied().unwrap_or(uv);
                                    let anchor = calc_circle_anchor(center, radius_mm, uv, self.sketch.points[p0]);
                                    self.await_dimension_placement(DimensionKind::CirclePointDistance { circle_id: cid, pt_idx: p0, circle_anchor: anchor })
                                }
                                SketchCurve::Arc { center_idx, start_idx, .. } => {
                                    let center = self.sketch.points.get(center_idx).copied().unwrap_or(uv);
                                    let r = self.sketch.points.get(start_idx).map(|&ps| (ps - center).length()).unwrap_or(10.0);
                                    let anchor = calc_circle_anchor(center, r, uv, self.sketch.points[p0]);
                                    self.await_dimension_placement(DimensionKind::CirclePointDistance { circle_id: cid, pt_idx: p0, circle_anchor: anchor })
                                }
                            }
                        } else {
                            false
                        }
                    }
                    DimStage::PickedLine { line_id: l1, click_uv: _ } => {
                        if let Some((curve, l2)) = clicked_curve {
                            if l2 != l1 && matches!(curve, SketchCurve::Line { .. }) {
                                if let Some(SketchCurve::Line { start_idx: sa, end_idx: ea, .. }) =
                                    self.sketch.curves.iter().find(|c| c.id() == l1).copied()
                                    && let SketchCurve::Line { start_idx: sb, end_idx: eb, .. } = curve
                                {
                                    let va = (self.sketch.points[ea] - self.sketch.points[sa]).normalize();
                                    let vb = (self.sketch.points[eb] - self.sketch.points[sb]).normalize();
                                    let is_parallel = va.perp_dot(vb).abs() < 0.06;
                                    return if is_parallel {
                                        self.await_dimension_placement(DimensionKind::LineLineDistance { line_a: l1, line_b: l2 })
                                    } else {
                                        self.await_dimension_placement(DimensionKind::Angle { line_a: l1, line_b: l2 })
                                    };
                                }
                            } else if l2 == l1 {
                                // Clicked same line again -> its length, oriented by the placement click.
                                if let Some(SketchCurve::Line { start_idx: s, end_idx: e, .. }) =
                                    self.sketch.curves.iter().find(|c| c.id() == l1).copied()
                                {
                                    self.dim_stage = DimStage::Placing(PendingDim::PointPoint { p0: s, p1: e });
                                    return false;
                                }
                            } else if matches!(curve, SketchCurve::Circle { .. } | SketchCurve::Arc { .. }) {
                                let (c_center, c_rad) = match curve {
                                    SketchCurve::Circle { center_idx, radius_mm, .. } => (self.sketch.points.get(center_idx).copied().unwrap_or(uv), radius_mm),
                                    SketchCurve::Arc { center_idx, start_idx, .. } => {
                                        let c = self.sketch.points.get(center_idx).copied().unwrap_or(uv);
                                        let r = self.sketch.points.get(start_idx).map(|&ps| (ps - c).length()).unwrap_or(10.0);
                                        (c, r)
                                    }
                                    _ => (uv, 10.0),
                                };
                                let (p0, p1) = self.sketch.curves.iter().find_map(|c| {
                                    if let SketchCurve::Line { id, start_idx, end_idx } = c && *id == l1 {
                                        Some((self.sketch.points[*start_idx], self.sketch.points[*end_idx]))
                                    } else {
                                        None
                                    }
                                }).unwrap_or((uv, uv));
                                let proj = project_pt_onto_line(c_center, p0, p1);
                                let anchor = calc_circle_anchor(c_center, c_rad, uv, proj);
                                return self.await_dimension_placement(DimensionKind::CircleLineDistance { circle_id: l2, line_id: l1, circle_anchor: anchor });
                            }
                            false
                        } else if let Some(pt) = clicked_pt {
                            self.await_dimension_placement(DimensionKind::LinePointDistance { line_id: l1, pt_idx: pt })
                        } else {
                            // Click in empty space places l1's length where the preview showed it.
                            match self.line_length_dimension(l1, raw_uv) {
                                Some(kind) => {
                                    self.commit_new_dimension(kind, raw_uv);
                                    true
                                }
                                None => false,
                            }
                        }
                    }
                    DimStage::PickedCircle { circle_id, click_uv: c_click } => {
                        let (c_center, c_rad, is_circle) = self.sketch.curves.iter().find_map(|c| {
                            if c.id() == circle_id {
                                match *c {
                                    SketchCurve::Circle { center_idx, radius_mm, .. } => {
                                        Some((self.sketch.points.get(center_idx).copied().unwrap_or(c_click), radius_mm, true))
                                    }
                                    SketchCurve::Arc { center_idx, start_idx, .. } => {
                                        let center = self.sketch.points.get(center_idx).copied().unwrap_or(c_click);
                                        let r = self.sketch.points.get(start_idx).map(|&ps| (ps - center).length()).unwrap_or(10.0);
                                        Some((center, r, false))
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        }).unwrap_or((c_click, 10.0, true));

                        if let Some((curve2, cid2)) = clicked_curve {
                            if cid2 == circle_id {
                                // Clicked same circle again -> Diameter or Radius, placed by the next click.
                                if is_circle {
                                    self.await_dimension_placement(DimensionKind::Diameter { curve_id: circle_id })
                                } else {
                                    self.await_dimension_placement(DimensionKind::Radius { curve_id: circle_id })
                                }
                            } else {
                                match curve2 {
                                    SketchCurve::Spline { .. } => false,
                                    SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                                        let (p0, p1) = (self.sketch.points[s], self.sketch.points[e]);
                                        let proj = project_pt_onto_line(c_center, p0, p1);
                                        let anchor = calc_circle_anchor(c_center, c_rad, c_click, proj);
                                        self.await_dimension_placement(DimensionKind::CircleLineDistance { circle_id, line_id: cid2, circle_anchor: anchor })
                                    }
                                    SketchCurve::Circle { center_idx: c2, radius_mm: r2, .. } => {
                                        let center2 = self.sketch.points.get(c2).copied().unwrap_or(uv);
                                        let anchor_a = calc_circle_anchor(c_center, c_rad, c_click, center2);
                                        let anchor_b = calc_circle_anchor(center2, r2, uv, c_center);
                                        self.await_dimension_placement(DimensionKind::CircleCircleDistance { circle_a: circle_id, circle_b: cid2, anchor_a, anchor_b })
                                    }
                                    SketchCurve::Arc { center_idx: c2, start_idx: s2, .. } => {
                                        let center2 = self.sketch.points.get(c2).copied().unwrap_or(uv);
                                        let r2 = self.sketch.points.get(s2).map(|&ps| (ps - center2).length()).unwrap_or(10.0);
                                        let anchor_a = calc_circle_anchor(c_center, c_rad, c_click, center2);
                                        let anchor_b = calc_circle_anchor(center2, r2, uv, c_center);
                                        self.await_dimension_placement(DimensionKind::CircleCircleDistance { circle_a: circle_id, circle_b: cid2, anchor_a, anchor_b })
                                    }
                                }
                            }
                        } else if let Some(pt) = clicked_pt {
                            let anchor = calc_circle_anchor(c_center, c_rad, c_click, self.sketch.points[pt]);
                            self.await_dimension_placement(DimensionKind::CirclePointDistance { circle_id, pt_idx: pt, circle_anchor: anchor })
                        } else {
                            // Click in empty space places the diameter / radius where the preview showed it.
                            match self.circle_size_dimension(circle_id) {
                                Some(kind) => {
                                    self.commit_new_dimension(kind, raw_uv);
                                    true
                                }
                                None => false,
                            }
                        }
                    }
                    // Handled before picking (see the top of this branch).
                    DimStage::Placing(_) => false,
                }
            }
            SketchTool::UseProject => false,
            SketchTool::Construction => false,
        }
    }

    /// Both entities of a dimension are picked: wait for the label placement click.
    fn await_dimension_placement(&mut self, kind: DimensionKind) -> bool {
        self.dim_stage = DimStage::Placing(PendingDim::Kind(kind));
        false
    }

    /// Commits a picked dimension with its label at `label_pos_uv`. Two points get the
    /// horizontal / vertical / aligned orientation chosen by where the label is placed.
    fn commit_pending_dimension(&mut self, pending: PendingDim, label_pos_uv: DVec2) -> u32 {
        let kind = self.resolve_pending_dimension(pending, label_pos_uv);
        self.commit_new_dimension(kind, label_pos_uv)
    }

    /// The kind a pending dimension gets when its label is placed at `label_pos_uv`. The
    /// placement preview and the placing click both go through here.
    fn resolve_pending_dimension(&self, pending: PendingDim, label_pos_uv: DVec2) -> DimensionKind {
        match pending {
            PendingDim::PointPoint { p0, p1 } => {
                let (pt0, pt1) = (self.sketch.points[p0], self.sketch.points[p1]);
                match classify_linear_dim_orientation(pt0, pt1, label_pos_uv) {
                    LinearDimOrientation::Horizontal => DimensionKind::Horizontal { p0, p1 },
                    LinearDimOrientation::Vertical => DimensionKind::Vertical { p0, p1 },
                    LinearDimOrientation::Direct => DimensionKind::Direct { p0, p1 },
                }
            }
            PendingDim::Kind(kind) => kind,
        }
    }

    /// Length of one picked line, horizontal / vertical / aligned by the label position.
    fn line_length_dimension(&self, line_id: u32, label_pos_uv: DVec2) -> Option<DimensionKind> {
        let Some(SketchCurve::Line { start_idx: s, end_idx: e, .. }) = self.sketch.curves.iter().find(|c| c.id() == line_id).copied() else {
            return None;
        };
        let (p0, p1) = (*self.sketch.points.get(s)?, *self.sketch.points.get(e)?);
        Some(match classify_linear_dim_orientation(p0, p1, label_pos_uv) {
            LinearDimOrientation::Horizontal => DimensionKind::Horizontal { p0: s, p1: e },
            LinearDimOrientation::Vertical => DimensionKind::Vertical { p0: s, p1: e },
            LinearDimOrientation::Direct => DimensionKind::Direct { p0: s, p1: e },
        })
    }

    /// Diameter of one picked circle, radius of one picked arc.
    fn circle_size_dimension(&self, curve_id: u32) -> Option<DimensionKind> {
        match self.sketch.curves.iter().find(|c| c.id() == curve_id)? {
            SketchCurve::Circle { .. } => Some(DimensionKind::Diameter { curve_id }),
            SketchCurve::Arc { .. } => Some(DimensionKind::Radius { curve_id }),
            SketchCurve::Line { .. } | SketchCurve::Spline { .. } => None,
        }
    }

    /// Where a Smart Dimension label goes for the current cursor: the raw (unsnapped)
    /// position, the same one the placing click uses.
    fn dimension_label_uv(&self) -> Option<DVec2> {
        self.last_raw_uv.or(self.cursor_uv.map(|(uv, _)| uv))
    }

    /// The dimension a click at the current cursor would commit, with its label position
    /// and measured value; `None` when a click would not commit one.
    pub fn dimension_preview(&self) -> Option<DimensionPreview> {
        if self.tool != SketchTool::SmartDimension {
            return None;
        }
        let label_pos_uv = self.dimension_label_uv()?;
        let kind = match self.dim_stage {
            DimStage::Placing(pending) => self.resolve_pending_dimension(pending, label_pos_uv),
            DimStage::PickedLine { line_id, .. } => self.line_length_dimension(line_id, label_pos_uv)?,
            DimStage::PickedCircle { circle_id, .. } => self.circle_size_dimension(circle_id)?,
            DimStage::PickedPoint(_) | DimStage::Idle => return None,
        };
        let value_mm = inventia_math::measure_dimension(kind, &self.sketch.points, &self.sketch.curves)?;
        Some(DimensionPreview { kind, label_pos_uv, value_mm })
    }

    fn commit_new_dimension(&mut self, kind: DimensionKind, label_pos_uv: DVec2) -> u32 {
        let val = inventia_math::measure_dimension(kind, &self.sketch.points, &self.sketch.curves).unwrap_or(0.0);
        let id = self.sketch.next_dimension_id();
        let candidate = SketchConstraint::Dimension { id, kind, value_mm: val, label_pos_uv, driven: false, tolerance: None, expression: None };
        let over = inventia_math::would_constraint_overconstrain(
            &self.sketch.points,
            &self.sketch.curves,
            &self.sketch.constraints,
            candidate.clone(),
        );
        self.push_undo();
        if over {
            self.sketch.constraints.push(SketchConstraint::Dimension {
                id,
                kind,
                value_mm: val,
                label_pos_uv,
                driven: true,
                tolerance: None,
                expression: None,
            });
        } else {
            self.sketch.constraints.push(candidate);
            inventia_math::solve_sketch_constraints(
                &mut self.sketch.points,
                &mut self.sketch.curves,
                &self.sketch.constraints,
                30,
            );
            self.editing_dimension_id = Some(id);
        }
        self.dim_stage = DimStage::Idle;
        self.dim_pending_point = None;
        self.refresh_loops();
        id
    }

    pub fn set_dimension_value(&mut self, dim_id: u32, value: f64) -> bool {
        self.update_dimension_value(dim_id, value, None)
    }

    pub fn update_dimension_value(
        &mut self,
        dim_id: u32,
        new_val_mm: f64,
        expr_opt: Option<String>,
    ) -> bool {
        let already_undo = if let Some(last) = self.undo_stack.last() {
            last.constraints.iter().any(|c| match *c {
                SketchConstraint::Dimension { id, value_mm, .. } => {
                    id == dim_id && (value_mm - new_val_mm).abs() > 1e-6
                }
                _ => false,
            }) && last.curves == self.sketch.curves
                && last.points.len() == self.sketch.points.len()
        } else {
            false
        };
        if !already_undo {
            self.push_undo();
        }

        let found = self.sketch.constraints.iter_mut().any(|c| {
            if let SketchConstraint::Dimension { id, value_mm, expression, .. } = c {
                if *id == dim_id {
                    *value_mm = new_val_mm;
                    *expression = expr_opt.clone();
                    true
                } else {
                    false
                }
            } else {
                false
            }
        });
        if found {
            self.solve();
        }
        found
    }

    pub fn update_dimension_kind(
        &mut self,
        dim_id: u32,
        new_kind: DimensionKind,
    ) -> bool {
        self.push_undo();
        let found = self.sketch.constraints.iter_mut().any(|c| {
            if let SketchConstraint::Dimension { id, kind, .. } = c {
                if *id == dim_id {
                    *kind = new_kind;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        });
        if found {
            self.solve();
        }
        found
    }

    pub fn toggle_dimension_driven(&mut self, dim_id: u32) -> bool {
        let Some(pos) = self.sketch.constraints.iter().position(|c| {
            matches!(c, SketchConstraint::Dimension { id, .. } if *id == dim_id)
        }) else {
            return false;
        };
        self.push_undo();
        if let Some(SketchConstraint::Dimension { driven, .. }) = self.sketch.constraints.get_mut(pos) {
            *driven = !*driven;
            self.refresh_loops();
            true
        } else {
            false
        }
    }

    pub fn update_dimension_expression(
        &mut self,
        dim_id: u32,
        expr: &str,
        vars: &[inventia_math::StudioVariable],
    ) -> Result<f64, String> {
        let clean_expr = expr.trim().trim_start_matches('=').trim();
        let val = check_dimension_text(expr, vars)?;
        let expr_opt = if expr.trim().starts_with('=')
            || expr.contains('#')
            || expr.chars().any(|c| "+-*/^()".contains(c))
            || (!clean_expr.is_empty() && clean_expr.chars().any(|c| c.is_alphabetic()) && clean_expr.parse::<f64>().is_err())
        {
            Some(expr.trim().to_string())
        } else {
            None
        };
        if self.update_dimension_value(dim_id, val, expr_opt) {
            Ok(val)
        } else {
            Err("Dimension not found".into())
        }
    }

    /// Applies what was typed into dimension fields that are not being edited any more (the open
    /// one too with `all`): a click elsewhere or finishing the sketch keeps a typed value. Text
    /// that is empty or no number leaves the dimension as it was. `true` when one changed.
    pub fn commit_typed_dimensions(&mut self, vars: &[inventia_math::StudioVariable], all: bool) -> bool {
        let open = self.editing_dimension_id.filter(|_| !all);
        let typed: Vec<u32> = self.editing_dim_buffers.keys().copied().filter(|id| Some(*id) != open).collect();
        let mut changed = false;
        for id in typed {
            let Some(text) = self.editing_dim_buffers.remove(&id) else { continue };
            let shown = self.sketch.constraints.iter().find_map(|c| match c {
                SketchConstraint::Dimension { id: d, value_mm, expression, .. } if *d == id => {
                    Some(expression.clone().unwrap_or_else(|| crate::dialogs::format_dim_value(*value_mm)))
                }
                _ => None,
            });
            // Untouched text is a rounded value: writing it back would change the size.
            if shown.is_some_and(|t| t != text) {
                changed |= self.update_dimension_expression(id, &text, vars).is_ok();
            }
        }
        if all {
            self.editing_dimension_id = None;
        }
        changed
    }

    pub fn set_dimension_tolerance(&mut self, dim_id: u32, tol: Option<String>) {
        self.push_undo();
        for c in &mut self.sketch.constraints {
            if let SketchConstraint::Dimension { id, tolerance, .. } = c
                && *id == dim_id {
                    *tolerance = tol;
                    break;
                }
        }
    }

    pub fn set_dimension_circle_anchor(&mut self, dim_id: u32, anchor_a: u8, anchor_b: u8) {
        self.push_undo();
        let mut found = false;
        for c in &mut self.sketch.constraints {
            if let SketchConstraint::Dimension { id, kind, .. } = c
                && *id == dim_id {
                    match kind {
                        DimensionKind::CircleLineDistance { circle_anchor, .. } => *circle_anchor = anchor_a,
                        DimensionKind::CirclePointDistance { circle_anchor, .. } => *circle_anchor = anchor_a,
                        DimensionKind::CircleCircleDistance { anchor_a: a, anchor_b: b, .. } => {
                            *a = anchor_a;
                            *b = anchor_b;
                        }
                        _ => {}
                    }
                    found = true;
                    break;
                }
        }
        if found {
            self.solve();
        }
    }

    pub fn solve(&mut self) {
        self.unmet_mm = inventia_math::solve_sketch_constraints(
            &mut self.sketch.points,
            &mut self.sketch.curves,
            &self.sketch.constraints,
            30,
        );
        self.refresh_loops();
    }

    pub fn solve_sketch(&mut self) {
        inventia_math::solve_sketch_constraints(
            &mut self.sketch.points,
            &mut self.sketch.curves,
            &self.sketch.constraints,
            30,
        );
    }

    pub fn find_connected_curve_chain(&self, seed_id: u32) -> Vec<u32> {
        let mut chain = vec![seed_id];
        let mut changed = true;
        while changed {
            changed = false;
            let mut endpoints = std::collections::HashSet::new();
            for &cid in &chain {
                if let Some(c) = self.sketch.curves.iter().find(|c| c.id() == cid) {
                    match *c {
                        SketchCurve::Line { start_idx, end_idx, .. } => {
                            endpoints.insert(start_idx);
                            endpoints.insert(end_idx);
                        }
                        SketchCurve::Arc { start_idx, end_idx, .. } | SketchCurve::Spline { start_idx, end_idx, .. } => {
                            endpoints.insert(start_idx);
                            endpoints.insert(end_idx);
                        }
                        _ => {}
                    }
                }
            }
            for c in &self.sketch.curves {
                let cid = c.id();
                if !chain.contains(&cid) {
                    let connected = match *c {
                        SketchCurve::Line { start_idx, end_idx, .. } => {
                            endpoints.contains(&start_idx) || endpoints.contains(&end_idx)
                        }
                        SketchCurve::Arc { start_idx, end_idx, .. } | SketchCurve::Spline { start_idx, end_idx, .. } => {
                            endpoints.contains(&start_idx) || endpoints.contains(&end_idx)
                        }
                        _ => false,
                    };
                    if connected {
                        chain.push(cid);
                        changed = true;
                    }
                }
            }
        }
        chain
    }

    fn is_spline(&self, id: u32) -> bool {
        self.sketch.curves.iter().any(|c| c.id() == id && matches!(c, SketchCurve::Spline { .. }))
    }

    pub fn apply_offset_to_selection(&mut self) -> Result<usize, String> {
        if self.selected_curves.is_empty() {
            return Err("Select one or more curves to offset".into());
        }
        if self.selected_curves.iter().any(|&c| self.is_spline(c)) {
            return Err("Splines cannot be offset yet".into());
        }
        self.push_undo();
        let base_d = if self.offset_flipped { -self.offset_distance_mm } else { self.offset_distance_mm };
        let distances = if self.offset_bidirectional {
            vec![base_d.abs(), -base_d.abs()]
        } else {
            vec![base_d]
        };

        let selected_copy = self.selected_curves.clone();
        let mut created_count = 0;

        for d in distances {
            // 1. Process chained lines
            let chains = compute_chained_offset_lines(&self.sketch.points, &self.sketch.curves, &selected_copy, d);
            for chain in chains {
                let k = chain.lines.len();
                if k == 0 {
                    continue;
                }

                if chain.is_closed {
                    let mut pt_indices = Vec::with_capacity(k);
                    for line in &chain.lines {
                        let pt = self.find_or_insert_point(line.p_end, 1e-3).0;
                        pt_indices.push(pt);
                    }

                    let mut chain_new_cids = Vec::with_capacity(k);
                    for i in 0..k {
                        let start_pt = pt_indices[(i + k - 1) % k];
                        let end_pt = pt_indices[i];
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Line { id, start_idx: start_pt, end_idx: end_pt });
                        if self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.sketch.constraints.push(SketchConstraint::Parallel {
                            curve_a: chain.lines[i].source_cid,
                            curve_b: id,
                        });
                        chain_new_cids.push(id);
                        created_count += 1;
                    }

                    if let (Some(&first_cid), Some(&first_new_cid)) = (chain.lines.first().map(|l| &l.source_cid), chain_new_cids.first()) {
                        let dim_id = self.sketch.next_dimension_id();
                        let mid = (chain.lines[0].p_start + chain.lines[0].p_end) * 0.5;
                        self.sketch.constraints.push(SketchConstraint::Dimension {
                            id: dim_id,
                            kind: DimensionKind::LineLineDistance { line_a: first_cid, line_b: first_new_cid },
                            value_mm: d.abs(),
                            label_pos_uv: mid,
                            driven: false,
                            tolerance: None,
                            expression: None,
                        });
                    }
                } else {
                    let mut pt_indices = Vec::with_capacity(k + 1);
                    pt_indices.push(self.find_or_insert_point(chain.lines[0].p_start, 1e-3).0);
                    for line in &chain.lines {
                        pt_indices.push(self.find_or_insert_point(line.p_end, 1e-3).0);
                    }

                    let mut chain_new_cids = Vec::with_capacity(k);
                    for i in 0..k {
                        let start_pt = pt_indices[i];
                        let end_pt = pt_indices[i + 1];
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Line { id, start_idx: start_pt, end_idx: end_pt });
                        if self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.sketch.constraints.push(SketchConstraint::Parallel {
                            curve_a: chain.lines[i].source_cid,
                            curve_b: id,
                        });
                        chain_new_cids.push(id);
                        created_count += 1;
                    }

                    if let (Some(&first_cid), Some(&first_new_cid)) = (chain.lines.first().map(|l| &l.source_cid), chain_new_cids.first()) {
                        let dim_id = self.sketch.next_dimension_id();
                        let mid = (chain.lines[0].p_start + chain.lines[0].p_end) * 0.5;
                        self.sketch.constraints.push(SketchConstraint::Dimension {
                            id: dim_id,
                            kind: DimensionKind::LineLineDistance { line_a: first_cid, line_b: first_new_cid },
                            value_mm: d.abs(),
                            label_pos_uv: mid,
                            driven: false,
                            tolerance: None,
                            expression: None,
                        });
                    }
                }
            }

            // 2. Process non-line curves (circles and arcs)
            for &cid in &selected_copy {
                let curve_opt = self.sketch.curves.iter().find(|c| c.id() == cid).copied();
                let Some(curve) = curve_opt else { continue; };
                match curve {
                    SketchCurve::Line { .. } | SketchCurve::Spline { .. } => {}
                    SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                        let new_r = (r + d).max(0.2);
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Circle { id, center_idx: c, radius_mm: new_r });
                        if self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.sketch.constraints.push(SketchConstraint::Concentric { curve_a: cid, curve_b: id });
                        let dim_id = self.sketch.next_dimension_id();
                        let center = self.sketch.points.get(c).copied().unwrap_or(DVec2::ZERO);
                        let label_pos = center + DVec2::new(0.5 * (r + new_r), 0.0);
                        self.sketch.constraints.push(SketchConstraint::Dimension {
                            id: dim_id,
                            kind: DimensionKind::CircleCircleDistance { circle_a: cid, circle_b: id, anchor_a: 1, anchor_b: 1 },
                            value_mm: d.abs(),
                            label_pos_uv: label_pos,
                            driven: false,
                            tolerance: None,
                            expression: None,
                        });
                        created_count += 1;
                    }
                    SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                        if c >= self.sketch.points.len() || s >= self.sketch.points.len() || e >= self.sketch.points.len() {
                            continue;
                        }
                        let cp = self.sketch.points[c];
                        let ps = self.sketch.points[s];
                        let pe = self.sketch.points[e];
                        let rs = (ps - cp).length();
                        let re = (pe - cp).length();
                        let r = 0.5 * (rs + re);
                        let new_r = (r + d).max(0.2);
                        let nps = if rs > 1e-6 { cp + (ps - cp) * (new_r / rs) } else { cp + DVec2::X * new_r };
                        let npe = if re > 1e-6 { cp + (pe - cp) * (new_r / re) } else { cp + DVec2::X * new_r };
                        let ns = self.find_or_insert_point(nps, 1e-3).0;
                        let ne = self.find_or_insert_point(npe, 1e-3).0;
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Arc { id, center_idx: c, start_idx: ns, end_idx: ne, ccw });
                        if self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.sketch.constraints.push(SketchConstraint::Concentric { curve_a: cid, curve_b: id });
                        let dim_id = self.sketch.next_dimension_id();
                        let label_pos = cp + DVec2::new(0.5 * (r + new_r), 0.0);
                        self.sketch.constraints.push(SketchConstraint::Dimension {
                            id: dim_id,
                            kind: DimensionKind::CircleCircleDistance { circle_a: cid, circle_b: id, anchor_a: 1, anchor_b: 1 },
                            value_mm: d.abs(),
                            label_pos_uv: label_pos,
                            driven: false,
                            tolerance: None,
                            expression: None,
                        });
                        created_count += 1;
                    }
                }
            }
        }

        self.solve();
        self.selected_curves.clear();
        self.tool = SketchTool::Select;
        self.clear_woken_context();
        self.refresh_loops();
        Ok(created_count)
    }

    pub fn apply_linear_pattern(&mut self) -> Result<usize, String> {
        if self.selected_curves.is_empty() {
            return Err("Select one or more curves to pattern".into());
        }
        let count_x = self.pattern_count_x.max(1);
        let count_y = self.pattern_count_y.max(1);
        if count_x <= 1 && count_y <= 1 {
            return Err("Pattern count must be greater than 1".into());
        }
        self.push_undo();
        let rad = self.pattern_angle_deg.to_radians();
        let dir_x = DVec2::new(rad.cos(), rad.sin());
        let dir_y = DVec2::new(-dir_x.y, dir_x.x);

        let selected_copy = self.selected_curves.clone();
        let mut created_count = 0;

        for ix in 0..count_x {
            for iy in 0..count_y {
                if ix == 0 && iy == 0 {
                    continue;
                }
                let offset = dir_x * (ix as f64 * self.pattern_spacing_x_mm)
                    + dir_y * (iy as f64 * self.pattern_spacing_y_mm);
                let mut pt_map: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();

                for &cid in &selected_copy {
                    let curve_opt = self.sketch.curves.iter().find(|c| c.id() == cid).copied();
                    let Some(curve) = curve_opt else { continue; };
                    match curve {
                        SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                            if s >= self.sketch.points.len() || e >= self.sketch.points.len() {
                                continue;
                            }
                            let ns = *pt_map.entry(s).or_insert_with(|| {
                                let np = self.sketch.points[s] + offset;
                                let idx = self.sketch.points.len();
                                self.sketch.points.push(np);
                                idx
                            });
                            let ne = *pt_map.entry(e).or_insert_with(|| {
                                let np = self.sketch.points[e] + offset;
                                let idx = self.sketch.points.len();
                                self.sketch.points.push(np);
                                idx
                            });
                            let id = self.sketch.alloc_curve_id();
                            self.sketch.curves.push(SketchCurve::Line { id, start_idx: ns, end_idx: ne });
                            if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                                self.sketch.construction_curves.push(id);
                            }
                            self.sketch.constraints.push(SketchConstraint::Parallel { curve_a: cid, curve_b: id });
                            self.sketch.constraints.push(SketchConstraint::Equal { curve_a: cid, curve_b: id });
                            created_count += 1;
                        }
                        SketchCurve::Spline { before_idx, start_idx, end_idx, after_idx, .. } => {
                            if curve.points_used().any(|p| p >= self.sketch.points.len()) {
                                continue;
                            }
                            let [before_idx, start_idx, end_idx, after_idx] = [before_idx, start_idx, end_idx, after_idx].map(|p| {
                                *pt_map.entry(p).or_insert_with(|| {
                                    let np = self.sketch.points[p] + offset;
                                    self.sketch.points.push(np);
                                    self.sketch.points.len() - 1
                                })
                            });
                            let id = self.sketch.alloc_curve_id();
                            self.sketch.curves.push(SketchCurve::Spline { id, before_idx, start_idx, end_idx, after_idx });
                            if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                                self.sketch.construction_curves.push(id);
                            }
                            created_count += 1;
                        }
                        SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                            if c >= self.sketch.points.len() {
                                continue;
                            }
                            let nc = *pt_map.entry(c).or_insert_with(|| {
                                let np = self.sketch.points[c] + offset;
                                let idx = self.sketch.points.len();
                                self.sketch.points.push(np);
                                idx
                            });
                            let id = self.sketch.alloc_curve_id();
                            self.sketch.curves.push(SketchCurve::Circle { id, center_idx: nc, radius_mm: r });
                            if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                                self.sketch.construction_curves.push(id);
                            }
                            self.sketch.constraints.push(SketchConstraint::Equal { curve_a: cid, curve_b: id });
                            created_count += 1;
                        }
                        SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                            if c >= self.sketch.points.len() || s >= self.sketch.points.len() || e >= self.sketch.points.len() {
                                continue;
                            }
                            let nc = *pt_map.entry(c).or_insert_with(|| {
                                let np = self.sketch.points[c] + offset;
                                let idx = self.sketch.points.len();
                                self.sketch.points.push(np);
                                idx
                            });
                            let ns = *pt_map.entry(s).or_insert_with(|| {
                                let np = self.sketch.points[s] + offset;
                                let idx = self.sketch.points.len();
                                self.sketch.points.push(np);
                                idx
                            });
                            let ne = *pt_map.entry(e).or_insert_with(|| {
                                let np = self.sketch.points[e] + offset;
                                let idx = self.sketch.points.len();
                                self.sketch.points.push(np);
                                idx
                            });
                            let id = self.sketch.alloc_curve_id();
                            self.sketch.curves.push(SketchCurve::Arc { id, center_idx: nc, start_idx: ns, end_idx: ne, ccw });
                            if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                                self.sketch.construction_curves.push(id);
                            }
                            self.sketch.constraints.push(SketchConstraint::Equal { curve_a: cid, curve_b: id });
                            created_count += 1;
                        }
                    }
                }
            }
        }

        self.solve();
        self.selected_curves.clear();
        self.tool = SketchTool::Select;
        self.clear_woken_context();
        self.refresh_loops();
        Ok(created_count)
    }

    pub fn apply_circular_pattern(&mut self) -> Result<usize, String> {
        if self.selected_curves.is_empty() {
            return Err("Select one or more curves to pattern".into());
        }
        let count = self.pattern_count_x.max(2);
        let total_rad = self.pattern_angle_deg.to_radians();
        let is_full_360 = (self.pattern_angle_deg.abs() - 360.0).abs() < 1e-3;
        let step_rad = if is_full_360 {
            total_rad / count as f64
        } else {
            total_rad / (count - 1) as f64
        };
        let center = self
            .pattern_center_pt
            .and_then(|i| self.sketch.points.get(i).copied())
            .unwrap_or(DVec2::ZERO);

        self.push_undo();
        let selected_copy = self.selected_curves.clone();
        let mut created_count = 0;

        for inst in 1..count {
            let theta = inst as f64 * step_rad;
            let cos_t = theta.cos();
            let sin_t = theta.sin();
            let mut pt_map: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();

            for &cid in &selected_copy {
                let curve_opt = self.sketch.curves.iter().find(|c| c.id() == cid).copied();
                let Some(curve) = curve_opt else { continue; };
                match curve {
                    SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                        if s >= self.sketch.points.len() || e >= self.sketch.points.len() {
                            continue;
                        }
                        let ns = *pt_map.entry(s).or_insert_with(|| {
                            let orig = self.sketch.points[s];
                            let v = orig - center;
                            let np = center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t);
                            let idx = self.sketch.points.len();
                            self.sketch.points.push(np);
                            idx
                        });
                        let ne = *pt_map.entry(e).or_insert_with(|| {
                            let orig = self.sketch.points[e];
                            let v = orig - center;
                            let np = center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t);
                            let idx = self.sketch.points.len();
                            self.sketch.points.push(np);
                            idx
                        });
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Line { id, start_idx: ns, end_idx: ne });
                        if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.sketch.constraints.push(SketchConstraint::Equal { curve_a: cid, curve_b: id });
                        created_count += 1;
                    }
                    SketchCurve::Spline { before_idx, start_idx, end_idx, after_idx, .. } => {
                        if curve.points_used().any(|p| p >= self.sketch.points.len()) {
                            continue;
                        }
                        let [before_idx, start_idx, end_idx, after_idx] = [before_idx, start_idx, end_idx, after_idx].map(|p| {
                            *pt_map.entry(p).or_insert_with(|| {
                                let v = self.sketch.points[p] - center;
                                let np = center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t);
                                self.sketch.points.push(np);
                                self.sketch.points.len() - 1
                            })
                        });
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Spline { id, before_idx, start_idx, end_idx, after_idx });
                        if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        created_count += 1;
                    }
                    SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                        if c >= self.sketch.points.len() {
                            continue;
                        }
                        let nc = *pt_map.entry(c).or_insert_with(|| {
                            let orig = self.sketch.points[c];
                            let v = orig - center;
                            let np = center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t);
                            let idx = self.sketch.points.len();
                            self.sketch.points.push(np);
                            idx
                        });
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Circle { id, center_idx: nc, radius_mm: r });
                        if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.sketch.constraints.push(SketchConstraint::Equal { curve_a: cid, curve_b: id });
                        created_count += 1;
                    }
                    SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                        if c >= self.sketch.points.len() || s >= self.sketch.points.len() || e >= self.sketch.points.len() {
                            continue;
                        }
                        let nc = *pt_map.entry(c).or_insert_with(|| {
                            let orig = self.sketch.points[c];
                            let v = orig - center;
                            let np = center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t);
                            let idx = self.sketch.points.len();
                            self.sketch.points.push(np);
                            idx
                        });
                        let ns = *pt_map.entry(s).or_insert_with(|| {
                            let orig = self.sketch.points[s];
                            let v = orig - center;
                            let np = center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t);
                            let idx = self.sketch.points.len();
                            self.sketch.points.push(np);
                            idx
                        });
                        let ne = *pt_map.entry(e).or_insert_with(|| {
                            let orig = self.sketch.points[e];
                            let v = orig - center;
                            let np = center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t);
                            let idx = self.sketch.points.len();
                            self.sketch.points.push(np);
                            idx
                        });
                        let id = self.sketch.alloc_curve_id();
                        self.sketch.curves.push(SketchCurve::Arc { id, center_idx: nc, start_idx: ns, end_idx: ne, ccw });
                        if self.sketch.construction_curves.contains(&cid) || self.construction_mode {
                            self.sketch.construction_curves.push(id);
                        }
                        self.sketch.constraints.push(SketchConstraint::Equal { curve_a: cid, curve_b: id });
                        created_count += 1;
                    }
                }
            }
        }

        self.solve();
        self.selected_curves.clear();
        self.tool = SketchTool::Select;
        self.clear_woken_context();
        self.refresh_loops();
        Ok(created_count)
    }

    pub fn preview_offset_segments(&self) -> Vec<(DVec2, DVec2)> {
        if self.selected_curves.is_empty() {
            return Vec::new();
        }
        let base_d = if self.offset_flipped {
            -self.offset_distance_mm
        } else {
            self.offset_distance_mm
        };
        let distances = if self.offset_bidirectional {
            vec![base_d.abs(), -base_d.abs()]
        } else {
            vec![base_d]
        };

        let mut segs = Vec::new();
        for d in distances {
            // Chained lines preview with exact corner intersections
            let chains = compute_chained_offset_lines(&self.sketch.points, &self.sketch.curves, &self.selected_curves, d);
            for chain in chains {
                for line in chain.lines {
                    segs.push((line.p_start, line.p_end));
                }
            }

            // Circles and Arcs preview
            for &cid in &self.selected_curves {
                let Some(curve) = self.sketch.curves.iter().find(|c| c.id() == cid) else {
                    continue;
                };
                match *curve {
                    SketchCurve::Line { .. } | SketchCurve::Spline { .. } => {}
                    SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                        if let Some(&center) = self.sketch.points.get(c) {
                            let new_r = (r + d).max(0.2);
                            for i in 0..32 {
                                let a0 = std::f64::consts::TAU * (i as f64) / 32.0;
                                let a1 = std::f64::consts::TAU * ((i + 1) as f64) / 32.0;
                                segs.push((
                                    center + DVec2::from_angle(a0) * new_r,
                                    center + DVec2::from_angle(a1) * new_r,
                                ));
                            }
                        }
                    }
                    SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                        if let (Some(&cp), Some(&ps), Some(&pe)) = (
                            self.sketch.points.get(c),
                            self.sketch.points.get(s),
                            self.sketch.points.get(e),
                        ) {
                            let rs = (ps - cp).length();
                            let re = (pe - cp).length();
                            let r = 0.5 * (rs + re);
                            let new_r = (r + d).max(0.2);
                            let a0 = (ps.y - cp.y).atan2(ps.x - cp.x);
                            let a1 = (pe.y - cp.y).atan2(pe.x - cp.x);
                            let diff = arc_diff(a0, a1, ccw);
                            let n = 16;
                            for i in 0..n {
                                let t0 = a0 + (i as f64 / n as f64) * diff;
                                let t1 = a0 + ((i + 1) as f64 / n as f64) * diff;
                                segs.push((
                                    cp + DVec2::from_angle(t0) * new_r,
                                    cp + DVec2::from_angle(t1) * new_r,
                                ));
                            }
                        }
                    }
                }
            }
        }
        segs
    }

    pub fn preview_linear_pattern_segments(&self) -> Vec<(DVec2, DVec2)> {
        if self.selected_curves.is_empty() {
            return Vec::new();
        }
        let count_x = self.pattern_count_x.max(1);
        let count_y = self.pattern_count_y.max(1);
        if count_x <= 1 && count_y <= 1 {
            return Vec::new();
        }
        let rad = self.pattern_angle_deg.to_radians();
        let dir_x = DVec2::new(rad.cos(), rad.sin());
        let dir_y = DVec2::new(-dir_x.y, dir_x.x);

        let mut segs = Vec::new();
        for ix in 0..count_x {
            for iy in 0..count_y {
                if ix == 0 && iy == 0 {
                    continue;
                }
                let offset = dir_x * (ix as f64 * self.pattern_spacing_x_mm)
                    + dir_y * (iy as f64 * self.pattern_spacing_y_mm);
                for &cid in &self.selected_curves {
                    let Some(curve) = self.sketch.curves.iter().find(|c| c.id() == cid) else {
                        continue;
                    };
                    match *curve {
                        SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                            if let (Some(&p0), Some(&p1)) = (self.sketch.points.get(s), self.sketch.points.get(e)) {
                                segs.push((p0 + offset, p1 + offset));
                            }
                        }
                        SketchCurve::Spline { .. } => {
                            segs.extend(curve.sample_polyline(&self.sketch.points, 0).windows(2).map(|w| (w[0] + offset, w[1] + offset)));
                        }
                        SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                            if let Some(&center) = self.sketch.points.get(c) {
                                let c_off = center + offset;
                                for i in 0..32 {
                                    let a0 = std::f64::consts::TAU * (i as f64) / 32.0;
                                    let a1 = std::f64::consts::TAU * ((i + 1) as f64) / 32.0;
                                    segs.push((
                                        c_off + DVec2::from_angle(a0) * r,
                                        c_off + DVec2::from_angle(a1) * r,
                                    ));
                                }
                            }
                        }
                        SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                            if let (Some(&cp), Some(&ps), Some(&pe)) = (
                                self.sketch.points.get(c),
                                self.sketch.points.get(s),
                                self.sketch.points.get(e),
                            ) {
                                let c_off = cp + offset;
                                let r = (ps - cp).length();
                                let a0 = (ps.y - cp.y).atan2(ps.x - cp.x);
                                let a1 = (pe.y - cp.y).atan2(pe.x - cp.x);
                                let diff = arc_diff(a0, a1, ccw);
                                let n = 16;
                                for i in 0..n {
                                    let t0 = a0 + (i as f64 / n as f64) * diff;
                                    let t1 = a0 + ((i + 1) as f64 / n as f64) * diff;
                                    segs.push((
                                        c_off + DVec2::from_angle(t0) * r,
                                        c_off + DVec2::from_angle(t1) * r,
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        segs
    }

    pub fn preview_circular_pattern_segments(&self) -> Vec<(DVec2, DVec2)> {
        if self.selected_curves.is_empty() {
            return Vec::new();
        }
        let count = self.pattern_count_x.max(2);
        let total_rad = self.pattern_angle_deg.to_radians();
        let is_full_360 = (self.pattern_angle_deg.abs() - 360.0).abs() < 1e-3;
        let step_rad = if is_full_360 {
            total_rad / count as f64
        } else {
            total_rad / (count - 1) as f64
        };
        let center = self
            .pattern_center_pt
            .and_then(|i| self.sketch.points.get(i).copied())
            .unwrap_or(DVec2::ZERO);

        let mut segs = Vec::new();
        let marker_size = 2.0;
        segs.push((center - DVec2::X * marker_size, center + DVec2::X * marker_size));
        segs.push((center - DVec2::Y * marker_size, center + DVec2::Y * marker_size));

        for inst in 1..count {
            let theta = inst as f64 * step_rad;
            let cos_t = theta.cos();
            let sin_t = theta.sin();
            let rot = |p: DVec2| -> DVec2 {
                let v = p - center;
                center + DVec2::new(v.x * cos_t - v.y * sin_t, v.x * sin_t + v.y * cos_t)
            };

            for &cid in &self.selected_curves {
                let Some(curve) = self.sketch.curves.iter().find(|c| c.id() == cid) else {
                    continue;
                };
                match *curve {
                    SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                        if let (Some(&p0), Some(&p1)) = (self.sketch.points.get(s), self.sketch.points.get(e)) {
                            segs.push((rot(p0), rot(p1)));
                        }
                    }
                    SketchCurve::Spline { .. } => {
                        segs.extend(curve.sample_polyline(&self.sketch.points, 0).windows(2).map(|w| (rot(w[0]), rot(w[1]))));
                    }
                    SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                        if let Some(&c_pt) = self.sketch.points.get(c) {
                            let rc = rot(c_pt);
                            for i in 0..32 {
                                let a0 = std::f64::consts::TAU * (i as f64) / 32.0;
                                let a1 = std::f64::consts::TAU * ((i + 1) as f64) / 32.0;
                                segs.push((
                                    rc + DVec2::from_angle(a0) * r,
                                    rc + DVec2::from_angle(a1) * r,
                                ));
                            }
                        }
                    }
                    SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                        if let (Some(&cp), Some(&ps), Some(&pe)) = (
                            self.sketch.points.get(c),
                            self.sketch.points.get(s),
                            self.sketch.points.get(e),
                        ) {
                            let rc = rot(cp);
                            let r = (ps - cp).length();
                            let a0 = (ps.y - cp.y).atan2(ps.x - cp.x) + theta;
                            let a1 = (pe.y - cp.y).atan2(pe.x - cp.x) + theta;
                            let diff = arc_diff(a0, a1, ccw);
                            let n = 16;
                            for i in 0..n {
                                let t0 = a0 + (i as f64 / n as f64) * diff;
                                let t1 = a0 + ((i + 1) as f64 / n as f64) * diff;
                                segs.push((
                                    rc + DVec2::from_angle(t0) * r,
                                    rc + DVec2::from_angle(t1) * r,
                                ));
                            }
                        }
                    }
                }
            }
        }
        segs
    }

    pub fn trigger_constraint(&mut self, kind: ConstraintTool) -> Result<String, String> {
        if self.selected_curves.iter().any(|&c| self.is_spline(c)) {
            let ok = match kind {
                ConstraintTool::Fix | ConstraintTool::Coincident => true,
                ConstraintTool::Tangent => self.selected_curves.windows(2).all(|w| {
                    let get = |id: u32| self.sketch.curves.iter().find(|c| c.id() == id);
                    let either = w.iter().any(|&c| self.is_spline(c));
                    !either
                        || get(w[0])
                            .zip(get(w[1]))
                            .is_some_and(|(a, b)| inventia_math::spline_tangency(&self.sketch.points, a, b, &self.sketch.constraints).is_some())
                }),
                _ => false,
            };
            if !ok {
                return Err(match kind {
                    ConstraintTool::Tangent => "A spline can only be tangent to a line or curve that starts at its end point".into(),
                    _ => format!("{kind:?} does not work on a spline: use its points"),
                });
            }
        }
        self.tool = SketchTool::Select;
        self.reset_pending();
        match kind {
            ConstraintTool::Fix => {
                if self.selected_points.is_empty() && self.selected_curves.is_empty() {
                    self.pending_constraint = Some(kind);
                    return Ok(format!("Select entities for {kind:?}..."));
                }
                self.push_undo();
                for &p in &self.selected_points {
                    if p < self.sketch.points.len() {
                        self.sketch.constraints.push(SketchConstraint::FixPoint {
                            pt_idx: p,
                            target_uv: self.sketch.points[p],
                        });
                    }
                }
                for &c in &self.selected_curves {
                    self.sketch.constraints.push(SketchConstraint::FixCurve { curve_id: c });
                }
                self.finish_constraint("Fix applied")
            }
            ConstraintTool::Coincident => {
                if self.selected_points.len() >= 2 && self.selected_curves.is_empty() {
                    self.push_undo();
                    let p0 = self.selected_points[0];
                    for &pi in &self.selected_points[1..] {
                        self.sketch.constraints.push(SketchConstraint::Coincident { p0, p1: pi });
                    }
                    self.finish_constraint("Coincident applied")
                } else if !self.selected_points.is_empty() && self.selected_curves.len() == 1 {
                    self.push_undo();
                    let cid = self.selected_curves[0];
                    for &pi in &self.selected_points {
                        self.sketch.constraints.push(SketchConstraint::PointOnCurve { pt_idx: pi, curve_id: cid });
                    }
                    self.finish_constraint("PointOnCurve applied")
                } else if let ([], &[a, b]) = (&self.selected_points[..], &self.selected_curves[..])
                    && let Some((base, ends)) = self.collinear_lines(a, b)
                {
                    self.push_undo();
                    for pt_idx in ends {
                        self.sketch.constraints.push(SketchConstraint::PointOnCurve { pt_idx, curve_id: base });
                    }
                    self.finish_constraint("Lines are coincident")
                } else if self.selected_points.len() == 1
                    && self.selected_curves.is_empty()
                    && self.active_snap == Some(SnapKind::Origin)
                {
                    self.push_undo();
                    self.sketch.constraints.push(SketchConstraint::FixPoint {
                        pt_idx: self.selected_points[0],
                        target_uv: DVec2::ZERO,
                    });
                    self.finish_constraint("Coincident to origin applied")
                } else {
                    self.pending_constraint = Some(kind);
                    Ok(format!("Select entities for {kind:?}..."))
                }
            }
            ConstraintTool::Concentric => {
                if self.selected_curves.len() >= 2 {
                    let ca = self.selected_curves[0];
                    let is_ac = |id| {
                        self.sketch
                            .curves
                            .iter()
                            .any(|c| c.id() == id && matches!(c, SketchCurve::Circle { .. } | SketchCurve::Arc { .. }))
                    };
                    if !self.selected_curves.iter().all(|&cid| is_ac(cid)) {
                        return Err("All selected curves must be circles or arcs for Concentric".into());
                    }
                    self.push_undo();
                    for &cb in &self.selected_curves[1..] {
                        self.sketch.constraints.push(SketchConstraint::Concentric { curve_a: ca, curve_b: cb });
                    }
                    self.finish_constraint("Concentric applied")
                } else {
                    self.pending_constraint = Some(kind);
                    Ok(format!("Select entities for {kind:?}..."))
                }
            }
            ConstraintTool::Equal => {
                if self.selected_curves.len() >= 2 {
                    self.push_undo();
                    let ca = self.selected_curves[0];
                    for &cb in &self.selected_curves[1..] {
                        self.sketch.constraints.push(SketchConstraint::Equal { curve_a: ca, curve_b: cb });
                    }
                    self.finish_constraint("Equal applied")
                } else {
                    self.pending_constraint = Some(kind);
                    Ok(format!("Select entities for {kind:?}..."))
                }
            }
            ConstraintTool::Horizontal | ConstraintTool::Vertical => {
                let mut applied = false;
                if !self.selected_curves.is_empty() {
                    self.push_undo();
                    for &cid in &self.selected_curves {
                        if let Some(SketchCurve::Line { start_idx, end_idx, .. }) =
                            self.sketch.curves.iter().find(|c| c.id() == cid)
                        {
                            let (p0, p1) = (*start_idx, *end_idx);
                            self.sketch.constraints.push(if kind == ConstraintTool::Horizontal {
                                SketchConstraint::Horizontal { p0, p1 }
                            } else {
                                SketchConstraint::Vertical { p0, p1 }
                            });
                            applied = true;
                        }
                    }
                } else if self.selected_points.len() >= 2 {
                    self.push_undo();
                    let p0 = self.selected_points[0];
                    for &pi in &self.selected_points[1..] {
                        self.sketch.constraints.push(if kind == ConstraintTool::Horizontal {
                            SketchConstraint::Horizontal { p0, p1: pi }
                        } else {
                            SketchConstraint::Vertical { p0, p1: pi }
                        });
                        applied = true;
                    }
                }
                if applied {
                    self.finish_constraint(if kind == ConstraintTool::Horizontal {
                        "Horizontal applied"
                    } else {
                        "Vertical applied"
                    })
                } else {
                    self.pending_constraint = Some(kind);
                    Ok(format!("Select entities for {kind:?}..."))
                }
            }
            ConstraintTool::Tangent => {
                if self.selected_curves.len() >= 2 {
                    self.push_undo();
                    for i in 1..self.selected_curves.len() {
                        self.sketch.constraints.push(SketchConstraint::Tangent {
                            curve_a: self.selected_curves[i - 1],
                            curve_b: self.selected_curves[i],
                        });
                    }
                    self.finish_constraint("Tangent applied")
                } else {
                    self.pending_constraint = Some(kind);
                    Ok(format!("Select entities for {kind:?}..."))
                }
            }
            ConstraintTool::Parallel => self.apply_parallel_cmd(),
            ConstraintTool::Midpoint => self.apply_midpoint_cmd(),
            ConstraintTool::Symmetric => self.apply_symmetric(),
        }
    }

    /// Two different lines to lay on each other: the one that stays (a reference if there is
    /// one) and the end points of the other.
    fn collinear_lines(&self, a: u32, b: u32) -> Option<(u32, [usize; 2])> {
        let ends = |id: u32| {
            self.sketch.curves.iter().find_map(|c| match *c {
                SketchCurve::Line { id: i, start_idx, end_idx } if i == id => Some([start_idx, end_idx]),
                _ => None,
            })
        };
        let (ea, eb) = (ends(a)?, ends(b)?);
        Some(if self.sketch.is_reference_curve(b) { (b, ea) } else { (a, eb) })
    }

    fn finish_constraint(&mut self, msg: &str) -> Result<String, String> {
        dedupe_constraints(&mut self.sketch.constraints, &self.sketch.curves);
        inventia_math::solve_sketch_constraints(&mut self.sketch.points, &mut self.sketch.curves, &self.sketch.constraints, 30);
        self.refresh_loops();
        self.selected_points.clear();
        self.selected_curves.clear();
        self.selected_constraints.clear();
        self.pending_constraint = None;
        Ok(msg.to_string())
    }

    pub fn apply_fix(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Fix)
    }

    pub fn apply_coincident(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Coincident)
    }

    pub fn apply_concentric(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Concentric)
    }

    pub fn apply_horizontal(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Horizontal)
    }

    pub fn apply_vertical(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Vertical)
    }

    pub fn apply_tangent(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Tangent)
    }

    pub fn apply_equal(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Equal)
    }

    pub fn apply_parallel_cmd(&mut self) -> Result<String, String> {
        let lines: Vec<u32> = self.selected_curves.iter().filter(|&&cid| {
            self.sketch.curves.iter().any(|c| c.id() == cid && matches!(c, SketchCurve::Line { .. }))
        }).copied().collect();

        if lines.len() >= 2 {
            self.push_undo();
            let first = lines[0];
            for &other in &lines[1..] {
                self.sketch.constraints.push(SketchConstraint::Parallel { curve_a: first, curve_b: other });
            }
            self.finish_constraint("Parallel applied")
        } else {
            self.tool = SketchTool::Select;
            self.active_constraint_tool = Some(ConstraintTool::Parallel);
            self.pending_constraint = Some(ConstraintTool::Parallel);
            Ok("Select two lines for Parallel...".into())
        }
    }

    pub fn apply_parallel(&mut self) -> Result<String, String> {
        self.apply_parallel_cmd()
    }

    pub fn apply_midpoint_cmd(&mut self) -> Result<String, String> {
        // Case A: 1 point and 1 line
        if self.selected_points.len() == 1 && self.selected_curves.len() == 1 {
            let cid = self.selected_curves[0];
            let is_line = self.sketch.curves.iter().any(|c| c.id() == cid && matches!(c, SketchCurve::Line { .. }));
            if !is_line {
                return Err("Midpoint requires a line".into());
            }
            let pt_idx = self.selected_points[0];
            self.push_undo();
            self.sketch.constraints.push(SketchConstraint::Midpoint { pt_idx, curve_id: cid });
            return self.finish_constraint("Midpoint applied");
        }

        // Case B: 1 line selected and 0 points selected -> create user point at midpoint
        if self.selected_points.is_empty() && self.selected_curves.len() == 1 {
            let cid = self.selected_curves[0];
            let line_pts = self.sketch.curves.iter().find_map(|c| {
                if let SketchCurve::Line { id, start_idx, end_idx } = *c && id == cid {
                    Some((self.sketch.points.get(start_idx).copied()?, self.sketch.points.get(end_idx).copied()?))
                } else {
                    None
                }
            });
            if let Some((p0, p1)) = line_pts {
                self.push_undo();
                let mid_pos = (p0 + p1) * 0.5;
                let pt_idx = self.sketch.points.len();
                self.sketch.points.push(mid_pos);
                self.sketch.user_points.push(pt_idx);
                self.sketch.constraints.push(SketchConstraint::Midpoint { pt_idx, curve_id: cid });
                return self.finish_constraint("Midpoint created on line");
            } else {
                return Err("Selected curve is not a line".into());
            }
        }

        // Case C: 3 points -> the one nearest the middle of the other two becomes their
        // midpoint, held on a construction line joining them (an existing line is reused).
        if self.selected_points.len() == 3 && self.selected_curves.is_empty() {
            let sel = [self.selected_points[0], self.selected_points[1], self.selected_points[2]];
            if sel.iter().any(|&p| p >= self.sketch.points.len()) || sel[0] == sel[1] || sel[1] == sel[2] || sel[0] == sel[2] {
                return Err("Midpoint needs three different points".into());
            }
            let pos = |i: usize| self.sketch.points[i];
            let (m, a, b) = [(sel[0], sel[1], sel[2]), (sel[1], sel[0], sel[2]), (sel[2], sel[0], sel[1])]
                .into_iter()
                .min_by(|x, y| {
                    let dx = (pos(x.0) - (pos(x.1) + pos(x.2)) * 0.5).length();
                    let dy = (pos(y.0) - (pos(y.1) + pos(y.2)) * 0.5).length();
                    dx.total_cmp(&dy)
                })
                .expect("three candidates");
            self.push_undo();
            let existing = self.sketch.curves.iter().find_map(|c| match *c {
                SketchCurve::Line { id, start_idx, end_idx }
                    if (start_idx == a && end_idx == b) || (start_idx == b && end_idx == a) =>
                {
                    Some(id)
                }
                _ => None,
            });
            let line_id = existing.unwrap_or_else(|| {
                let id = self.sketch.alloc_curve_id();
                self.sketch.curves.push(SketchCurve::Line { id, start_idx: a, end_idx: b });
                self.sketch.construction_curves.push(id);
                id
            });
            self.sketch.constraints.push(SketchConstraint::Midpoint { pt_idx: m, curve_id: line_id });
            return self.finish_constraint("Midpoint applied between two points");
        }

        // Case D: Wait for user input
        self.tool = SketchTool::Select;
        self.active_constraint_tool = Some(ConstraintTool::Midpoint);
        self.pending_constraint = Some(ConstraintTool::Midpoint);
        Ok("Select point and line, just a line, or three points for Midpoint...".into())
    }

    pub fn apply_midpoint(&mut self) -> Result<String, String> {
        self.apply_midpoint_cmd()
    }

    pub fn apply_symmetric_cmd(&mut self) -> Result<String, String> {
        self.trigger_constraint(ConstraintTool::Symmetric)
    }

    pub fn apply_symmetric(&mut self) -> Result<String, String> {
        // 3 points and no axis: one point centred between the other two is a midpoint.
        if self.selected_points.len() == 3 && self.selected_curves.is_empty() {
            return self.apply_midpoint_cmd();
        }
        // Case 1: 2 points and 1 curve (Line)
        if self.selected_points.len() == 2 && self.selected_curves.len() == 1 {
            let axis_id = self.selected_curves[0];
            let is_line = self
                .sketch
                .curves
                .iter()
                .any(|c| c.id() == axis_id && matches!(c, SketchCurve::Line { .. }));
            if !is_line {
                return Err("Symmetry axis must be a line".into());
            }
            let (p0, p1) = (self.selected_points[0], self.selected_points[1]);
            self.push_undo();
            self.sketch.constraints.push(SketchConstraint::Symmetric { p0, p1, axis_curve_id: axis_id });
            return self.finish_constraint("Symmetric applied to points");
        }

        // Case 2: 3 curves where last is Line axis
        if self.selected_curves.len() == 3 {
            self.plane_last();
            let axis_id = self.selected_curves[2];
            let is_line = self
                .sketch
                .curves
                .iter()
                .any(|c| c.id() == axis_id && matches!(c, SketchCurve::Line { .. }));
            if !is_line {
                return Err("Third selected curve must be a Line axis".into());
            }
            let c0 = self.sketch.curves.iter().find(|c| c.id() == self.selected_curves[0]).copied();
            let c1 = self.sketch.curves.iter().find(|c| c.id() == self.selected_curves[1]).copied();
            if let (Some(c0), Some(c1)) = (c0, c1) {
                match (c0, c1) {
                    (
                        SketchCurve::Line { start_idx: s0, end_idx: e0, .. },
                        SketchCurve::Line { start_idx: s1, end_idx: e1, .. },
                    ) => {
                        self.push_undo();
                        self.sketch.constraints.push(SketchConstraint::Symmetric {
                            p0: s0,
                            p1: s1,
                            axis_curve_id: axis_id,
                        });
                        self.sketch.constraints.push(SketchConstraint::Symmetric {
                            p0: e0,
                            p1: e1,
                            axis_curve_id: axis_id,
                        });
                        return self.finish_constraint("Symmetric applied to lines");
                    }
                    (
                        SketchCurve::Circle { id: id0, center_idx: c0_idx, .. },
                        SketchCurve::Circle { id: id1, center_idx: c1_idx, .. },
                    ) => {
                        self.push_undo();
                        self.sketch.constraints.push(SketchConstraint::Symmetric {
                            p0: c0_idx,
                            p1: c1_idx,
                            axis_curve_id: axis_id,
                        });
                        self.sketch.constraints.push(SketchConstraint::Equal {
                            curve_a: id0,
                            curve_b: id1,
                        });
                        return self.finish_constraint("Symmetric applied to circles");
                    }
                    (
                        SketchCurve::Arc { id: id0, center_idx: c0_idx, .. },
                        SketchCurve::Arc { id: id1, center_idx: c1_idx, .. },
                    ) => {
                        self.push_undo();
                        self.sketch.constraints.push(SketchConstraint::Symmetric {
                            p0: c0_idx,
                            p1: c1_idx,
                            axis_curve_id: axis_id,
                        });
                        self.sketch.constraints.push(SketchConstraint::Equal {
                            curve_a: id0,
                            curve_b: id1,
                        });
                        return self.finish_constraint("Symmetric applied to arcs");
                    }
                    _ => return Err("Selected curves must both be Lines or both be Circles/Arcs".into()),
                }
            }
        }

        self.pending_constraint = Some(ConstraintTool::Symmetric);
        Ok("Select 2 points and axis line, or 2 curves and axis line for Symmetric...".into())
    }

    /// The line of a plane in this sketch; `None` when the plane is parallel to it.
    fn plane_entity(&self, source: ExternalRefSource, plane: &PlaneFrame3) -> Option<ExternalRefEntity> {
        let (p0, p1) = crate::sketch_refs::plane_trace_uv(plane, &self.sketch.plane.frame())?;
        Some(ExternalRefEntity::Line { p0, p1, is_plane_axis: true, source })
    }

    /// Highlights a plane pointed at in 3D, unless something else is under the cursor.
    pub fn hover_plane(&mut self, source: ExternalRefSource, plane: &PlaneFrame3) -> bool {
        self.hovered_external.is_none()
            && self.plane_entity(source, plane).is_some_and(|ent| self.hover_external_entity(ent))
    }

    /// Selects (or unselects) a plane clicked in the tree as the line it makes in the sketch,
    /// for the waiting constraint / mirror or the next one.
    pub fn select_plane(&mut self, source: ExternalRefSource, plane: &PlaneFrame3) -> Result<(), &'static str> {
        let ent = self.plane_entity(source, plane).ok_or("This plane is parallel to the sketch, it makes no line in it")?;
        if !matches!(self.tool, SketchTool::Select | SketchTool::Mirror) {
            self.set_tool(SketchTool::Select);
        }
        self.select_external_entity(&ent);
        Ok(())
    }

    /// Of three selected curves (two and an axis), or a curve and a mirror axis: exactly one
    /// plane is the axis, whatever the order of the clicks.
    fn plane_last(&mut self) {
        let is_plane = |c: &u32| self.sketch.external_bindings.iter().any(|b| b.local_curve_id == Some(*c) && b.source.is_plane());
        if self.selected_curves.iter().filter(|c| is_plane(c)).count() == 1
            && let Some(i) = self.selected_curves.iter().position(is_plane)
        {
            let axis = self.selected_curves.remove(i);
            self.selected_curves.push(axis);
        }
    }

    pub fn apply_mirror(&mut self) -> Result<&'static str, &'static str> {
        if self.selected_curves.len() < 2 {
            self.tool = SketchTool::Mirror;
            return Err("Select curves then mirror axis line");
        }
        self.tool = SketchTool::Select;
        self.plane_last();
        let axis_id = *self.selected_curves.last().unwrap();
        let (sa, ea) = match self.sketch.curves.iter().find(|c| c.id() == axis_id) {
            Some(SketchCurve::Line { start_idx, end_idx, .. }) => (*start_idx, *end_idx),
            _ => return Err("Last selected curve must be a Line (axis)"),
        };
        if sa >= self.sketch.points.len() || ea >= self.sketch.points.len() {
            return Err("Invalid axis line points");
        }
        let (a0, a1) = (self.sketch.points[sa], self.sketch.points[ea]);
        let v = a1 - a0;
        if v.length_squared() < 1e-9 {
            return Err("Degenerate mirror axis");
        }
        let n = DVec2::new(-v.normalize().y, v.normalize().x);
        let refl = move |p: DVec2| p - 2.0 * (p - a0).dot(n) * n;

        self.push_undo();

        let curves: Vec<SketchCurve> = self.selected_curves[..self.selected_curves.len() - 1]
            .iter()
            .filter_map(|&cid| self.sketch.curves.iter().find(|c| c.id() == cid).copied())
            .collect();
        let mut pt_map = std::collections::HashMap::new();
        let mut new_c = Vec::new();
        let mut new_k = Vec::new();

        for cv in curves {
            let id = self.sketch.alloc_curve_id();
            match cv {
                SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                    new_c.push(SketchCurve::Line {
                        id,
                        start_idx: mirror_get_pt(&mut self.sketch, &mut pt_map, s, axis_id, refl),
                        end_idx: mirror_get_pt(&mut self.sketch, &mut pt_map, e, axis_id, refl),
                    });
                }
                SketchCurve::Spline { before_idx, start_idx, end_idx, after_idx, .. } => {
                    let mut to = |p| mirror_get_pt(&mut self.sketch, &mut pt_map, p, axis_id, refl);
                    new_c.push(SketchCurve::Spline { id, before_idx: to(before_idx), start_idx: to(start_idx), end_idx: to(end_idx), after_idx: to(after_idx) });
                }
                SketchCurve::Circle { id: orig, center_idx: c, radius_mm: r } => {
                    new_c.push(SketchCurve::Circle {
                        id,
                        center_idx: mirror_get_pt(&mut self.sketch, &mut pt_map, c, axis_id, refl),
                        radius_mm: r,
                    });
                    new_k.push(SketchConstraint::Equal { curve_a: orig, curve_b: id });
                }
                SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                    new_c.push(SketchCurve::Arc {
                        id,
                        center_idx: mirror_get_pt(&mut self.sketch, &mut pt_map, c, axis_id, refl),
                        start_idx: mirror_get_pt(&mut self.sketch, &mut pt_map, s, axis_id, refl),
                        end_idx: mirror_get_pt(&mut self.sketch, &mut pt_map, e, axis_id, refl),
                        ccw: !ccw,
                    });
                }
            }
        }
        self.sketch.curves.extend(new_c);
        self.sketch.constraints.extend(new_k);
        self.selected_curves.clear();
        self.selected_points.clear();
        self.refresh_loops();
        Ok("Mirrored geometry")
    }

    pub fn trim_curve_at(&mut self, cid: u32, click_uv: DVec2) {
        let curve_opt = self.sketch.curves.iter().find(|c| c.id() == cid).copied();
        let Some(curve) = curve_opt else { return; };
        let n_pts = self.sketch.points.len();
        let indices_ok = curve.points_used().all(|p| p < n_pts);
        if !indices_ok || self.sketch.is_reference_curve(cid) || !click_uv.is_finite() {
            return;
        }
        let intersections = intersect_curve_with_sketch(cid, &self.sketch.points, &self.sketch.curves);

        match curve {
            // Goes from point to point: the span between two of them is what can be taken out.
            SketchCurve::Spline { id, .. } => self.delete_curve_by_id(id),
            SketchCurve::Line { id, start_idx: s, end_idx: e } => {
                let p0 = self.sketch.points[s];
                let p1 = self.sketch.points[e];
                let v = p1 - p0;
                let l_sq = v.length_squared();
                if l_sq < 1e-9 || intersections.is_empty() {
                    self.delete_curve_by_id(id);
                    return;
                }

                let t_click = ((click_uv - p0).dot(v) / l_sq).clamp(0.0, 1.0);
                let mut params = Vec::with_capacity(intersections.len() + 2);
                params.push(0.0);
                for &t in &intersections {
                    if t > 1e-4 && t < 1.0 - 1e-4 {
                        params.push(t);
                    }
                }
                params.push(1.0);
                params.sort_by(|a, b| a.total_cmp(b));
                params.dedup_by(|a, b| (*a - *b).abs() < 1e-4);

                let mut interval = None;
                for i in 0..params.len() - 1 {
                    if t_click >= params[i] && t_click <= params[i + 1] {
                        interval = Some((i, params[i], params[i + 1]));
                        break;
                    }
                }

                let Some((idx, ta, tb)) = interval else {
                    self.delete_curve_by_id(id);
                    return;
                };

                let is_start = idx == 0;
                let is_end = idx == params.len() - 2;

                if is_start && is_end {
                    self.delete_curve_by_id(id);
                } else if is_start {
                    let pt_b = self.find_or_insert_point(p0 + v * tb, 1e-3).0;
                    if let Some(c) = self.sketch.curves.iter_mut().find(|c| c.id() == id) {
                        *c = SketchCurve::Line { id, start_idx: pt_b, end_idx: e };
                    }
                } else if is_end {
                    let pt_a = self.find_or_insert_point(p0 + v * ta, 1e-3).0;
                    if let Some(c) = self.sketch.curves.iter_mut().find(|c| c.id() == id) {
                        *c = SketchCurve::Line { id, start_idx: s, end_idx: pt_a };
                    }
                } else {
                    let pt_a = self.find_or_insert_point(p0 + v * ta, 1e-3).0;
                    let pt_b = self.find_or_insert_point(p0 + v * tb, 1e-3).0;
                    if let Some(c) = self.sketch.curves.iter_mut().find(|c| c.id() == id) {
                        *c = SketchCurve::Line { id, start_idx: s, end_idx: pt_a };
                    }
                    let id2 = self.sketch.alloc_curve_id();
                    self.sketch.curves.push(SketchCurve::Line { id: id2, start_idx: pt_b, end_idx: e });
                    if self.sketch.construction_curves.contains(&id) {
                        self.sketch.construction_curves.push(id2);
                    }
                }
            }
            SketchCurve::Circle { id, center_idx: c, radius_mm: r } => {
                if intersections.len() < 2 {
                    self.delete_curve_by_id(id);
                    return;
                }
                let cp = self.sketch.points[c];
                let click_th = normalize_angle((click_uv.y - cp.y).atan2(click_uv.x - cp.x));
                let n = intersections.len();
                let mut chosen_slice = None;
                for i in 0..n {
                    let th0 = intersections[i];
                    let th1 = intersections[(i + 1) % n];
                    let inside = if th1 > th0 {
                        click_th >= th0 && click_th <= th1
                    } else {
                        click_th >= th0 || click_th <= th1
                    };
                    if inside {
                        chosen_slice = Some((th0, th1));
                        break;
                    }
                }
                let Some((th_a, th_b)) = chosen_slice else {
                    self.delete_curve_by_id(id);
                    return;
                };

                let pt_start = self.find_or_insert_point(cp + DVec2::from_angle(th_b) * r, 1e-3).0;
                let pt_end = self.find_or_insert_point(cp + DVec2::from_angle(th_a) * r, 1e-3).0;
                if let Some(crv) = self.sketch.curves.iter_mut().find(|crv| crv.id() == id) {
                    *crv = SketchCurve::Arc { id, center_idx: c, start_idx: pt_start, end_idx: pt_end, ccw: true };
                }
            }
            SketchCurve::Arc { id, center_idx: c, start_idx: s, end_idx: e, ccw } => {
                if intersections.is_empty() {
                    self.delete_curve_by_id(id);
                    return;
                }
                let cp = self.sketch.points[c];
                let ps = self.sketch.points[s];
                let pe = self.sketch.points[e];
                let r = (ps - cp).length();
                let th_s = normalize_angle((ps.y - cp.y).atan2(ps.x - cp.x));
                let th_e = normalize_angle((pe.y - cp.y).atan2(pe.x - cp.x));
                let click_th = normalize_angle((click_uv.y - cp.y).atan2(click_uv.x - cp.x));

                let mut arc_pts = vec![th_s];
                for &th in &intersections {
                    if is_angle_on_arc(th, th_s, th_e, ccw) {
                        arc_pts.push(th);
                    }
                }
                arc_pts.push(th_e);
                arc_pts.sort_by(|&a, &b| {
                    let d_a = arc_diff(th_s, a, ccw).abs();
                    let d_b = arc_diff(th_s, b, ccw).abs();
                    d_a.total_cmp(&d_b)
                });
                arc_pts.dedup_by(|a, b| (*a - *b).abs() < 1e-4);

                let mut interval = None;
                for i in 0..arc_pts.len() - 1 {
                    let ta = arc_pts[i];
                    let tb = arc_pts[i + 1];
                    if is_angle_on_arc(click_th, ta, tb, ccw) {
                        interval = Some((i, ta, tb));
                        break;
                    }
                }

                let Some((idx, ta, tb)) = interval else {
                    self.delete_curve_by_id(id);
                    return;
                };

                let is_start = idx == 0;
                let is_end = idx == arc_pts.len() - 2;

                if is_start && is_end {
                    self.delete_curve_by_id(id);
                } else if is_start {
                    let pt_b = self.find_or_insert_point(cp + DVec2::from_angle(tb) * r, 1e-3).0;
                    if let Some(crv) = self.sketch.curves.iter_mut().find(|crv| crv.id() == id) {
                        *crv = SketchCurve::Arc { id, center_idx: c, start_idx: pt_b, end_idx: e, ccw };
                    }
                } else if is_end {
                    let pt_a = self.find_or_insert_point(cp + DVec2::from_angle(ta) * r, 1e-3).0;
                    if let Some(crv) = self.sketch.curves.iter_mut().find(|crv| crv.id() == id) {
                        *crv = SketchCurve::Arc { id, center_idx: c, start_idx: s, end_idx: pt_a, ccw };
                    }
                } else {
                    let pt_a = self.find_or_insert_point(cp + DVec2::from_angle(ta) * r, 1e-3).0;
                    let pt_b = self.find_or_insert_point(cp + DVec2::from_angle(tb) * r, 1e-3).0;
                    if let Some(crv) = self.sketch.curves.iter_mut().find(|crv| crv.id() == id) {
                        *crv = SketchCurve::Arc { id, center_idx: c, start_idx: s, end_idx: pt_a, ccw };
                    }
                    let id2 = self.sketch.alloc_curve_id();
                    self.sketch.curves.push(SketchCurve::Arc { id: id2, center_idx: c, start_idx: pt_b, end_idx: e, ccw });
                    if self.sketch.construction_curves.contains(&id) {
                        self.sketch.construction_curves.push(id2);
                    }
                }
            }
        }
    }

    pub fn preview_trim_segments(&self, cid: u32, cur: DVec2) -> Vec<(DVec2, DVec2)> {
        let curve_opt = self.sketch.curves.iter().find(|c| c.id() == cid).copied();
        let Some(curve) = curve_opt else { return Vec::new(); };
        let intersections = intersect_curve_with_sketch(cid, &self.sketch.points, &self.sketch.curves);

        match curve {
            SketchCurve::Spline { .. } => curve.sample_polyline(&self.sketch.points, 0).windows(2).map(|w| (w[0], w[1])).collect(),
            SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
                let p0 = self.sketch.points[s];
                let p1 = self.sketch.points[e];
                let v = p1 - p0;
                let l_sq = v.length_squared();
                if l_sq < 1e-9 || intersections.is_empty() {
                    return vec![(p0, p1)];
                }
                let t_click = ((cur - p0).dot(v) / l_sq).clamp(0.0, 1.0);
                let mut params = Vec::with_capacity(intersections.len() + 2);
                params.push(0.0);
                for &t in &intersections {
                    if t > 1e-4 && t < 1.0 - 1e-4 {
                        params.push(t);
                    }
                }
                params.push(1.0);
                params.sort_by(|a, b| a.total_cmp(b));
                params.dedup_by(|a, b| (*a - *b).abs() < 1e-4);

                for i in 0..params.len() - 1 {
                    if t_click >= params[i] && t_click <= params[i + 1] {
                        return vec![(p0 + v * params[i], p0 + v * params[i + 1])];
                    }
                }
                vec![(p0, p1)]
            }
            SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
                let cp = self.sketch.points[c];
                if intersections.len() < 2 {
                    return (0..32).map(|i| {
                        (
                            cp + DVec2::from_angle(std::f64::consts::TAU * i as f64 / 32.0) * r,
                            cp + DVec2::from_angle(std::f64::consts::TAU * (i + 1) as f64 / 32.0) * r,
                        )
                    }).collect();
                }
                let click_th = normalize_angle((cur.y - cp.y).atan2(cur.x - cp.x));
                let n = intersections.len();
                for i in 0..n {
                    let th0 = intersections[i];
                    let th1 = intersections[(i + 1) % n];
                    let inside = if th1 > th0 {
                        click_th >= th0 && click_th <= th1
                    } else {
                        click_th >= th0 || click_th <= th1
                    };
                    if inside {
                        let diff = arc_diff(th0, th1, true);
                        let steps = 16;
                        return (0..steps).map(|s| {
                            let a = th0 + diff * (s as f64 / steps as f64);
                            let b = th0 + diff * ((s + 1) as f64 / steps as f64);
                            (cp + DVec2::from_angle(a) * r, cp + DVec2::from_angle(b) * r)
                        }).collect();
                    }
                }
                Vec::new()
            }
            SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
                let cp = self.sketch.points[c];
                let ps = self.sketch.points[s];
                let pe = self.sketch.points[e];
                let r = (ps - cp).length();
                let th_s = normalize_angle((ps.y - cp.y).atan2(ps.x - cp.x));
                let th_e = normalize_angle((pe.y - cp.y).atan2(pe.x - cp.x));
                let click_th = normalize_angle((cur.y - cp.y).atan2(cur.x - cp.x));

                let mut arc_pts = vec![th_s];
                for &th in &intersections {
                    if is_angle_on_arc(th, th_s, th_e, ccw) {
                        arc_pts.push(th);
                    }
                }
                arc_pts.push(th_e);
                arc_pts.sort_by(|&a, &b| {
                    let d_a = arc_diff(th_s, a, ccw).abs();
                    let d_b = arc_diff(th_s, b, ccw).abs();
                    d_a.total_cmp(&d_b)
                });
                arc_pts.dedup_by(|a, b| (*a - *b).abs() < 1e-4);

                for i in 0..arc_pts.len() - 1 {
                    let ta = arc_pts[i];
                    let tb = arc_pts[i + 1];
                    if is_angle_on_arc(click_th, ta, tb, ccw) {
                        let diff = arc_diff(ta, tb, ccw);
                        let steps = 16;
                        return (0..steps).map(|s| {
                            let a = ta + diff * (s as f64 / steps as f64);
                            let b = ta + diff * ((s + 1) as f64 / steps as f64);
                            (cp + DVec2::from_angle(a) * r, cp + DVec2::from_angle(b) * r)
                        }).collect();
                    }
                }
                Vec::new()
            }
        }
    }

    pub fn preview_segments(&self) -> Vec<(DVec2, DVec2)> {
        match self.tool {
            SketchTool::Offset => return self.preview_offset_segments(),
            SketchTool::LinearPattern => return self.preview_linear_pattern_segments(),
            SketchTool::CircularPattern => return self.preview_circular_pattern_segments(),
            _ => {}
        }
        let Some((cur, _)) = self.cursor_uv else {
            return Vec::new();
        };
        match self.tool {
            SketchTool::Line | SketchTool::TangentArc => self
                .chain_last_idx
                .and_then(|i| self.sketch.points.get(i))
                .map(|&p| match self.tangent_arc_to(cur).filter(|_| self.drawing_tangent_arc()) {
                    Some((_, center, ccw)) => arc_segments(center, p, cur, ccw),
                    None => vec![(p, cur)],
                })
                .unwrap_or_default(),
            SketchTool::Spline => {
                // The span so far bends with the next point: show both.
                let mut points = self.sketch.points.clone();
                points.push(cur);
                let mut through = self.spline_pts.clone();
                through.push(points.len() - 1);
                let spans = inventia_math::spline_through(&through, false, 0);
                spans.iter().rev().take(2).flat_map(|c| c.sample_polyline(&points, 0).windows(2).map(|w| (w[0], w[1])).collect::<Vec<_>>()).collect()
            }
            SketchTool::Rectangle => self
                .rect_start_uv
                .map(|p| {
                    vec![
                        (p, DVec2::new(cur.x, p.y)),
                        (DVec2::new(cur.x, p.y), cur),
                        (cur, DVec2::new(p.x, cur.y)),
                        (DVec2::new(p.x, cur.y), p),
                    ]
                })
                .unwrap_or_default(),
            SketchTool::Circle => self
                .circle_center_idx
                .and_then(|i| self.sketch.points.get(i))
                .map(|&c| {
                    let r = (cur - c).length();
                    (0..48)
                        .map(|i| {
                            (
                                c + DVec2::from_angle(std::f64::consts::TAU * i as f64 / 48.0) * r,
                                c + DVec2::from_angle(std::f64::consts::TAU * (i + 1) as f64 / 48.0) * r,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            SketchTool::Arc => self
                .arc_state
                .and_then(|(p1, p2)| {
                    let p1_uv = *self.sketch.points.get(p1)?;
                    if p2 == usize::MAX {
                        return Some(vec![(p1_uv, cur)]);
                    }
                    let p2_uv = *self.sketch.points.get(p2)?;
                    if (cur - p1_uv).length() < 1e-3 || (cur - p2_uv).length() < 1e-3 {
                        return Some(vec![(p1_uv, p2_uv)]);
                    }
                    let (c_uv, ccw) = compute_circumcenter_and_ccw(p1_uv, p2_uv, cur);
                    Some(arc_segments(c_uv, p1_uv, p2_uv, ccw))
                })
                .unwrap_or_default(),
            SketchTool::CenterPointArc => self
                .arc_state
                .and_then(|(c, s)| {
                    let pc = *self.sketch.points.get(c)?;
                    if s == usize::MAX {
                        return Some(vec![(pc, cur)]);
                    }
                    let ps = *self.sketch.points.get(s)?;
                    let (pe, ccw) = self.center_arc_end(pc, ps, cur);
                    Some(arc_segments(pc, ps, pe, ccw))
                })
                .unwrap_or_default(),
            SketchTool::Slot => match self.slot_state {
                Some((c0, None)) => vec![(c0, cur)],
                Some((c0, Some(c1))) => {
                    let half_w = dist_to_segment(cur, c0, c1).max(1.0);
                    let t = (c1 - c0).normalize();
                    let n = DVec2::new(-t.y, t.x);
                    let a0 = c0 + n * half_w;
                    let a1 = c1 + n * half_w;
                    let b1 = c1 - n * half_w;
                    let b0 = c0 - n * half_w;

                    let mut segs = vec![(c0, c1), (a0, a1), (b1, b0)];
                    // Arc right: c1, from b1 to a1 CCW
                    for i in 0..16 {
                        let t0 = -std::f64::consts::FRAC_PI_2 + (i as f64 / 16.0) * std::f64::consts::PI;
                        let t1 = -std::f64::consts::FRAC_PI_2 + ((i + 1) as f64 / 16.0) * std::f64::consts::PI;
                        let p_a = c1 + (t * t0.cos() + n * t0.sin()) * half_w;
                        let p_b = c1 + (t * t1.cos() + n * t1.sin()) * half_w;
                        segs.push((p_a, p_b));
                    }
                    // Arc left: c0, from a0 to b0 CCW
                    for i in 0..16 {
                        let t0 = std::f64::consts::FRAC_PI_2 + (i as f64 / 16.0) * std::f64::consts::PI;
                        let t1 = std::f64::consts::FRAC_PI_2 + ((i + 1) as f64 / 16.0) * std::f64::consts::PI;
                        let p_a = c0 + (t * t0.cos() + n * t0.sin()) * half_w;
                        let p_b = c0 + (t * t1.cos() + n * t1.sin()) * half_w;
                        segs.push((p_a, p_b));
                    }
                    segs
                }
                None => Vec::new(),
            },
            SketchTool::Trim => {
                if let Some(cid) = self.hovered_curve {
                    self.preview_trim_segments(cid, cur)
                } else if let Some((_, cid)) = self.find_curve_near(cur, 2.0) {
                    self.preview_trim_segments(cid, cur)
                } else {
                    Vec::new()
                }
            }
            SketchTool::Polygon => {
                if let Some(c_idx) = self.pending_point {
                    if let Some(&c) = self.sketch.points.get(c_idx) {
                        let r = (cur - c).length();
                        if r > 1e-3 {
                            let n = self.polygon_sides.clamp(3, 64) as usize;
                            let theta0 = (cur.y - c.y).atan2(cur.x - c.x);
                            let r_corner = if self.polygon_inscribed {
                                r
                            } else {
                                r / (std::f64::consts::PI / (n as f64)).cos()
                            };
                            let dth = std::f64::consts::TAU / (n as f64);
                            let mut segs = Vec::with_capacity(n + 32);
                            for i in 0..n {
                                let p1 = c + DVec2::from_angle(theta0 + i as f64 * dth) * r_corner;
                                let p2 = c + DVec2::from_angle(theta0 + (i + 1) as f64 * dth) * r_corner;
                                segs.push((p1, p2));
                            }
                            for i in 0..32 {
                                let p1 = c + DVec2::from_angle(std::f64::consts::TAU * i as f64 / 32.0) * r;
                                let p2 = c + DVec2::from_angle(std::f64::consts::TAU * (i + 1) as f64 / 32.0) * r;
                                segs.push((p1, p2));
                            }
                            segs
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            }
            // Only what a click would commit: one picked entity previews its own length /
            // diameter / radius at the cursor; hovered geometry adds nothing until clicked.
            SketchTool::SmartDimension => match self.dimension_preview() {
                Some(p) => dimension_shape_segments(p.kind, p.label_pos_uv, &self.sketch.points, &self.sketch.curves),
                None => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    pub fn refresh_loops(&mut self) {
        self.sketch.segments = self
            .sketch
            .curves
            .iter()
            .filter_map(|c| match *c {
                SketchCurve::Line { start_idx, end_idx, .. } => Some(SketchSegment { start_idx, end_idx }),
                _ => None,
            })
            .collect();
        let (classified, regions) = inventia_math::extract_sketch_regions_filtered(
            &self.sketch.points,
            &self.sketch.curves,
            &self.sketch.construction_curves,
        );
        self.sketch.closed_loops = classified.loops_ccw;
        self.sketch.regions = regions;
    }

    fn find_or_insert_point(&mut self, uv: DVec2, weld_tol: f64) -> (usize, bool) {
        if let Some(i) = self
            .sketch
            .points
            .iter()
            .position(|&p| (p - uv).length_squared() <= weld_tol.max(1e-3).powi(2))
        {
            (i, true)
        } else {
            let i = self.sketch.points.len();
            self.sketch.points.push(uv);
            (i, false)
        }
    }

    fn find_curve_near(&self, uv: DVec2, radius_mm: f64) -> Option<(SketchCurve, u32)> {
        self.sketch
            .curves
            .iter()
            .filter_map(|&c| curve_closest_point(&c, &self.sketch.points, uv).map(|(d, _)| (d, c)))
            .filter(|(d, _)| *d <= radius_mm)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, c)| (c, c.id()))
    }
}

/// Point-like snaps (endpoints, centers, midpoints, quadrants, origin) must be within this many
/// screen pixels of the cursor.
pub const POINT_SNAP_PX: f64 = 8.0;
/// Curve hits (on-curve snap, line/arc/circle selection) must be within this many pixels.
pub const CURVE_SNAP_PX: f64 = 6.0;
/// Horizontal / vertical inference guides.
pub const INFERENCE_SNAP_PX: f64 = 6.0;
/// Angle (degrees) within which a drawn line / arc is inferred tangent.
pub const TANGENT_INFER_DEG: f64 = 5.0;
/// Hover "wake" radius for inference anchors.
pub const WAKE_PX: f64 = 10.0;
/// Pointer travel before a press becomes a drag.
pub const DRAG_START_PX: f64 = 3.0;
/// Trim tool curve pick radius.
pub const TRIM_PICK_PX: f64 = 8.0;
/// Radius around a dimension's label position that counts as its label text (Smart Dimension).
pub const DIM_LABEL_PICK_PX: f64 = 12.0;
/// The viewport historically passed a hover "snap radius" of `0.014 * camera_distance`, which
/// is about this many pixels on a typical viewport. Used only when no exact metrics are set.
pub const LEGACY_SNAP_RADIUS_PX: f64 = 18.0;

/// Screen scale of the sketch view: converts pixel tolerances into model millimetres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SketchViewMetrics {
    /// Model millimetres per screen pixel at the sketch plane.
    pub mm_per_px: f64,
    /// Overlay unit used for constraint badges (must equal the renderer's value).
    pub overlay_pt_scale: f64,
}

impl SketchViewMetrics {
    /// Exact metrics from the camera (orthographic or perspective at the focus distance).
    pub fn from_camera(camera_distance_mm: f64, viewport_height_px: f64, fov_y_rad: f64) -> Self {
        let h = viewport_height_px.max(1.0);
        let mm_per_px = (2.0 * camera_distance_mm.max(1e-6) * (0.5 * fov_y_rad).tan() / h).max(1e-9);
        Self { mm_per_px, overlay_pt_scale: sketch_overlay_pt_scale(camera_distance_mm) }
    }

    /// Estimate from the legacy hover snap radius (`0.014 * camera_distance`).
    pub fn from_legacy_radius(snap_radius_mm: f64) -> Self {
        let r = if snap_radius_mm.is_finite() && snap_radius_mm > 0.0 { snap_radius_mm } else { 1.0 };
        Self { mm_per_px: r / LEGACY_SNAP_RADIUS_PX, overlay_pt_scale: sketch_overlay_pt_scale(r / 0.014) }
    }

    /// Converts a pixel distance to millimetres on the sketch plane.
    pub fn px(&self, pixels: f64) -> f64 {
        pixels * self.mm_per_px
    }
}

/// Category of a snap candidate; decides its pixel radius and its small priority bias.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapClass {
    Endpoint,
    Center,
    Origin,
    Midpoint,
    Quadrant,
    ExternalPoint,
    OnCurve,
    ExternalCurve,
    PlaneAxis,
}

impl SnapClass {
    pub fn is_point_like(self) -> bool {
        !matches!(self, Self::OnCurve | Self::ExternalCurve | Self::PlaneAxis)
    }

    /// Pixels added to the screen distance when ranking. Endpoint > center > midpoint >
    /// on-curve priority only matters among candidates at similar screen distance: a curve
    /// 1 px away beats an endpoint 7 px away.
    pub fn bias_px(self) -> f64 {
        match self {
            Self::Endpoint => 0.0,
            Self::Origin => 0.25,
            Self::Center => 0.5,
            Self::ExternalPoint => 0.75,
            Self::Midpoint => 1.0,
            Self::Quadrant => 1.5,
            Self::OnCurve => 4.0,
            Self::ExternalCurve => 4.25,
            Self::PlaneAxis => 5.0,
        }
    }

    pub fn radius_px(self) -> f64 {
        if self.is_point_like() { POINT_SNAP_PX } else { CURVE_SNAP_PX }
    }
}

/// Pure snap ranking: `candidates` are `(class, distance_mm)`; returns the index of the winner.
/// A candidate is eligible only within its class pixel radius; the winner minimises
/// `distance_px + bias_px` (ties keep the earlier candidate).
pub fn choose_snap(candidates: &[(SnapClass, f64)], mm_per_px: f64) -> Option<usize> {
    if !(mm_per_px.is_finite() && mm_per_px > 0.0) {
        return None;
    }
    let mut best: Option<(usize, f64)> = None;
    for (i, &(class, d_mm)) in candidates.iter().enumerate() {
        if !d_mm.is_finite() {
            continue;
        }
        let d_px = d_mm / mm_per_px;
        if d_px > class.radius_px() {
            continue;
        }
        let score = d_px + class.bias_px();
        if best.is_none_or(|(_, b)| score < b) {
            best = Some((i, score));
        }
    }
    best.map(|(i, _)| i)
}

#[derive(Clone, Debug)]
struct SnapCandidate {
    class: SnapClass,
    dist_mm: f64,
    kind: SnapKind,
    pos: DVec2,
    point: Option<usize>,
    curve: Option<u32>,
    external: Option<ExternalRefEntity>,
}

/// Which constraints may take the cursor in the current tool (see
/// [`ActiveSketchSession::constraint_pick_mode`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConstraintPickMode {
    All,
    BadgesOnly,
    DimensionLabels,
    None,
}

/// Local sketch entity under the cursor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickedEntity {
    Point(usize),
    Curve(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefKind {
    Point,
    Line,
    Circle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum RefGeom {
    Point(DVec2),
    Line(DVec2, DVec2),
    Circle(DVec2, f64),
}

/// Canonical identity of a geometric (non-dimension) constraint for duplicate detection.
fn constraint_key(c: &SketchConstraint) -> Option<(u8, u64, u64, u64)> {
    let pair = |a: u64, b: u64| if a <= b { (a, b) } else { (b, a) };
    Some(match *c {
        SketchConstraint::FixPoint { pt_idx, .. } => (0, pt_idx as u64, 0, 0),
        SketchConstraint::FixCurve { curve_id } => (1, u64::from(curve_id), 0, 0),
        SketchConstraint::Coincident { p0, p1 } => {
            let (a, b) = pair(p0 as u64, p1 as u64);
            (2, a, b, 0)
        }
        SketchConstraint::PointOnCurve { pt_idx, curve_id } => (3, pt_idx as u64, u64::from(curve_id), 0),
        SketchConstraint::Concentric { curve_a, curve_b } => {
            let (a, b) = pair(u64::from(curve_a), u64::from(curve_b));
            (4, a, b, 0)
        }
        SketchConstraint::Horizontal { p0, p1 } => {
            let (a, b) = pair(p0 as u64, p1 as u64);
            (5, a, b, 0)
        }
        SketchConstraint::Vertical { p0, p1 } => {
            let (a, b) = pair(p0 as u64, p1 as u64);
            (6, a, b, 0)
        }
        SketchConstraint::Parallel { curve_a, curve_b } => {
            let (a, b) = pair(u64::from(curve_a), u64::from(curve_b));
            (7, a, b, 0)
        }
        SketchConstraint::Midpoint { pt_idx, curve_id } => (8, pt_idx as u64, u64::from(curve_id), 0),
        SketchConstraint::Tangent { curve_a, curve_b } => {
            let (a, b) = pair(u64::from(curve_a), u64::from(curve_b));
            (9, a, b, 0)
        }
        SketchConstraint::Equal { curve_a, curve_b } => {
            let (a, b) = pair(u64::from(curve_a), u64::from(curve_b));
            (10, a, b, 0)
        }
        SketchConstraint::Symmetric { p0, p1, axis_curve_id } => {
            let (a, b) = pair(p0 as u64, p1 as u64);
            (11, a, b, u64::from(axis_curve_id))
        }
        SketchConstraint::Dimension { .. } => return None,
    })
}

/// Removes duplicate geometric constraints (also symmetric duplicates such as `Equal(a,b)` vs
/// `Equal(b,a)`) and degenerate self-relations (`Coincident(p,p)`, `Parallel(c,c)`, ...), and
/// point-on-curve relations that are implied because the point already belongs to the curve.
pub fn dedupe_constraints(constraints: &mut Vec<SketchConstraint>, curves: &[SketchCurve]) {
    let mut seen = std::collections::HashSet::new();
    constraints.retain(|c| {
        let degenerate = match *c {
            SketchConstraint::Coincident { p0, p1 }
            | SketchConstraint::Horizontal { p0, p1 }
            | SketchConstraint::Vertical { p0, p1 } => p0 == p1,
            SketchConstraint::Parallel { curve_a, curve_b }
            | SketchConstraint::Tangent { curve_a, curve_b }
            | SketchConstraint::Equal { curve_a, curve_b }
            | SketchConstraint::Concentric { curve_a, curve_b } => curve_a == curve_b,
            SketchConstraint::PointOnCurve { pt_idx, curve_id } => curves.iter().any(|cv| {
                cv.id() == curve_id
                    && matches!(*cv,
                        SketchCurve::Line { start_idx, end_idx, .. } if start_idx == pt_idx || end_idx == pt_idx)
            }),
            _ => false,
        };
        if degenerate {
            return false;
        }
        match constraint_key(c) {
            Some(k) => seen.insert(k),
            None => true,
        }
    });
}

pub fn project_pt_onto_line(pt: DVec2, p0: DVec2, p1: DVec2) -> DVec2 {
    let v = p1 - p0;
    let l_sq = v.length_squared();
    if l_sq < 1e-9 {
        p0
    } else {
        let t = (pt - p0).dot(v) / l_sq;
        p0 + v * t
    }
}

/// Which part of a circle a Smart Dimension click on it measures from, as
/// `DimensionKind` circle anchors: `0` centre, `1` inner / minimum (the rim point facing
/// `other_pt`), `2` outer / maximum (the far rim point). A click near the centre (inside half
/// the radius) is the centre; any click on the perimeter is a rim anchor: `1` when it lies
/// within 45 deg of the direction towards `other_pt`, `2` otherwise (far side or the sides).
pub fn calc_circle_anchor(center: DVec2, radius: f64, click_uv: DVec2, other_pt: DVec2) -> u8 {
    let w = click_uv - center;
    if w.length() < 0.5 * radius {
        return 0;
    }
    let v = other_pt - center;
    if v.length_squared() < 1e-9 {
        return 2;
    }
    if w.normalize().dot(v.normalize()) > std::f64::consts::FRAC_1_SQRT_2 {
        1 // Min
    } else {
        2 // Max
    }
}

pub fn compute_circumcenter_and_ccw(p1: DVec2, p2: DVec2, p3: DVec2) -> (DVec2, bool) {
    let m12 = (p1 + p2) * 0.5;
    let v12 = p2 - p1;
    let n12 = DVec2::new(-v12.y, v12.x);
    let m23 = (p2 + p3) * 0.5;
    let v23 = p3 - p2;
    let denom = n12.dot(v23);

    let c = if denom.abs() > 1e-6 {
        let t = (m23 - m12).dot(v23) / denom;
        m12 + n12 * t
    } else {
        // Collinear or nearly collinear: offset c far along perpendicular bisector
        let dir = if denom >= 0.0 { -1.0 } else { 1.0 };
        m12 + n12.normalize_or_zero() * (dir * 1e4)
    };

    let a1 = (p1.y - c.y).atan2(p1.x - c.x);
    let a2 = (p2.y - c.y).atan2(p2.x - c.x);
    let a3 = (p3.y - c.y).atan2(p3.x - c.x);

    let ccw = is_angle_on_arc(a3, a1, a2, true);
    (c, ccw)
}

pub fn pick_external_ref(cursor_uv: DVec2, pick_radius: f64, refs: &ProjectedSketchRefs) -> Option<ExternalRefEntity> {
    if let Some((pref, p)) = refs.find_nearest_point_ref(cursor_uv, pick_radius) {
        Some(ExternalRefEntity::Point { uv: p, source: pref.source })
    } else if let Some((ec, _)) = refs.find_nearest_curve(cursor_uv, pick_radius) {
        Some(ec)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinearDimOrientation {
    Horizontal,
    Vertical,
    Direct,
}

pub fn classify_linear_dim_orientation(p0: DVec2, p1: DVec2, cursor_uv: DVec2) -> LinearDimOrientation {
    let dx_pts = (p1.x - p0.x).abs();
    let dy_pts = (p1.y - p0.y).abs();

    if dy_pts < 1e-3 && dx_pts > 1e-3 {
        return LinearDimOrientation::Horizontal;
    }
    if dx_pts < 1e-3 && dy_pts > 1e-3 {
        return LinearDimOrientation::Vertical;
    }
    if dx_pts < 1e-3 && dy_pts < 1e-3 {
        return LinearDimOrientation::Direct;
    }

    let mid = (p0 + p1) * 0.5;
    let delta = cursor_uv - mid;
    let dx_cursor = delta.x.abs();
    let dy_cursor = delta.y.abs();

    if dy_cursor > dx_cursor * 1.4 {
        LinearDimOrientation::Horizontal
    } else if dx_cursor > dy_cursor * 1.4 {
        LinearDimOrientation::Vertical
    } else {
        LinearDimOrientation::Direct
    }
}

pub fn generate_linear_dim_preview_segments(p0: DVec2, p1: DVec2, cur: DVec2) -> Vec<(DVec2, DVec2)> {
    match classify_linear_dim_orientation(p0, p1, cur) {
        LinearDimOrientation::Horizontal => {
            let q0 = DVec2::new(p0.x, cur.y);
            let q1 = DVec2::new(p1.x, cur.y);
            vec![(p0, q0), (p1, q1), (q0, q1)]
        }
        LinearDimOrientation::Vertical => {
            let q0 = DVec2::new(cur.x, p0.y);
            let q1 = DVec2::new(cur.x, p1.y);
            vec![(p0, q0), (p1, q1), (q0, q1)]
        }
        LinearDimOrientation::Direct => {
            let v = p1 - p0;
            let len = v.length();
            if len > 1e-6 {
                let dir = v / len;
                let n = DVec2::new(-dir.y, dir.x);
                let offset = (cur - p0).dot(n);
                let p0_ext = p0 + n * offset;
                let p1_ext = p1 + n * offset;
                vec![(p0, p0_ext), (p1, p1_ext), (p0_ext, p1_ext)]
            } else {
                vec![(p0, cur)]
            }
        }
    }
}

/// Witness and dimension lines of a dimension of `kind` with its label at `label`, in the
/// same layout `inventia_render::sketch_render` draws the committed dimension (without
/// arrowheads): the Smart Dimension preview shows what the click will create.
pub fn dimension_shape_segments(kind: DimensionKind, label: DVec2, points: &[DVec2], curves: &[SketchCurve]) -> Vec<(DVec2, DVec2)> {
    let pt = |i: usize| points.get(i).copied();
    let curve = |id: u32| curves.iter().find(|c| c.id() == id).copied();
    let circle = |id: u32| -> Option<(DVec2, f64)> {
        let c = curve(id)?;
        Some((pt(c.center_idx()?)?, c.radius(points)?))
    };
    let line = |id: u32| -> Option<(DVec2, DVec2)> {
        match curve(id)? {
            SketchCurve::Line { start_idx, end_idx, .. } => Some((pt(start_idx)?, pt(end_idx)?)),
            _ => None,
        }
    };
    // Two witnesses from p0 / p1 up to the dimension line through `label` along `u`.
    let linear = |p0: DVec2, p1: DVec2, u: DVec2| -> Vec<(DVec2, DVec2)> {
        let n = DVec2::new(-u.y, u.x);
        let e0 = p0 + n * (label - p0).dot(n);
        let e1 = p1 + n * (label - p1).dot(n);
        vec![(p0, e0), (p1, e1), (e0, e1)]
    };
    let dir = |v: DVec2, fallback: DVec2| if v.length() >= 1e-6 { v.normalize() } else { fallback };
    // Dimension measured along the line (l0, l1) direction's normal between `from` (projected
    // onto the line) and `target`, slid along the line to the label.
    let along_line = |l0: DVec2, l1: DVec2, target: DVec2| -> Vec<(DVec2, DVec2)> {
        let v = l1 - l0;
        let len = v.length();
        if len < 1e-9 {
            return Vec::new();
        }
        let t = v / len;
        let s_tgt = (target - l0).dot(t);
        let p_proj = l0 + t * s_tgt;
        let offset_t = (label - p_proj).dot(t);
        let p_line = p_proj + t * offset_t;
        let p_target = target + t * offset_t;
        let mut segs = vec![(target, p_target), (p_line, p_target)];
        let s_line = s_tgt + offset_t;
        if s_line < 0.0 {
            segs.push((l0, p_line));
        } else if s_line > len {
            segs.push((l1, p_line));
        }
        segs
    };

    match kind {
        DimensionKind::Horizontal { p0, p1 } => match (pt(p0), pt(p1)) {
            (Some(a), Some(b)) => linear(a, b, DVec2::X),
            _ => Vec::new(),
        },
        DimensionKind::Vertical { p0, p1 } => match (pt(p0), pt(p1)) {
            (Some(a), Some(b)) => linear(a, b, DVec2::Y),
            _ => Vec::new(),
        },
        DimensionKind::Direct { p0, p1 } => match (pt(p0), pt(p1)) {
            (Some(a), Some(b)) if (b - a).length() >= 1e-6 => linear(a, b, (b - a).normalize()),
            _ => Vec::new(),
        },
        DimensionKind::Diameter { curve_id } | DimensionKind::Radius { curve_id } => {
            let Some((c, r)) = circle(curve_id) else { return Vec::new() };
            let v = label - c;
            if v.length() < 1e-6 || r <= 0.0 {
                return Vec::new();
            }
            let d = v.normalize();
            let rim = c + d * r;
            if v.length() > r {
                vec![(label, rim)]
            } else if matches!(kind, DimensionKind::Diameter { .. }) {
                vec![(c - d * r, rim)]
            } else {
                vec![(c, rim)]
            }
        }
        DimensionKind::LineLineDistance { line_a, line_b } => {
            let (Some((a0, a1)), Some((b0, b1))) = (line(line_a), line(line_b)) else { return Vec::new() };
            let va = a1 - a0;
            let len_a = va.length();
            if len_a < 1e-9 {
                return Vec::new();
            }
            let t_a = va / len_a;
            let n_a = DVec2::new(-t_a.y, t_a.x);
            let s_a = (label - a0).dot(t_a);
            let p_a = a0 + t_a * s_a;
            let p_b = p_a + n_a * (((b0 + b1) * 0.5) - a0).dot(n_a);
            let mut segs = vec![(p_a, p_b)];
            if s_a < 0.0 {
                segs.push((a0, p_a));
            } else if s_a > len_a {
                segs.push((a1, p_a));
            }
            let vb = b1 - b0;
            if vb.length() >= 1e-9 {
                let t_b = vb / vb.length();
                let s_b = (p_b - b0).dot(t_b);
                if s_b < 0.0 {
                    segs.push((b0, p_b));
                } else if s_b > vb.length() {
                    segs.push((b1, p_b));
                }
            }
            segs
        }
        DimensionKind::LinePointDistance { line_id, pt_idx } => match (line(line_id), pt(pt_idx)) {
            (Some((l0, l1)), Some(p)) => along_line(l0, l1, p),
            _ => Vec::new(),
        },
        DimensionKind::Angle { line_a, line_b } => {
            let (Some((a0, a1)), Some((b0, b1))) = (line(line_a), line(line_b)) else { return Vec::new() };
            let (va, vb) = (a1 - a0, b1 - b0);
            let denom = va.perp_dot(vb);
            if denom.abs() < 1e-9 || va.length() < 1e-9 || vb.length() < 1e-9 {
                return Vec::new();
            }
            let p_int = a0 + va * ((b0 - a0).perp_dot(vb) / denom);
            let v_lab = label - p_int;
            let r_arc = v_lab.length().clamp(6.0, 200.0);
            let ray_a = va.normalize() * if v_lab.dot(va) >= 0.0 { 1.0 } else { -1.0 };
            let ray_b = vb.normalize() * if v_lab.dot(vb) >= 0.0 { 1.0 } else { -1.0 };
            let ang_a = ray_a.y.atan2(ray_a.x);
            let diff = (ray_b.y.atan2(ray_b.x) - ang_a + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU) - std::f64::consts::PI;
            let at = |f: f64| p_int + DVec2::from_angle(ang_a + diff * f) * r_arc;
            let n = 24;
            let mut segs: Vec<(DVec2, DVec2)> = (0..n).map(|i| (at(i as f64 / n as f64), at((i + 1) as f64 / n as f64))).collect();
            segs.push((p_int, at(0.0)));
            segs.push((p_int, at(1.0)));
            segs
        }
        DimensionKind::CircleLineDistance { circle_id, line_id, circle_anchor } => {
            let (Some((c, r)), Some((l0, l1))) = (circle(circle_id), line(line_id)) else { return Vec::new() };
            let proj = project_pt_onto_line(c, l0, l1);
            let t = dir(l1 - l0, DVec2::X);
            let n = dir(c - proj, DVec2::new(-t.y, t.x));
            let anchor = match circle_anchor {
                1 => c - n * r,
                2 => c + n * r,
                _ => c,
            };
            along_line(l0, l1, anchor)
        }
        DimensionKind::CirclePointDistance { circle_id, pt_idx, circle_anchor } => {
            let (Some((c, r)), Some(p)) = (circle(circle_id), pt(pt_idx)) else { return Vec::new() };
            let u = dir(p - c, DVec2::X);
            let anchor = match circle_anchor {
                1 => c + u * r,
                2 => c - u * r,
                _ => c,
            };
            if (p - anchor).length() < 1e-6 {
                return Vec::new();
            }
            linear(anchor, p, (p - anchor).normalize())
        }
        DimensionKind::CircleCircleDistance { circle_a, circle_b, anchor_a, anchor_b } => {
            let (Some((ca, ra)), Some((cb, rb))) = (circle(circle_a), circle(circle_b)) else { return Vec::new() };
            let u = dir(cb - ca, DVec2::X);
            let pa = match anchor_a {
                1 => ca + u * ra,
                2 => ca - u * ra,
                _ => ca,
            };
            let pb = match anchor_b {
                1 => cb - u * rb,
                2 => cb + u * rb,
                _ => cb,
            };
            if (pb - pa).length() < 1e-6 {
                return Vec::new();
            }
            linear(pa, pb, (pb - pa).normalize())
        }
    }
}

#[derive(Clone, Debug)]
pub struct ChainedOffsetLine {
    pub source_cid: u32,
    pub p_start: DVec2,
    pub p_end: DVec2,
}

#[derive(Clone, Debug)]
pub struct ChainedOffsetChain {
    pub is_closed: bool,
    pub lines: Vec<ChainedOffsetLine>,
}

fn intersect_infinite_lines(p0: DVec2, d0: DVec2, p1: DVec2, d1: DVec2) -> Option<DVec2> {
    let denom = d0.perp_dot(d1);
    if denom.abs() > 1e-4 {
        let t = (p1 - p0).perp_dot(d1) / denom;
        Some(p0 + d0 * t)
    } else {
        None
    }
}

pub fn compute_chained_offset_lines(
    points: &[DVec2],
    curves: &[SketchCurve],
    selected_ids: &[u32],
    d: f64,
) -> Vec<ChainedOffsetChain> {
    let mut line_curves = Vec::new();
    for &cid in selected_ids {
        if let Some(SketchCurve::Line { start_idx, end_idx, .. }) = curves.iter().find(|c| c.id() == cid)
            && *start_idx < points.len()
            && *end_idx < points.len()
        {
            line_curves.push((cid, *start_idx, *end_idx));
        }
    }

    if line_curves.is_empty() {
        return Vec::new();
    }

    let mut adj: std::collections::HashMap<usize, Vec<(u32, usize)>> = std::collections::HashMap::new();
    for &(cid, s, e) in &line_curves {
        adj.entry(s).or_default().push((cid, e));
        adj.entry(e).or_default().push((cid, s));
    }

    type RawChain = (bool, Vec<(u32, usize, usize)>);
    let mut visited_lines: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut chains_raw: Vec<RawChain> = Vec::new(); // (is_closed, [(cid, from_pt, to_pt)])

    // 1. Open chains (start from degree 1 vertices)
    for &(cid, s, e) in &line_curves {
        if visited_lines.contains(&cid) {
            continue;
        }
        let deg_s = adj.get(&s).map_or(0, |v| v.len());
        let deg_e = adj.get(&e).map_or(0, |v| v.len());
        if deg_s == 1 || deg_e == 1 {
            let start_pt = if deg_s == 1 { s } else { e };
            let mut current_pt = start_pt;
            let mut chain_segs = Vec::new();
            loop {
                let next_opt = adj.get(&current_pt).and_then(|neighbors| {
                    neighbors.iter().find(|(c, _)| !visited_lines.contains(c)).copied()
                });
                let Some((next_cid, next_pt)) = next_opt else { break; };
                visited_lines.insert(next_cid);
                chain_segs.push((next_cid, current_pt, next_pt));
                current_pt = next_pt;
            }
            if !chain_segs.is_empty() {
                chains_raw.push((false, chain_segs));
            }
        }
    }

    // 2. Closed cycles or remaining components
    for &(cid, s, _e) in &line_curves {
        if visited_lines.contains(&cid) {
            continue;
        }
        let loop_start_pt = s;
        let mut current_pt = s;
        let mut chain_segs = Vec::new();
        loop {
            let next_opt = adj.get(&current_pt).and_then(|neighbors| {
                neighbors.iter().find(|(c, _)| !visited_lines.contains(c)).copied()
            });
            let Some((next_cid, next_pt)) = next_opt else { break; };
            visited_lines.insert(next_cid);
            chain_segs.push((next_cid, current_pt, next_pt));
            current_pt = next_pt;
            if current_pt == loop_start_pt {
                break;
            }
        }
        if !chain_segs.is_empty() {
            let is_closed = chain_segs.len() >= 2 && chain_segs.first().unwrap().1 == chain_segs.last().unwrap().2;
            chains_raw.push((is_closed, chain_segs));
        }
    }

    let mut result_chains = Vec::new();

    for (is_closed, chain_segs) in chains_raw {
        let k = chain_segs.len();
        if k == 0 {
            continue;
        }

        struct SegInfo {
            cid: u32,
            ps: DVec2,
            pe: DVec2,
            dir: DVec2,
            norm: DVec2,
            a0: DVec2,
            a1: DVec2,
        }

        let mut seg_infos = Vec::with_capacity(k);
        for &(cid, from_pt, to_pt) in &chain_segs {
            let ps = points[from_pt];
            let pe = points[to_pt];
            let v = pe - ps;
            let len = v.length();
            let dir = if len > 1e-6 { v / len } else { DVec2::X };
            let norm = DVec2::new(-dir.y, dir.x);
            let a0 = ps + norm * d;
            let a1 = pe + norm * d;
            seg_infos.push(SegInfo { cid, ps, pe, dir, norm, a0, a1 });
        }

        if is_closed && k >= 2 {
            let mut corners = Vec::with_capacity(k);
            for i in 0..k {
                let next = (i + 1) % k;
                let s_curr = &seg_infos[i];
                let s_next = &seg_infos[next];
                let orig_corner = s_curr.pe;
                let p_corner = if let Some(p_inter) = intersect_infinite_lines(s_curr.a0, s_curr.dir, s_next.a0, s_next.dir) {
                    if (p_inter - orig_corner).length() <= d.abs() * 50.0 {
                        p_inter
                    } else {
                        (s_curr.a1 + s_next.a0) * 0.5
                    }
                } else {
                    (s_curr.a1 + s_next.a0) * 0.5
                };
                corners.push(p_corner);
            }

            let mut lines = Vec::with_capacity(k);
            for i in 0..k {
                let start_corner = corners[(i + k - 1) % k];
                let end_corner = corners[i];
                lines.push(ChainedOffsetLine {
                    source_cid: seg_infos[i].cid,
                    p_start: start_corner,
                    p_end: end_corner,
                });
            }

            result_chains.push(ChainedOffsetChain { is_closed: true, lines });
        } else if k == 1 {
            let s = &seg_infos[0];
            result_chains.push(ChainedOffsetChain {
                is_closed: false,
                lines: vec![ChainedOffsetLine {
                    source_cid: s.cid,
                    p_start: s.a0,
                    p_end: s.a1,
                }],
            });
        } else {
            let mut corners = Vec::with_capacity(k - 1);
            for i in 0..k - 1 {
                let s_curr = &seg_infos[i];
                let s_next = &seg_infos[i + 1];
                let orig_corner = s_curr.pe;
                let p_corner = if let Some(p_inter) = intersect_infinite_lines(s_curr.a0, s_curr.dir, s_next.a0, s_next.dir) {
                    if (p_inter - orig_corner).length() <= d.abs() * 50.0 {
                        p_inter
                    } else {
                        (s_curr.a1 + s_next.a0) * 0.5
                    }
                } else {
                    (s_curr.a1 + s_next.a0) * 0.5
                };
                corners.push(p_corner);
            }

            let mut lines = Vec::with_capacity(k);
            for i in 0..k {
                let p_start = if i == 0 { seg_infos[0].a0 } else { corners[i - 1] };
                let p_end = if i == k - 1 { seg_infos[k - 1].a1 } else { corners[i] };
                lines.push(ChainedOffsetLine {
                    source_cid: seg_infos[i].cid,
                    p_start,
                    p_end,
                });
            }

            result_chains.push(ChainedOffsetChain { is_closed: false, lines });
        }
    }

    result_chains
}

pub fn normalize_angle(mut a: f64) -> f64 {
    while a < 0.0 {
        a += std::f64::consts::TAU;
    }
    while a >= std::f64::consts::TAU {
        a -= std::f64::consts::TAU;
    }
    a
}

pub fn is_angle_on_arc(theta: f64, theta_start: f64, theta_end: f64, ccw: bool) -> bool {
    let diff = arc_diff(theta_start, theta_end, ccw);
    let mut cd = theta - theta_start;
    if ccw {
        while cd < 0.0 {
            cd += std::f64::consts::TAU;
        }
        while cd >= std::f64::consts::TAU {
            cd -= std::f64::consts::TAU;
        }
        cd <= diff + 1e-4
    } else {
        while cd > 0.0 {
            cd -= std::f64::consts::TAU;
        }
        while cd <= -std::f64::consts::TAU {
            cd += std::f64::consts::TAU;
        }
        cd >= diff - 1e-4
    }
}

pub fn intersect_curve_with_sketch(curve_id: u32, points: &[DVec2], curves: &[SketchCurve]) -> Vec<f64> {
    let Some(target) = curves.iter().find(|c| c.id() == curve_id).copied() else {
        return Vec::new();
    };

    match target {
        SketchCurve::Spline { .. } => Vec::new(),
        SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
            if s >= points.len() || e >= points.len() {
                return Vec::new();
            }
            let (p0, p1) = (points[s], points[e]);
            let d = p1 - p0;
            let l_sq = d.length_squared();
            if l_sq < 1e-9 {
                return Vec::new();
            }

            let mut intersections = Vec::new();
            for other in curves {
                if other.id() == curve_id {
                    continue;
                }
                match *other {
                    SketchCurve::Spline { .. } => {
                        for w in other.sample_polyline(points, 0).windows(2) {
                            let (v, d0) = (w[1] - w[0], w[0] - p0);
                            let cross = d.perp_dot(v);
                            if cross.abs() > 1e-12 {
                                let (t, u) = (d0.perp_dot(v) / cross, d0.perp_dot(d) / cross);
                                if t > 1e-4 && t < 1.0 - 1e-4 && (-1e-4..=1.0 + 1e-4).contains(&u) {
                                    intersections.push(t);
                                }
                            }
                        }
                    }
                    SketchCurve::Line { start_idx: os, end_idx: oe, .. } => {
                        if os >= points.len() || oe >= points.len() {
                            continue;
                        }
                        let (q0, q1) = (points[os], points[oe]);
                        let v = q1 - q0;
                        let cross = d.x * v.y - d.y * v.x;
                        if cross.abs() > 1e-8 {
                            let d0 = q0 - p0;
                            let t = (d0.x * v.y - d0.y * v.x) / cross;
                            let u = (d0.x * d.y - d0.y * d.x) / cross;
                            if t > 1e-4 && t < 1.0 - 1e-4 && (-1e-4..=1.0 + 1e-4).contains(&u) {
                                intersections.push(t);
                            }
                        }
                    }
                    SketchCurve::Circle { center_idx: oc, radius_mm: r, .. } => {
                        if oc >= points.len() {
                            continue;
                        }
                        let cp = points[oc];
                        let f = p0 - cp;
                        let a = d.dot(d);
                        let b = 2.0 * f.dot(d);
                        let c = f.dot(f) - r * r;
                        let disc = b * b - 4.0 * a * c;
                        if disc >= 0.0 {
                            let s_disc = disc.sqrt();
                            let t1 = (-b - s_disc) / (2.0 * a);
                            let t2 = (-b + s_disc) / (2.0 * a);
                            if t1 > 1e-4 && t1 < 1.0 - 1e-4 {
                                intersections.push(t1);
                            }
                            if t2 > 1e-4 && t2 < 1.0 - 1e-4 {
                                intersections.push(t2);
                            }
                        }
                    }
                    SketchCurve::Arc { center_idx: oc, start_idx: os, end_idx: oe, ccw, .. } => {
                        if oc >= points.len() || os >= points.len() || oe >= points.len() {
                            continue;
                        }
                        let cp = points[oc];
                        let ps = points[os];
                        let pe = points[oe];
                        let r = (ps - cp).length();
                        let th_s = normalize_angle((ps.y - cp.y).atan2(ps.x - cp.x));
                        let th_e = normalize_angle((pe.y - cp.y).atan2(pe.x - cp.x));

                        let f = p0 - cp;
                        let a = d.dot(d);
                        let b = 2.0 * f.dot(d);
                        let c = f.dot(f) - r * r;
                        let disc = b * b - 4.0 * a * c;
                        if disc >= 0.0 {
                            let s_disc = disc.sqrt();
                            let t1 = (-b - s_disc) / (2.0 * a);
                            let t2 = (-b + s_disc) / (2.0 * a);
                            for t in [t1, t2] {
                                if t > 1e-4 && t < 1.0 - 1e-4 {
                                    let pt = p0 + d * t;
                                    let th = normalize_angle((pt.y - cp.y).atan2(pt.x - cp.x));
                                    if is_angle_on_arc(th, th_s, th_e, ccw) {
                                        intersections.push(t);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            intersections.sort_by(|a, b| a.total_cmp(b));
            intersections.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
            intersections
        }
        SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
            if c >= points.len() {
                return Vec::new();
            }
            let cp = points[c];
            let mut angles = Vec::new();

            for other in curves {
                if other.id() == curve_id {
                    continue;
                }
                match *other {
                    SketchCurve::Spline { .. } => {
                        for w in other.sample_polyline(points, 0).windows(2) {
                            let (d, f) = (w[1] - w[0], w[0] - cp);
                            let (a, b, k) = (d.dot(d), 2.0 * f.dot(d), f.dot(f) - r * r);
                            let disc = b * b - 4.0 * a * k;
                            if a > 1e-18 && disc >= 0.0 {
                                for t in [(-b - disc.sqrt()) / (2.0 * a), (-b + disc.sqrt()) / (2.0 * a)] {
                                    if (-1e-4..=1.0 + 1e-4).contains(&t) {
                                        let q = f + d * t;
                                        angles.push(normalize_angle(q.y.atan2(q.x)));
                                    }
                                }
                            }
                        }
                    }
                    SketchCurve::Line { start_idx: os, end_idx: oe, .. } => {
                        if os >= points.len() || oe >= points.len() {
                            continue;
                        }
                        let (p0, p1) = (points[os], points[oe]);
                        let d = p1 - p0;
                        let f = p0 - cp;
                        let a = d.dot(d);
                        let b = 2.0 * f.dot(d);
                        let c_quad = f.dot(f) - r * r;
                        let disc = b * b - 4.0 * a * c_quad;
                        if disc >= 0.0 {
                            let s_disc = disc.sqrt();
                            let t1 = (-b - s_disc) / (2.0 * a);
                            let t2 = (-b + s_disc) / (2.0 * a);
                            for t in [t1, t2] {
                                if (-1e-4..=1.0 + 1e-4).contains(&t) {
                                    let pt = p0 + d * t;
                                    let th = normalize_angle((pt.y - cp.y).atan2(pt.x - cp.x));
                                    angles.push(th);
                                }
                            }
                        }
                    }
                    SketchCurve::Circle { center_idx: oc, radius_mm: r2, .. } => {
                        if oc >= points.len() {
                            continue;
                        }
                        let c2 = points[oc];
                        let dist = (c2 - cp).length();
                        if dist > 1e-5 && dist < r + r2 && dist > (r - r2).abs() {
                            let a = (r * r - r2 * r2 + dist * dist) / (2.0 * dist);
                            let h_sq = r * r - a * a;
                            if h_sq >= 0.0 {
                                let h = h_sq.sqrt();
                                let p_mid = cp + (c2 - cp) * (a / dist);
                                let n = DVec2::new(-(c2 - cp).y / dist, (c2 - cp).x / dist);
                                for pt in [p_mid + n * h, p_mid - n * h] {
                                    let th = normalize_angle((pt.y - cp.y).atan2(pt.x - cp.x));
                                    angles.push(th);
                                }
                            }
                        }
                    }
                    SketchCurve::Arc { center_idx: oc, start_idx: os, end_idx: oe, ccw, .. } => {
                        if oc >= points.len() || os >= points.len() || oe >= points.len() {
                            continue;
                        }
                        let c2 = points[oc];
                        let ps = points[os];
                        let pe = points[oe];
                        let r2 = (ps - c2).length();
                        let th_s = normalize_angle((ps.y - c2.y).atan2(ps.x - c2.x));
                        let th_e = normalize_angle((pe.y - c2.y).atan2(pe.x - c2.x));
                        let dist = (c2 - cp).length();
                        if dist > 1e-5 && dist < r + r2 && dist > (r - r2).abs() {
                            let a = (r * r - r2 * r2 + dist * dist) / (2.0 * dist);
                            let h_sq = r * r - a * a;
                            if h_sq >= 0.0 {
                                let h = h_sq.sqrt();
                                let p_mid = cp + (c2 - cp) * (a / dist);
                                let n = DVec2::new(-(c2 - cp).y / dist, (c2 - cp).x / dist);
                                for pt in [p_mid + n * h, p_mid - n * h] {
                                    let th2 = normalize_angle((pt.y - c2.y).atan2(pt.x - c2.x));
                                    if is_angle_on_arc(th2, th_s, th_e, ccw) {
                                        let th = normalize_angle((pt.y - cp.y).atan2(pt.x - cp.x));
                                        angles.push(th);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            angles.sort_by(|a, b| a.total_cmp(b));
            angles.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
            angles
        }
        SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
            if c >= points.len() || s >= points.len() || e >= points.len() {
                return Vec::new();
            }
            let cp = points[c];
            let ps = points[s];
            let pe = points[e];
            let r = (ps - cp).length();
            let th_s = normalize_angle((ps.y - cp.y).atan2(ps.x - cp.x));
            let th_e = normalize_angle((pe.y - cp.y).atan2(pe.x - cp.x));

            let temp_circle = SketchCurve::Circle { id: u32::MAX, center_idx: c, radius_mm: r };
            let mut test_curves = curves.to_vec();
            test_curves.push(temp_circle);
            let circle_angles = intersect_curve_with_sketch(u32::MAX, points, &test_curves);

            let mut valid_angles = Vec::new();
            for th in circle_angles {
                if is_angle_on_arc(th, th_s, th_e, ccw) {
                    let d_s = arc_diff(th_s, th, ccw).abs();
                    let d_e = arc_diff(th, th_e, ccw).abs();
                    if d_s > 1e-4 && d_e > 1e-4 {
                        valid_angles.push(th);
                    }
                }
            }
            valid_angles.sort_by(|a, b| {
                let da = arc_diff(th_s, *a, ccw).abs();
                let db = arc_diff(th_s, *b, ccw).abs();
                da.total_cmp(&db)
            });
            valid_angles.dedup_by(|a, b| (*a - *b).abs() < 1e-4);
            valid_angles
        }
    }
}

#[allow(dead_code)]
pub fn describe_constraint(c: &SketchConstraint) -> String {
    match *c {
        SketchConstraint::FixPoint { pt_idx, target_uv } => {
            format!("Fix Point #{pt_idx} at ({:.1}, {:.1})", target_uv.x, target_uv.y)
        }
        SketchConstraint::FixCurve { curve_id } => format!("Fix Curve #{curve_id}"),
        SketchConstraint::Coincident { p0, p1 } => format!("Coincident Pt #{p0} & Pt #{p1}"),
        SketchConstraint::PointOnCurve { pt_idx, curve_id } => {
            format!("Point #{pt_idx} on Curve #{curve_id}")
        }
        SketchConstraint::Concentric { curve_a, curve_b } => {
            format!("Concentric Curves #{curve_a} & #{curve_b}")
        }
        SketchConstraint::Horizontal { p0, p1 } => format!("Horizontal Pt #{p0} & Pt #{p1}"),
        SketchConstraint::Vertical { p0, p1 } => format!("Vertical Pt #{p0} & Pt #{p1}"),
        SketchConstraint::Tangent { curve_a, curve_b } => {
            format!("Tangent Curves #{curve_a} & #{curve_b}")
        }
        SketchConstraint::Equal { curve_a, curve_b } => {
            format!("Equal Curves #{curve_a} & #{curve_b}")
        }
        SketchConstraint::Parallel { curve_a, curve_b } => {
            format!("Parallel Curves #{curve_a} & #{curve_b}")
        }
        SketchConstraint::Midpoint { pt_idx, curve_id } => {
            format!("Midpoint Pt #{pt_idx} on Curve #{curve_id}")
        }
        SketchConstraint::Symmetric { p0, p1, axis_curve_id } => {
            format!("Symmetric Pt #{p0} & Pt #{p1} across Axis #{axis_curve_id}")
        }
        SketchConstraint::Dimension { id, kind, value_mm, driven, .. } => {
            let driven_str = if driven { " (Driven)" } else { "" };
            match kind {
                DimensionKind::Horizontal { p0, p1 } => {
                    format!("Dim #{id} Horizontal: {value_mm:.2} mm (Pt #{p0}..#{p1}){driven_str}")
                }
                DimensionKind::Vertical { p0, p1 } => {
                    format!("Dim #{id} Vertical: {value_mm:.2} mm (Pt #{p0}..#{p1}){driven_str}")
                }
                DimensionKind::Direct { p0, p1 } => {
                    format!("Dim #{id} Distance: {value_mm:.2} mm (Pt #{p0}..#{p1}){driven_str}")
                }
                DimensionKind::Diameter { curve_id } => {
                    format!("Dim #{id} Diameter: Ø{value_mm:.2} mm (Curve #{curve_id}){driven_str}")
                }
                DimensionKind::Radius { curve_id } => {
                    format!("Dim #{id} Radius: R{value_mm:.2} mm (Curve #{curve_id}){driven_str}")
                }
                DimensionKind::LineLineDistance { line_a, line_b } => {
                    format!("Dim #{id} Parallel Dist: {value_mm:.2} mm (Lines #{line_a} & #{line_b}){driven_str}")
                }
                DimensionKind::LinePointDistance { line_id, pt_idx } => {
                    format!("Dim #{id} Dist: {value_mm:.2} mm (Line #{line_id} to Pt #{pt_idx}){driven_str}")
                }
                DimensionKind::Angle { line_a, line_b } => {
                    format!("Dim #{id} Angle: {value_mm:.1}° (Lines #{line_a} & #{line_b}){driven_str}")
                }
                DimensionKind::CircleLineDistance { circle_id, line_id, circle_anchor } => {
                    let anchor_str = match circle_anchor { 1 => "Min", 2 => "Max", _ => "Center" };
                    format!("Dim #{id} Circle-Line ({anchor_str}): {value_mm:.2} mm (Circle #{circle_id} to Line #{line_id}){driven_str}")
                }
                DimensionKind::CirclePointDistance { circle_id, pt_idx, circle_anchor } => {
                    let anchor_str = match circle_anchor { 1 => "Min", 2 => "Max", _ => "Center" };
                    format!("Dim #{id} Circle-Pt ({anchor_str}): {value_mm:.2} mm (Circle #{circle_id} to Pt #{pt_idx}){driven_str}")
                }
                DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => {
                    format!("Dim #{id} Circle-Circle: {value_mm:.2} mm (Circles #{circle_a} & #{circle_b}){driven_str}")
                }
            }
        }
    }
}

pub fn constraint_entities(c: &SketchConstraint) -> (Vec<u32>, Vec<usize>) {
    match *c {
        SketchConstraint::FixPoint { pt_idx, .. } => (vec![], vec![pt_idx]),
        SketchConstraint::FixCurve { curve_id } => (vec![curve_id], vec![]),
        SketchConstraint::Coincident { p0, p1 } => (vec![], vec![p0, p1]),
        SketchConstraint::PointOnCurve { pt_idx, curve_id } => (vec![curve_id], vec![pt_idx]),
        SketchConstraint::Concentric { curve_a, curve_b } => (vec![curve_a, curve_b], vec![]),
        SketchConstraint::Parallel { curve_a, curve_b } => (vec![curve_a, curve_b], vec![]),
        SketchConstraint::Midpoint { pt_idx, curve_id } => (vec![curve_id], vec![pt_idx]),
        SketchConstraint::Horizontal { p0, p1 } => (vec![], vec![p0, p1]),
        SketchConstraint::Vertical { p0, p1 } => (vec![], vec![p0, p1]),
        SketchConstraint::Tangent { curve_a, curve_b } => (vec![curve_a, curve_b], vec![]),
        SketchConstraint::Equal { curve_a, curve_b } => (vec![curve_a, curve_b], vec![]),
        SketchConstraint::Symmetric { p0, p1, axis_curve_id } => (vec![axis_curve_id], vec![p0, p1]),
        SketchConstraint::Dimension { kind, .. } => match kind {
            DimensionKind::Horizontal { p0, p1 }
            | DimensionKind::Vertical { p0, p1 }
            | DimensionKind::Direct { p0, p1 } => (vec![], vec![p0, p1]),
            DimensionKind::Diameter { curve_id } | DimensionKind::Radius { curve_id } => {
                (vec![curve_id], vec![])
            }
            DimensionKind::LineLineDistance { line_a, line_b } => (vec![line_a, line_b], vec![]),
            DimensionKind::LinePointDistance { line_id, pt_idx } => (vec![line_id], vec![pt_idx]),
            DimensionKind::Angle { line_a, line_b } => (vec![line_a, line_b], vec![]),
            DimensionKind::CircleLineDistance { circle_id, line_id, .. } => (vec![circle_id, line_id], vec![]),
            DimensionKind::CirclePointDistance { circle_id, pt_idx, .. } => (vec![circle_id], vec![pt_idx]),
            DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => (vec![circle_a, circle_b], vec![]),
        },
    }
}

fn toggle_vec<T: PartialEq>(v: &mut Vec<T>, item: T) {
    if let Some(p) = v.iter().position(|x| *x == item) {
        v.remove(p);
    } else {
        v.push(item);
    }
}

fn mirror_get_pt(
    sketch: &mut SketchData,
    pt_map: &mut std::collections::HashMap<usize, usize>,
    orig_idx: usize,
    axis_id: u32,
    reflect_pt: impl Fn(DVec2) -> DVec2,
) -> usize {
    if let Some(&mir_idx) = pt_map.get(&orig_idx) {
        return mir_idx;
    }
    let mir_pos = reflect_pt(sketch.points[orig_idx]);
    let mir_idx = sketch.points.len();
    sketch.points.push(mir_pos);
    sketch.constraints.push(SketchConstraint::Symmetric {
        p0: orig_idx,
        p1: mir_idx,
        axis_curve_id: axis_id,
    });
    pt_map.insert(orig_idx, mir_idx);
    mir_idx
}

/// The arc from `start` to `end` as line segments (preview).
fn arc_segments(center: DVec2, start: DVec2, end: DVec2, ccw: bool) -> Vec<(DVec2, DVec2)> {
    let (a0, a1) = ((start - center).to_angle(), (end - center).to_angle());
    let diff = arc_diff(a0, a1, ccw);
    let r = (start - center).length();
    let n = ((48.0 * (diff.abs() / std::f64::consts::TAU)).ceil() as usize).max(4);
    let at = |i: usize| if i == n { end } else { center + DVec2::from_angle(a0 + i as f64 / n as f64 * diff) * r };
    (0..n).map(|i| (at(i), at(i + 1))).collect()
}

fn arc_diff(a0: f64, a1: f64, ccw: bool) -> f64 {
    let mut d = a1 - a0;
    if ccw {
        while d <= 0.0 {
            d += std::f64::consts::TAU;
        }
    } else {
        while d >= 0.0 {
            d -= std::f64::consts::TAU;
        }
    }
    d
}

/// `p` inside (or on) the convex quad `q` (either winding).
fn point_in_quad(p: DVec2, q: &[DVec2; 4]) -> bool {
    let crosses: Vec<f64> = (0..4).map(|k| (q[(k + 1) % 4] - q[k]).perp_dot(p - q[k])).collect();
    let eps = 1e-12;
    crosses.iter().all(|&c| c >= -eps) || crosses.iter().all(|&c| c <= eps)
}

/// Closed segments `a0-a1` and `b0-b1` intersect.
fn segments_intersect(a0: DVec2, a1: DVec2, b0: DVec2, b1: DVec2) -> bool {
    let o = |p: DVec2, q: DVec2, r: DVec2| (q - p).perp_dot(r - p);
    let (d1, d2, d3, d4) = (o(b0, b1, a0), o(b0, b1, a1), o(a0, a1, b0), o(a0, a1, b1));
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0)) && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0)) {
        return true;
    }
    let on = |p: DVec2, q: DVec2, r: DVec2, d: f64| d.abs() < 1e-12 && r.cmpge(p.min(q)).all() && r.cmple(p.max(q)).all();
    on(b0, b1, a0, d1) || on(b0, b1, a1, d2) || on(a0, a1, b0, d3) || on(a0, a1, b1, d4)
}

fn dist_to_segment(p: DVec2, a: DVec2, b: DVec2) -> f64 {
    let v = b - a;
    let l2 = v.length_squared();
    if l2 < 1e-9 {
        return (p - a).length();
    }
    let t = ((p - a).dot(v) / l2).clamp(0.0, 1.0);
    (p - (a + v * t)).length()
}

pub(crate) fn curve_closest_point(curve: &SketchCurve, points: &[DVec2], uv: DVec2) -> Option<(f64, DVec2)> {
    let pt = match *curve {
        SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
            let (p0, p1) = (*points.get(s)?, *points.get(e)?);
            let (v, l2) = (p1 - p0, (p1 - p0).length_squared());
            if l2 > 1e-9 {
                p0 + v * ((uv - p0).dot(v) / l2).clamp(0.0, 1.0)
            } else {
                p0
            }
        }
        SketchCurve::Spline { .. } => {
            let b = curve.bezier(points)?;
            inventia_math::bezier_at(&b, inventia_math::bezier_closest(&b, uv).0)
        }
        SketchCurve::Circle { center_idx: c, radius_mm: r, .. } => {
            let cp = *points.get(c)?;
            let d = uv - cp;
            if d.length() > 1e-9 {
                cp + d.normalize() * r
            } else {
                cp + DVec2::new(r, 0.0)
            }
        }
        SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
            let (cp, ps, pe) = (*points.get(c)?, *points.get(s)?, *points.get(e)?);
            let (r, d) = (0.5 * ((ps - cp).length() + (pe - cp).length()), uv - cp);
            let (a, a0, a1) = (d.y.atan2(d.x), (ps.y - cp.y).atan2(ps.x - cp.x), (pe.y - cp.y).atan2(pe.x - cp.x));
            let diff = arc_diff(a0, a1, ccw);
            let mut cd = a - a0;
            if ccw {
                while cd < 0.0 {
                    cd += std::f64::consts::TAU;
                }
            } else {
                while cd > 0.0 {
                    cd -= std::f64::consts::TAU;
                }
            }
            if (if ccw { cd <= diff } else { cd >= diff }) && d.length() > 1e-9 {
                cp + DVec2::from_angle(a) * r
            } else if (uv - ps).length_squared() < (uv - pe).length_squared() {
                ps
            } else {
                pe
            }
        }
    };
    Some(((uv - pt).length(), pt))
}

fn curve_midpoint(curve: &SketchCurve, points: &[DVec2]) -> Option<DVec2> {
    match *curve {
        SketchCurve::Line { start_idx: s, end_idx: e, .. } => {
            Some(0.5 * (*points.get(s)? + *points.get(e)?))
        }
        SketchCurve::Arc { center_idx: c, start_idx: s, end_idx: e, ccw, .. } => {
            let (cp, ps, pe) = (*points.get(c)?, *points.get(s)?, *points.get(e)?);
            let (a0, a1) = ((ps.y - cp.y).atan2(ps.x - cp.x), (pe.y - cp.y).atan2(pe.x - cp.x));
            Some(cp + DVec2::from_angle(a0 + 0.5 * arc_diff(a0, a1, ccw)) * (0.5 * ((ps - cp).length() + (pe - cp).length())))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_math::{DVec3, DatumPlane};
    use inventia_protocol::{
        BRepSceneMesh, DocumentSnapshot, FaceDescriptor, FaceSurfaceKind, PartBody, SketchPlaneRef,
    };

    fn session() -> ActiveSketchSession {
        ActiveSketchSession::new(SketchData::new(1, "T".into(), SketchPlaneRef::Datum(DatumPlane::Top)))
    }

    #[test]
    fn test_escape_after_first_line_click_leaves_zero_orphan_points() {
        let mut s = session();
        s.set_tool(SketchTool::Line);
        // Move cursor and click first point
        s.update_cursor(DVec2::new(10.0, 20.0), 1.0);
        s.on_left_click(1.0);
        assert_eq!(s.chain_last_idx, Some(0));
        assert_eq!(s.sketch.points.len(), 1);

        // User hits Escape
        s.cancel_or_escape();

        // Must leave 0 points!
        assert_eq!(s.sketch.points.len(), 0);
        assert_eq!(s.chain_last_idx, None);
    }

    #[test]
    fn test_cascade_delete_line_with_dimension() {
        let mut s = session();
        s.set_tool(SketchTool::Line);

        // Click line from (0,0) to (20,0)
        s.update_cursor(DVec2::ZERO, 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(20.0, 0.0), 1.0);
        s.on_left_click(1.0);
        assert_eq!(s.sketch.curves.len(), 1);
        let line_id = s.sketch.curves[0].id();

        // Add dimension
        s.set_tool(SketchTool::SmartDimension);
        s.update_cursor(DVec2::new(10.0, 0.0), 2.0);
        s.on_left_click(2.0); // PickedLine
        s.update_cursor(DVec2::new(10.0, 5.0), 2.0);
        s.on_left_click(2.0); // Commit

        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Dimension { .. })));

        // Now select the line and delete it
        s.set_tool(SketchTool::Select);
        s.selected_curves = vec![line_id];
        assert!(s.delete_selected_or_hovered());

        // Line and its dimension must be gone!
        assert_eq!(s.sketch.curves.len(), 0);
        assert_eq!(s.sketch.constraints.len(), 0);
        assert_eq!(s.sketch.points.len(), 0);

        // Draw a new line: it must NEVER inherit old dimension!
        s.set_tool(SketchTool::Line);
        s.update_cursor(DVec2::new(5.0, 5.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(15.0, 8.0), 1.0);
        s.on_left_click(1.0);

        assert_eq!(s.sketch.curves.len(), 1);
        assert_eq!(s.sketch.constraints.len(), 0);
        assert!(!s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Dimension { .. })));
    }

    #[test]
    fn test_equal_on_three_circles_and_symmetric() {
        let mut s = session();
        let (c0, c1, c2) = (
            s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(20.0, 0.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(40.0, 0.0), 1e-3).0,
        );
        let id0 = s.sketch.alloc_curve_id();
        let id1 = s.sketch.alloc_curve_id();
        let id2 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Circle { id: id0, center_idx: c0, radius_mm: 5.0 });
        s.sketch.curves.push(SketchCurve::Circle { id: id1, center_idx: c1, radius_mm: 8.0 });
        s.sketch.curves.push(SketchCurve::Circle { id: id2, center_idx: c2, radius_mm: 12.0 });

        // Select all 3 circles
        s.selected_curves = vec![id0, id1, id2];
        let res = s.apply_equal();
        assert!(res.is_ok());
        // Constraints must have 2 Equal constraints: id0 == id1, id0 == id2
        assert_eq!(s.sketch.constraints.len(), 2);
        // Radius of all circles after solve should be equal
        if let (SketchCurve::Circle { radius_mm: r0, .. }, SketchCurve::Circle { radius_mm: r1, .. }, SketchCurve::Circle { radius_mm: r2, .. }) =
            (s.sketch.curves[0], s.sketch.curves[1], s.sketch.curves[2])
        {
            assert!((r0 - r1).abs() < 1e-3);
            assert!((r0 - r2).abs() < 1e-3);
        } else {
            panic!("Expected circles");
        }

        // Test Symmetric across axis line
        let (sa, ea) = (
            s.find_or_insert_point(DVec2::new(0.0, -50.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(0.0, 50.0), 1e-3).0,
        );
        let axis_id = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: axis_id, start_idx: sa, end_idx: ea });
        s.sketch.constraints.push(SketchConstraint::FixCurve { curve_id: axis_id });

        let (p_left, p_right) = (
            s.find_or_insert_point(DVec2::new(-10.0, 15.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(12.0, 15.0), 1e-3).0,
        );
        s.selected_points = vec![p_left, p_right];
        s.selected_curves = vec![axis_id];
        assert!(s.apply_symmetric().is_ok());

        // Points should now be symmetrically placed across x = 0
        assert!((s.sketch.points[p_left].x + s.sketch.points[p_right].x).abs() < 1e-2);
    }

    #[test]
    fn test_two_stage_smart_dimension() {
        let mut s = session();
        // Line 1: (0, 0) -> (0, 20)
        let (s0, e0) = (
            s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(0.0, 20.0), 1e-3).0,
        );
        let l1 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l1, start_idx: s0, end_idx: e0 });

        // Line 2 (parallel): (10, 0) -> (10, 20)
        let (s1, e1) = (
            s.find_or_insert_point(DVec2::new(10.0, 0.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(10.0, 20.0), 1e-3).0,
        );
        let l2 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l2, start_idx: s1, end_idx: e1 });

        // Line 3 (angled): (0, 0) -> (20, 20)
        let (s2, e2) = (
            s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(20.0, 20.0), 1e-3).0,
        );
        let l3 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l3, start_idx: s2, end_idx: e2 });

        s.set_tool(SketchTool::SmartDimension);

        // Click l1 then l2 (parallel) -> LineLineDistance
        s.update_cursor(DVec2::new(0.0, 10.0), 1.0);
        s.on_left_click(1.0);
        assert!(matches!(s.dim_stage, DimStage::PickedLine { line_id, .. } if line_id == l1));
        s.update_cursor(DVec2::new(10.0, 10.0), 1.0);
        s.on_left_click(1.0);
        // The second pick waits for the placement click.
        assert!(s.sketch.constraints.is_empty());
        assert!(matches!(s.dim_stage, DimStage::Placing(_)));
        s.update_cursor(DVec2::new(5.0, 30.0), 1.0);
        assert!(s.on_left_click(1.0));

        assert_eq!(s.sketch.constraints.len(), 1);
        assert!(matches!(
            s.sketch.constraints[0],
            SketchConstraint::Dimension { kind: DimensionKind::LineLineDistance { line_a, line_b }, .. }
            if (line_a == l1 && line_b == l2) || (line_a == l2 && line_b == l1)
        ));

        // Click l1 then l3 (angled) -> Angle
        s.update_cursor(DVec2::new(0.0, 10.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(15.0, 15.0), 1.0);
        s.on_left_click(1.0);
        assert_eq!(s.sketch.constraints.len(), 1, "no commit on the second pick");
        s.update_cursor(DVec2::new(5.0, 30.0), 1.0);
        assert!(s.on_left_click(1.0));

        assert_eq!(s.sketch.constraints.len(), 2);
        assert!(matches!(
            s.sketch.constraints[1],
            SketchConstraint::Dimension { kind: DimensionKind::Angle { line_a, line_b }, .. }
            if (line_a == l1 && line_b == l3) || (line_a == l3 && line_b == l1)
        ));

        // Duplicate dimension on same line -> auto driven: true
        s.update_cursor(DVec2::new(0.0, 10.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(10.0, 5.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(5.0, 30.0), 1.0);
        s.on_left_click(1.0);

        assert_eq!(s.sketch.constraints.len(), 3);
        if let SketchConstraint::Dimension { driven, .. } = s.sketch.constraints[2] {
            assert!(driven, "Duplicate dimension should be marked driven");
        } else {
            panic!("Expected dimension");
        }
    }

    #[test]
    fn test_micro_undo_redo_steps() {
        let mut s = session();
        s.set_tool(SketchTool::Line);

        // Draw segment 1: (0,0) -> (10,0)
        s.update_cursor(DVec2::ZERO, 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(10.0, 0.0), 1.0);
        s.on_left_click(1.0);
        assert_eq!(s.sketch.curves.len(), 1);

        // Draw segment 2: (10,0) -> (10,10)
        s.update_cursor(DVec2::new(10.0, 10.0), 1.0);
        s.on_left_click(1.0);
        assert_eq!(s.sketch.curves.len(), 2);

        // Undo once -> removes segment 2
        assert!(s.can_undo());
        assert!(s.undo());
        assert_eq!(s.sketch.curves.len(), 1);

        // Redo -> restores segment 2
        assert!(s.can_redo());
        assert!(s.redo());
        assert_eq!(s.sketch.curves.len(), 2);

        // Add dimension
        s.set_tool(SketchTool::SmartDimension);
        s.update_cursor(DVec2::new(5.0, 0.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(5.0, 5.0), 1.0);
        s.on_left_click(1.0);
        let dim_pos = s
            .sketch
            .constraints
            .iter()
            .position(|c| matches!(c, SketchConstraint::Dimension { .. }))
            .expect("Expected dimension");
        let dim_id = match s.sketch.constraints[dim_pos] {
            SketchConstraint::Dimension { id, .. } => id,
            _ => unreachable!(),
        };

        // Edit dimension value
        assert!(s.set_dimension_value(dim_id, 25.0));
        if let SketchConstraint::Dimension { value_mm, .. } = s.sketch.constraints[dim_pos] {
            assert!((value_mm - 25.0).abs() < 1e-3);
        }

        // Undo value edit
        assert!(s.undo());
        if let SketchConstraint::Dimension { value_mm, .. } = s.sketch.constraints[dim_pos] {
            assert!((value_mm - 10.0).abs() < 1e-3);
        }
    }

    #[test]
    fn test_apply_coincident_point_on_circle_perimeter() {
        let mut s = session();
        s.set_tool(SketchTool::Circle);
        s.sketch.points.extend([DVec2::ZERO, DVec2::new(15.0, 0.0), DVec2::new(25.0, 0.0)]);
        s.sketch.curves.extend([
            SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 },
            SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
        ]);
        s.selected_points = vec![1];
        s.selected_curves = vec![1];
        assert!(
            s.apply_coincident().is_ok()
                && s.tool == SketchTool::Select
                && ((s.sketch.points[1] - s.sketch.points[0]).length() - 10.0).abs() < 1e-3
                && s.sketch.points[1] != s.sketch.points[0]
        );
    }

    #[test]
    fn test_apply_fix_locks_point_during_drag() {
        let mut s = session();
        s.sketch.points.extend([DVec2::ZERO, DVec2::new(10.0, 0.0)]);
        s.sketch.curves.push(SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 });
        s.selected_points = vec![0];
        assert!(s.apply_fix().is_ok() && s.tool == SketchTool::Select);
        s.on_left_press(DVec2::ZERO, 1.0);
        assert!(!s.is_dragging());
        s.on_left_press(DVec2::new(10.0, 0.0), 1.0);
        assert!(s.is_dragging());
        assert!(
            s.on_left_drag(DVec2::new(10.0, 5.0), 1.0)
                && s.sketch.points[0] == DVec2::ZERO
                && (s.sketch.points[1].y - 5.0).abs() < 1e-3
        );
        s.on_left_release(1.0);
        assert!(!s.is_dragging());
    }

    #[test]
    fn test_apply_mirror_reflects_and_maintains_symmetry() {
        let mut s = session();
        s.select_plane(Src::DatumPlane { plane: DatumPlane::Front }, &PlaneFrame3::from_datum(DatumPlane::Front)).unwrap();
        let axis_id = s.selected_curves[0];
        let (s0, s1, line_id) = (
            s.find_or_insert_point(DVec2::new(5.0, 10.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(15.0, 10.0), 1e-3).0,
            s.sketch.alloc_curve_id(),
        );
        s.sketch.curves.push(SketchCurve::Line { id: line_id, start_idx: s0, end_idx: s1 });
        s.selected_curves = vec![line_id, axis_id];
        assert!(s.apply_mirror().is_ok() && s.tool == SketchTool::Select && s.sketch.curves.len() == 3);
        if let SketchCurve::Line { start_idx: ms, end_idx: me, .. } = s.sketch.curves[2] {
            assert!((s.sketch.points[ms].y - (-10.0)).abs() < 1e-3 && (s.sketch.points[me].y - (-10.0)).abs() < 1e-3);
        } else {
            panic!("Expected line");
        }
        s.on_left_press(DVec2::new(5.0, 10.0), 1.0);
        assert!(s.on_left_drag(DVec2::new(5.0, 15.0), 1.0));
        if let SketchCurve::Line { start_idx: ms, .. } = s.sketch.curves[2] {
            assert!((s.sketch.points[ms].y - (-15.0)).abs() < 1e-2);
        }
    }

    #[test]
    fn test_projected_sketch_refs_from_snapshot() {
        let mut snapshot = DocumentSnapshot::default();
        let mesh = BRepSceneMesh {
            faces: vec![FaceDescriptor {
                face_id: 1,
                kind: FaceSurfaceKind::Cylinder {
                    axis_origin: DVec3::new(20.0, 30.0, 0.0),
                    axis_dir: DVec3::Z,
                    radius_mm: 4.5,
                },
                area_mm2: 100.0,
            }],
            ..Default::default()
        };
        snapshot.parts.push(PartBody {
            part_id: 1,
            name: "P".into(),
            color_rgba: [0.5; 4],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mate_references: Vec::new(),
            mass_props: inventia_protocol::PartMassProps::default(),
            info: Default::default(),
        });
        let refs = ProjectedSketchRefs::from_snapshot(0, PlaneFrame3::from_datum(DatumPlane::Top), &snapshot, true);
        assert!(
            refs.entities.iter().any(|e| matches!(
                e,
                ExternalRefEntity::Circle { center, radius_mm, .. }
                if (*center - DVec2::new(20.0, 30.0)).length() < 1e-3 && (*radius_mm - 4.5).abs() < 1e-3
            )) && refs.entities.iter().any(|e| matches!(e, ExternalRefEntity::Line { is_plane_axis: true, .. }))
        );
    }

    #[test]
    fn test_point_tool_and_user_points() {
        let mut s = session();
        s.set_tool(SketchTool::Point);
        s.update_cursor(DVec2::new(35.0, 45.0), 1.0);
        assert!(s.on_left_click(1.0));

        assert_eq!(s.sketch.points.len(), 1);
        assert_eq!(s.sketch.user_points, vec![0]);

        // Escape should NOT prune explicit user points!
        s.cancel_or_escape();
        assert_eq!(s.sketch.points.len(), 1);
        assert_eq!(s.sketch.user_points, vec![0]);
    }

    #[test]
    fn a_spline_goes_through_its_points_and_closes() {
        let draw = |pts: &[(f64, f64)]| {
            let mut s = session();
            s.snap_grid_mm = None;
            s.set_tool(SketchTool::Spline);
            for &(x, y) in pts {
                click_at(&mut s, DVec2::new(x, y));
            }
            s
        };
        let open = [(0.0, 0.0), (20.0, 13.0), (41.0, -7.0), (63.0, 5.0)];
        let s = draw(&open);
        assert_eq!((s.sketch.points.len(), s.sketch.curves.len(), s.sketch.regions.len()), (4, 3, 0));
        // Spans meet smoothly, and equal the ones made in one go.
        let made: Vec<_> = s.sketch.curves.iter().map(|c| c.bezier(&s.sketch.points).unwrap()).collect();
        for w in made.windows(2) {
            assert!((w[0][3] - w[0][2]).normalize().dot((w[1][1] - w[1][0]).normalize()) > 1.0 - 1e-9);
        }
        assert_eq!(s.sketch.curves, inventia_math::spline_through(&[0, 1, 2, 3], false, s.sketch.curves[0].id()));

        // Back on the first point: closed and smooth all round.
        let ring = [(30.0, 0.0), (0.0, 33.0), (-29.0, 1.0), (2.0, -31.0), (30.0, 0.0)];
        let mut s = draw(&ring);
        assert!(s.spline_pts.is_empty(), "done");
        assert_eq!((s.sketch.points.len(), s.sketch.regions.len()), (4, 1));
        assert_eq!(s.sketch.curves, inventia_math::spline_through(&[0, 1, 2, 3], true, s.sketch.curves[0].id()));
        // Without one span it is open, and the points it was shaped by are still there.
        s.set_tool(SketchTool::Trim);
        let on_it = inventia_math::bezier_at(&s.sketch.curves[0].bezier(&s.sketch.points).unwrap(), 0.5);
        assert!(click_at(&mut s, on_it));
        assert_eq!((s.sketch.points.len(), s.sketch.curves.len(), s.sketch.regions.len()), (4, 3, 0));
    }

    #[test]
    fn a_spline_takes_tangents_at_its_ends_only() {
        let mut s = session();
        s.snap_grid_mm = None;
        s.set_tool(SketchTool::Line);
        click_at(&mut s, DVec2::new(-40.0, 0.0));
        click_at(&mut s, DVec2::new(0.0, 0.0));
        s.set_tool(SketchTool::Spline);
        for (x, y) in [(0.0, 0.0), (22.0, 14.0), (45.0, 3.0)] {
            click_at(&mut s, DVec2::new(x, y));
        }
        s.set_tool(SketchTool::Select);
        let ids: Vec<u32> = s.sketch.curves.iter().map(SketchCurve::id).collect();
        s.selected_curves = vec![ids[0], ids[2]];
        assert!(s.apply_tangent().is_err(), "they do not touch");
        assert!(s.apply_equal().is_err());
        s.selected_curves = vec![ids[0], ids[1]];
        s.apply_tangent().unwrap();
        let k = &s.sketch;
        let (line, span) = (k.curves[0].end_directions(&k.points).unwrap(), k.curves[1].end_directions(&k.points).unwrap());
        assert!(line[1].1.dot(span[0].1) > 1.0 - 1e-6, "{line:?} {span:?}");
    }

    #[test]
    fn test_slot_tool_creation_and_constraints() {
        let mut s = session();
        s.set_tool(SketchTool::Slot);

        // Click 1: center 1 at (0, 0)
        s.update_cursor(DVec2::ZERO, 1.0);
        assert!(!s.on_left_click(1.0));
        assert!(matches!(s.slot_state, Some((c0, None)) if c0 == DVec2::ZERO));

        // Click 2: center 2 at (40, 0)
        s.update_cursor(DVec2::new(40.0, 0.0), 1.0);
        assert!(!s.on_left_click(1.0));
        assert!(matches!(s.slot_state, Some((c0, Some(c1))) if c0 == DVec2::ZERO && c1 == DVec2::new(40.0, 0.0)));

        // Click 3: width radius at (20, 10) (half_w = 10)
        s.update_cursor(DVec2::new(20.0, 10.0), 1.0);
        assert!(s.on_left_click(1.0));
        assert_eq!(s.slot_state, None);

        // 5 curves total: 1 centerline + 2 lines + 2 arcs
        assert_eq!(s.sketch.curves.len(), 5);
        // Centerline is in construction_curves
        assert_eq!(s.sketch.construction_curves.len(), 1);
        // 5 constraints: 4 Tangent + 1 Equal
        assert_eq!(s.sketch.constraints.len(), 5);
        assert_eq!(
            s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Tangent { .. })).count(),
            4
        );
        assert_eq!(
            s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Equal { .. })).count(),
            1
        );
        // Region formed!
        assert!(!s.sketch.closed_loops.is_empty());
    }

    #[test]
    fn test_offset_tool_lines_and_circles() {
        let mut s = session();
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(20.0, 0.0), 1e-3).0;
        let line_id = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: line_id, start_idx: p0, end_idx: p1 });

        s.selected_curves = vec![line_id];
        s.offset_distance_mm = 5.0;
        s.offset_flipped = false;
        let res = s.apply_offset_to_selection();
        assert_eq!(res, Ok(1));
        assert_eq!(s.sketch.curves.len(), 2);

        // The offset line should have y = 5.0
        if let SketchCurve::Line { start_idx: os, end_idx: oe, .. } = s.sketch.curves[1] {
            assert!((s.sketch.points[os].y - 5.0).abs() < 1e-3);
            assert!((s.sketch.points[oe].y - 5.0).abs() < 1e-3);
        } else {
            panic!("Expected line");
        }
    }

    #[test]
    fn the_grid_counts_along_an_axis_of_the_sketch() {
        let mut s = session();
        s.set_refs(ProjectedSketchRefs::from_snapshot(0, PlaneFrame3::from_datum(DatumPlane::Top), &DocumentSnapshot::default(), false));
        s.set_tool(SketchTool::Line);
        for (raw, grid, snapped) in [([19.9, 0.05], Some(1.0), [20.0, 0.0]), ([0.05, -7.3], Some(0.5), [0.0, -7.5]), ([19.9, 0.05], None, [19.9, 0.0])] {
            s.snap_grid_mm = grid;
            s.update_cursor(DVec2::from_array(raw), 1.0);
            assert_eq!(s.active_snap, Some(SnapKind::PlaneAxis));
            assert!(s.cursor_uv.unwrap().0.distance(DVec2::from_array(snapped)) < 1e-9, "{:?}", s.cursor_uv);
        }
        // The same once the line is part of the sketch, here at a height off the grid.
        s.set_refs(ProjectedSketchRefs::default());
        s.sketch.points = vec![DVec2::new(-0.4, 5.3), DVec2::new(40.0, 5.3)];
        s.sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        s.snap_grid_mm = Some(1.0);
        s.update_cursor(DVec2::new(12.4, 5.35), 1.0);
        assert_eq!(s.active_snap, Some(SnapKind::OnCurve(1)));
        assert!(s.cursor_uv.unwrap().0.distance(DVec2::new(12.0, 5.3)) < 1e-9, "{:?}", s.cursor_uv);
    }

    #[test]
    fn test_dimension_against_plane_axis() {
        let mut s = session();
        let refs = ProjectedSketchRefs::from_snapshot(0, PlaneFrame3::from_datum(DatumPlane::Top), &DocumentSnapshot::default(), false);
        s.set_refs(refs);

        // Draw a tilted line: (10, 10) -> (30, 20)
        let (p0, p1) = (
            s.find_or_insert_point(DVec2::new(10.0, 10.0), 1e-3).0,
            s.find_or_insert_point(DVec2::new(30.0, 20.0), 1e-3).0,
        );
        let line_id = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: line_id, start_idx: p0, end_idx: p1 });

        s.set_tool(SketchTool::SmartDimension);
        // Click tilted line
        s.update_cursor(DVec2::new(20.0, 15.0), 1.0);
        s.on_left_click(1.0);
        assert!(matches!(s.dim_stage, DimStage::PickedLine { line_id: lid, .. } if lid == line_id));

        // Click Horizontal Plane Axis at (50.0, 0.0): picked, placed by the next click.
        s.update_cursor(DVec2::new(50.0, 0.0), 1.0);
        assert!(!s.on_left_click(1.0));
        assert!(matches!(s.dim_stage, DimStage::Placing(_)));
        s.update_cursor(DVec2::new(40.0, 25.0), 1.0);
        assert!(s.on_left_click(1.0));

        // Angle dimension between line and materialized horizontal plane axis!
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Dimension { kind: DimensionKind::Angle { .. }, .. })));
    }

    #[test]
    fn test_trim_tool_splitting_line() {
        let mut s = session();
        s.set_tool(SketchTool::Line);

        // Horizontal line: (0, 0) -> (30, 0)
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(30.0, 0.0), 1e-3).0;
        let l_h = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l_h, start_idx: p0, end_idx: p1 });

        // Vertical intersecting line 1: (10, -10) -> (10, 10)
        let q0 = s.find_or_insert_point(DVec2::new(10.0, -10.0), 1e-3).0;
        let q1 = s.find_or_insert_point(DVec2::new(10.0, 10.0), 1e-3).0;
        let l_v1 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l_v1, start_idx: q0, end_idx: q1 });

        // Vertical intersecting line 2: (20, -10) -> (20, 10)
        let r0 = s.find_or_insert_point(DVec2::new(20.0, -10.0), 1e-3).0;
        let r1 = s.find_or_insert_point(DVec2::new(20.0, 10.0), 1e-3).0;
        let l_v2 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l_v2, start_idx: r0, end_idx: r1 });

        // Verify intersections on l_h: t = 10/30 (0.333), t = 20/30 (0.667)
        let ts = intersect_curve_with_sketch(l_h, &s.sketch.points, &s.sketch.curves);
        assert_eq!(ts.len(), 2);
        assert!((ts[0] - 1.0 / 3.0).abs() < 1e-3);
        assert!((ts[1] - 2.0 / 3.0).abs() < 1e-3);

        // Trim middle segment [10, 20] by clicking at (15, 0)
        s.set_tool(SketchTool::Trim);
        s.trim_curve_at(l_h, DVec2::new(15.0, 0.0));

        // l_h should be split into 2 lines: [0, 10] and [20, 30]
        // Total lines now = 4 (2 verticals + 2 horizontal segments)
        assert_eq!(s.sketch.curves.len(), 4);

        // Trim an isolated line with 0 intersections -> gets deleted
        let iso_0 = s.find_or_insert_point(DVec2::new(100.0, 100.0), 1e-3).0;
        let iso_1 = s.find_or_insert_point(DVec2::new(110.0, 100.0), 1e-3).0;
        let iso_id = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: iso_id, start_idx: iso_0, end_idx: iso_1 });
        assert_eq!(s.sketch.curves.len(), 5);
        s.trim_curve_at(iso_id, DVec2::new(105.0, 100.0));
        assert_eq!(s.sketch.curves.len(), 4);
    }

    #[test]
    fn test_polygon_tool_hexagon() {
        let mut s = session();
        s.set_tool(SketchTool::Polygon);
        s.polygon_sides = 6;
        s.polygon_inscribed = true;

        // Click 1: Center at (0, 0)
        s.update_cursor(DVec2::ZERO, 1.0);
        assert!(!s.on_left_click(1.0));
        assert!(s.pending_point.is_some());

        // Click 2: Radius at (10, 0)
        s.update_cursor(DVec2::new(10.0, 0.0), 1.0);
        assert!(s.on_left_click(1.0));
        assert!(s.pending_point.is_none());

        // Hexagon has 6 lines + 1 construction circle = 7 curves
        assert_eq!(s.sketch.curves.len(), 7);
        assert_eq!(s.sketch.construction_curves.len(), 1);

        // Constraints: 6 PointOnCurve + 5 Equal = 11 constraints
        let poc_count = s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::PointOnCurve { .. })).count();
        let eq_count = s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Equal { .. })).count();
        assert_eq!(poc_count, 6);
        assert_eq!(eq_count, 5);

        // Regular closed loop formed
        assert!(!s.sketch.closed_loops.is_empty());
    }

    #[test]
    fn test_apply_midpoint_cmd_on_line() {
        let mut s = session();
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(20.0, 0.0), 1e-3).0;
        let lid = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: lid, start_idx: p0, end_idx: p1 });

        // Select line, 0 points selected -> Case B creates new user point at midpoint
        s.selected_curves = vec![lid];
        s.selected_points = Vec::new();
        let res = s.apply_midpoint_cmd();
        assert!(res.is_ok());

        assert_eq!(s.sketch.user_points.len(), 1);
        let mid_idx = s.sketch.user_points[0];
        assert!((s.sketch.points[mid_idx] - DVec2::new(10.0, 0.0)).length() < 1e-3);
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Midpoint { pt_idx, curve_id } if *pt_idx == mid_idx && *curve_id == lid)));

        // Test apply_parallel_cmd
        let q0 = s.find_or_insert_point(DVec2::new(0.0, 10.0), 1e-3).0;
        let q1 = s.find_or_insert_point(DVec2::new(20.0, 15.0), 1e-3).0;
        let lid2 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: lid2, start_idx: q0, end_idx: q1 });

        s.selected_curves = vec![lid, lid2];
        let p_res = s.apply_parallel_cmd();
        assert!(p_res.is_ok());
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Parallel { curve_a, curve_b } if (*curve_a == lid && *curve_b == lid2) || (*curve_a == lid2 && *curve_b == lid))));
    }

    #[test]
    fn test_offset_bidirectional_creates_parallel_lines_and_dimension() {
        let mut s = session();
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(30.0, 0.0), 1e-3).0;
        let lid = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: lid, start_idx: p0, end_idx: p1 });

        s.selected_curves = vec![lid];
        s.offset_distance_mm = 5.0;
        s.offset_bidirectional = true;

        let res = s.apply_offset_to_selection();
        assert_eq!(res, Ok(2));
        assert_eq!(s.sketch.curves.len(), 3);

        // 2 parallel constraints + 2 driving dimensions
        let par_count = s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Parallel { .. })).count();
        let dim_count = s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Dimension { kind: DimensionKind::LineLineDistance { .. }, .. })).count();
        assert_eq!(par_count, 2);
        assert_eq!(dim_count, 2);
    }

    #[test]
    fn test_calc_circle_anchor_and_expression_eval() {
        let center = DVec2::new(0.0, 0.0);
        let radius = 10.0;
        let other_pt = DVec2::new(30.0, 0.0);

        // Click near perimeter (10, 0)
        assert_eq!(calc_circle_anchor(center, radius, DVec2::new(9.5, 0.0), other_pt), 1);
        // Click far perimeter (-10, 0)
        assert_eq!(calc_circle_anchor(center, radius, DVec2::new(-9.5, 0.0), other_pt), 2);
        // Click center (0, 0)
        assert_eq!(calc_circle_anchor(center, radius, DVec2::new(1.0, 0.0), other_pt), 0);

        let mut s = session();
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(10.0, 0.0), 1e-3).0;
        s.sketch.curves.push(SketchCurve::Line { id: 1, start_idx: p0, end_idx: p1 });

        let dim_id = 99;
        s.sketch.constraints.push(SketchConstraint::Dimension {
            id: dim_id,
            kind: DimensionKind::Direct { p0, p1 },
            value_mm: 10.0,
            label_pos_uv: DVec2::new(5.0, 5.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        let vars = vec![inventia_math::StudioVariable {
            name: "thick".into(),
            value_mm: 12.5,
            expression: "12.5".into(),
            is_angle: false,
            configurable: false,
        }];
        let res = s.update_dimension_expression(dim_id, "thick * 2", &vars);
        assert_eq!(res, Ok(25.0));

        s.set_dimension_tolerance(dim_id, Some("±0.05".into()));
        if let Some(SketchConstraint::Dimension { tolerance, .. }) = s.sketch.constraints.iter().find(|c| matches!(c, SketchConstraint::Dimension { id, .. } if *id == dim_id)) {
            assert_eq!(tolerance.as_deref(), Some("±0.05"));
        } else {
            panic!("Expected dimension");
        }
    }

    #[test]
    fn test_context_wake_snapping_and_auto_relations() {
        let mut s = session();
        s.set_tool(SketchTool::Line);

        // Line 1: (0, 0) to (20, 0) (horizontal)
        s.update_cursor(DVec2::new(0.0, 0.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(20.0, 0.0), 1.0);
        s.on_left_click(1.0);

        // Check auto-relation: horizontal constraint on the line
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Horizontal { p0: 0, p1: 1 } | SketchConstraint::Horizontal { p0: 1, p1: 0 })));

        // Line was placed -> woken context cleared
        assert!(s.woken_points.is_empty());
        assert!(s.woken_curves.is_empty());

        // Hover near point 1 (20, 0) to wake it
        s.update_cursor(DVec2::new(20.5, 0.2), 1.0);
        assert!(s.woken_points.contains(&1));

        // Now move cursor to (50, 0.1) -> should snap to HorizontalGuide from woken point 1
        s.update_cursor(DVec2::new(50.0, 0.1), 1.0);
        assert_eq!(s.active_snap, Some(SnapKind::HorizontalGuide));

        // Click to place a point on the guide
        s.on_left_click(1.0);
        // Point 2 should now have Horizontal constraint with point 1
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Horizontal { p0: 1, p1: 2 } | SketchConstraint::Horizontal { p0: 2, p1: 1 })));
    }

    #[test]
    fn test_concentric_circle_auto_relation() {
        let mut s = session();
        s.set_tool(SketchTool::Circle);

        // Circle 1: center at (10, 10), radius 5
        s.update_cursor(DVec2::new(10.0, 10.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(15.0, 10.0), 1.0);
        s.on_left_click(1.0);
        let c1_id = s.sketch.curves[0].id();

        // Circle 2: center snapped to center of circle 1 (10, 10)
        s.update_cursor(DVec2::new(10.1, 10.05), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(20.0, 10.0), 1.0);
        s.on_left_click(1.0);
        let c2_id = s.sketch.curves[1].id();

        // Should automatically have Concentric constraint between c1 and c2!
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Concentric { curve_a, curve_b } if (*curve_a == c1_id && *curve_b == c2_id) || (*curve_a == c2_id && *curve_b == c1_id))));
    }

    #[test]
    fn test_offset_concentric_circle_anchors_and_tool_reset() {
        let mut s = session();
        let c = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let cid = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Circle { id: cid, center_idx: c, radius_mm: 10.0 });

        s.set_tool(SketchTool::Offset);
        s.selected_curves = vec![cid];
        s.offset_distance_mm = 3.0;

        // Preview should have segments
        let preview = s.preview_offset_segments();
        assert!(!preview.is_empty());

        let res = s.apply_offset_to_selection();
        assert_eq!(res, Ok(1));
        // Selected curves cleared and tool reset to Select
        assert!(s.selected_curves.is_empty());
        assert_eq!(s.tool, SketchTool::Select);

        // Check that dimension has anchor_a: 1, anchor_b: 1
        let dim = s.sketch.constraints.iter().find(|k| matches!(k, SketchConstraint::Dimension { kind: DimensionKind::CircleCircleDistance { anchor_a: 1, anchor_b: 1, .. }, .. }));
        assert!(dim.is_some(), "Expected CircleCircleDistance with anchor_a: 1, anchor_b: 1");
    }

    #[test]
    fn test_linear_and_circular_patterns() {
        let mut s = session();
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(10.0, 0.0), 1e-3).0;
        let lid = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: lid, start_idx: p0, end_idx: p1 });

        // Linear pattern
        s.set_tool(SketchTool::LinearPattern);
        s.selected_curves = vec![lid];
        s.pattern_count_x = 3;
        s.pattern_spacing_x_mm = 15.0;
        s.pattern_count_y = 1;

        let preview = s.preview_linear_pattern_segments();
        assert_eq!(preview.len(), 2); // 2 instances previewed

        let res = s.apply_linear_pattern();
        assert_eq!(res, Ok(2));
        assert_eq!(s.sketch.curves.len(), 3); // 1 original + 2 patterned
        assert!(s.selected_curves.is_empty());
        assert_eq!(s.tool, SketchTool::Select);

        // Circular pattern on curve 0
        s.set_tool(SketchTool::CircularPattern);
        s.selected_curves = vec![lid];
        s.pattern_count_x = 4;
        s.pattern_angle_deg = 360.0;
        s.pattern_center_pt = None; // origin (0, 0)

        let preview_circ = s.preview_circular_pattern_segments();
        assert!(!preview_circ.is_empty());

        let res_circ = s.apply_circular_pattern();
        assert_eq!(res_circ, Ok(3)); // 3 new instances
        assert_eq!(s.sketch.curves.len(), 6);
        assert!(s.selected_curves.is_empty());
        assert_eq!(s.tool, SketchTool::Select);
    }

    #[test]
    fn test_variable_expressions_dimension_buffer() {
        let mut s = session();
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(20.0, 0.0), 1e-3).0;
        let dim_id = 42;
        s.sketch.constraints.push(SketchConstraint::Dimension {
            id: dim_id,
            kind: DimensionKind::Direct { p0, p1 },
            value_mm: 20.0,
            label_pos_uv: DVec2::new(10.0, 5.0),
            driven: false,
            tolerance: None,
            expression: None,
        });

        let vars = vec![inventia_math::StudioVariable {
            name: "gap".into(),
            value_mm: 15.0,
            expression: "15.0".into(),
            is_angle: false,
            configurable: false,
        }];

        // Test with leading '=' and '#'
        let res = s.update_dimension_expression(dim_id, "=#gap * 2", &vars);
        assert_eq!(res, Ok(30.0));
        let c = s.sketch.constraints.iter().find(|c| matches!(c, SketchConstraint::Dimension { id, .. } if *id == dim_id)).unwrap();
        if let SketchConstraint::Dimension { value_mm, expression, .. } = c {
            assert!((value_mm - 30.0).abs() < 1e-3);
            assert_eq!(expression.as_deref(), Some("=#gap * 2"));
        }

        // Test with plain number (no leading '=', no vars)
        let res2 = s.update_dimension_expression(dim_id, "45.5", &vars);
        assert_eq!(res2, Ok(45.5));
        let c2 = s.sketch.constraints.iter().find(|c| matches!(c, SketchConstraint::Dimension { id, .. } if *id == dim_id)).unwrap();
        if let SketchConstraint::Dimension { value_mm, expression, .. } = c2 {
            assert!((value_mm - 45.5).abs() < 1e-3);
            assert_eq!(expression, &None);
        }
    }

    #[test]
    fn test_new_sketch_session_starts_with_select_tool() {
        let s = session();
        assert_eq!(s.tool, SketchTool::Select);
    }

    #[test]
    fn test_three_point_arc_tool() {
        let mut s = session();
        s.set_tool(SketchTool::Arc);

        // Click 1: start at (0, 0)
        s.update_cursor(DVec2::new(0.0, 0.0), 1.0);
        assert!(!s.on_left_click(1.0));
        assert!(s.arc_state.is_some());

        // Click 2: end at (20.0, 0.0)
        s.update_cursor(DVec2::new(20.0, 0.0), 1.0);
        assert!(!s.on_left_click(1.0));

        // Preview at rim point (10.0, 10.0)
        s.update_cursor(DVec2::new(10.0, 10.0), 1.0);
        let preview = s.preview_segments();
        assert!(!preview.is_empty());

        // Click 3: rim point at (10.0, 10.0)
        assert!(s.on_left_click(1.0));
        assert_eq!(s.arc_state, None);

        // Verify arc curve was created
        assert_eq!(s.sketch.curves.len(), 1);
        if let SketchCurve::Arc { center_idx, start_idx, end_idx, ccw, .. } = s.sketch.curves[0] {
            let p1 = s.sketch.points[start_idx];
            let p2 = s.sketch.points[end_idx];
            let c = s.sketch.points[center_idx];
            let r1 = (p1 - c).length();
            let r2 = (p2 - c).length();
            let r3 = (DVec2::new(10.0, 10.0) - c).length();
            // All 3 points lie on the arc circle to machine precision!
            assert!((r1 - r2).abs() < 1e-6);
            assert!((r1 - r3).abs() < 1e-6);
            // Center of circle through (0,0), (20,0), (10,10) is (10, 0), radius 10
            assert!((c.x - 10.0).abs() < 1e-3);
            assert!((c.y - 0.0).abs() < 1e-3);
            assert!((r1 - 10.0).abs() < 1e-3);
            // Arc goes (0,0) -> (10,10) -> (20,0), which is clockwise around (10,0)
            assert!(!ccw);
        } else {
            panic!("Expected arc curve");
        }
    }

    #[test]
    fn test_center_point_arc_projection() {
        let mut s = session();
        s.set_tool(SketchTool::CenterPointArc);

        // Click 1: center at (10, 10)
        s.update_cursor(DVec2::new(10.0, 10.0), 1.0);
        assert!(!s.on_left_click(1.0));

        // Click 2: start at (20.0, 10.0) -> radius = 10.0
        s.update_cursor(DVec2::new(20.0, 10.0), 1.0);
        assert!(!s.on_left_click(1.0));

        // Click 3: end click near (10.0, 25.0) -> should project to radius 10.0 -> (10.0, 20.0)
        s.update_cursor(DVec2::new(10.0, 25.0), 1.0);
        assert!(s.on_left_click(1.0));

        assert_eq!(s.sketch.curves.len(), 1);
        if let SketchCurve::Arc { center_idx, start_idx, end_idx, .. } = s.sketch.curves[0] {
            let c = s.sketch.points[center_idx];
            let ps = s.sketch.points[start_idx];
            let pe = s.sketch.points[end_idx];
            let rs = (ps - c).length();
            let re = (pe - c).length();
            assert!((rs - 10.0).abs() < 1e-4);
            assert!((re - 10.0).abs() < 1e-4);
            assert!((re - rs).abs() < 1e-6);
            assert!((pe.x - 10.0).abs() < 1e-3);
            assert!((pe.y - 20.0).abs() < 1e-3);
        } else {
            panic!("Expected arc curve");
        }
    }

    #[test]
    fn test_chained_line_offset_rectangle() {
        let mut s = session();
        let p0 = s.find_or_insert_point(DVec2::new(0.0, 0.0), 1e-3).0;
        let p1 = s.find_or_insert_point(DVec2::new(20.0, 0.0), 1e-3).0;
        let p2 = s.find_or_insert_point(DVec2::new(20.0, 10.0), 1e-3).0;
        let p3 = s.find_or_insert_point(DVec2::new(0.0, 10.0), 1e-3).0;

        let l0 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l0, start_idx: p0, end_idx: p1 });
        let l1 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l1, start_idx: p1, end_idx: p2 });
        let l2 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l2, start_idx: p2, end_idx: p3 });
        let l3 = s.sketch.alloc_curve_id();
        s.sketch.curves.push(SketchCurve::Line { id: l3, start_idx: p3, end_idx: p0 });

        s.set_tool(SketchTool::Offset);
        // Clicking l0 auto-selects the entire connected chain of 4 lines
        s.update_cursor(DVec2::new(10.0, 0.0), 1.0);
        assert!(s.on_left_click(1.0));
        assert_eq!(s.selected_curves.len(), 4);

        s.offset_distance_mm = 2.0;
        s.offset_flipped = false;

        let preview = s.preview_offset_segments();
        assert_eq!(preview.len(), 4);

        let res = s.apply_offset_to_selection();
        assert_eq!(res, Ok(4));

        // Exactly 4 parallel constraints + exactly 1 driving dimension
        let par_count = s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Parallel { .. })).count();
        let dim_count = s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Dimension { kind: DimensionKind::LineLineDistance { .. }, .. })).count();
        assert_eq!(par_count, 4);
        assert_eq!(dim_count, 1);

        // Check that the 4 new lines form a closed loop (share corner points)
        let new_lines: Vec<_> = s.sketch.curves.iter().filter_map(|c| {
            if let SketchCurve::Line { id, start_idx, end_idx } = *c {
                if id > l3 { Some((start_idx, end_idx)) } else { None }
            } else {
                None
            }
        }).collect();
        assert_eq!(new_lines.len(), 4);
        let mut counts = std::collections::HashMap::new();
        for (st, en) in new_lines {
            *counts.entry(st).or_insert(0) += 1;
            *counts.entry(en).or_insert(0) += 1;
        }
        assert_eq!(counts.len(), 4);
        for (_, cnt) in counts {
            assert_eq!(cnt, 2);
        }
    }

    #[test]
    fn test_linear_dim_orientation_and_preview() {
        // 1. Horizontal line: dy_pts < 1e-3 => MUST NEVER be Vertical (avoids 0mm bug)
        let p0_h = DVec2::new(0.0, 0.0);
        let p1_h = DVec2::new(10.0, 0.0);
        assert_eq!(classify_linear_dim_orientation(p0_h, p1_h, DVec2::new(5.0, 20.0)), LinearDimOrientation::Horizontal);
        assert_eq!(classify_linear_dim_orientation(p0_h, p1_h, DVec2::new(30.0, 0.0)), LinearDimOrientation::Horizontal);

        // 2. Vertical line: dx_pts < 1e-3 => MUST NEVER be Horizontal (avoids 0mm bug)
        let p0_v = DVec2::new(0.0, 0.0);
        let p1_v = DVec2::new(0.0, 10.0);
        assert_eq!(classify_linear_dim_orientation(p0_v, p1_v, DVec2::new(20.0, 5.0)), LinearDimOrientation::Vertical);
        assert_eq!(classify_linear_dim_orientation(p0_v, p1_v, DVec2::new(0.0, 30.0)), LinearDimOrientation::Vertical);

        // 3. Diagonal line: quadrant-based classification
        let p0_d = DVec2::new(0.0, 0.0);
        let p1_d = DVec2::new(50.0, 30.0);
        // Cursor far above mid (25.0, 60.0) -> Horizontal
        let cur_h = DVec2::new(25.0, 60.0);
        assert_eq!(classify_linear_dim_orientation(p0_d, p1_d, cur_h), LinearDimOrientation::Horizontal);
        let segs_h = generate_linear_dim_preview_segments(p0_d, p1_d, cur_h);
        assert_eq!(segs_h.len(), 3);

        // Cursor far right of mid (80.0, 15.0) -> Vertical
        let cur_v = DVec2::new(80.0, 15.0);
        assert_eq!(classify_linear_dim_orientation(p0_d, p1_d, cur_v), LinearDimOrientation::Vertical);
        let segs_v = generate_linear_dim_preview_segments(p0_d, p1_d, cur_v);
        assert_eq!(segs_v.len(), 3);

        // Cursor along diagonal corridor (20.0, 20.0) -> Direct
        let cur_d = DVec2::new(20.0, 20.0);
        assert_eq!(classify_linear_dim_orientation(p0_d, p1_d, cur_d), LinearDimOrientation::Direct);
    }

    // ------------------------------------------------------------------------------------
    // Screen-space snapping (zoomed-in scenario)
    // ------------------------------------------------------------------------------------

    #[test]
    fn test_choose_snap_prefers_near_curve_over_far_point() {
        let mm_per_px = 0.01; // zoomed in: 100 px per mm
        // Cursor 1 px from the line, endpoint 7 px away: the curve wins.
        let c = [(SnapClass::Endpoint, 0.07), (SnapClass::OnCurve, 0.01)];
        assert_eq!(choose_snap(&c, mm_per_px), Some(1));
        // Cursor 2 px from an endpoint lying on the line: the endpoint wins (priority bias).
        let c = [(SnapClass::Endpoint, 0.02), (SnapClass::OnCurve, 0.0)];
        assert_eq!(choose_snap(&c, mm_per_px), Some(0));
        // Points outside 8 px and curves outside 6 px never snap, whatever their priority.
        let c = [(SnapClass::Endpoint, 0.09), (SnapClass::Midpoint, 0.085), (SnapClass::OnCurve, 0.065)];
        assert_eq!(choose_snap(&c, mm_per_px), None);
        // Midpoint 3 px vs endpoint 4 px: endpoint (bias 0) vs midpoint (bias 1) tie-break by score.
        let c = [(SnapClass::Midpoint, 0.03), (SnapClass::Endpoint, 0.045)];
        assert_eq!(choose_snap(&c, mm_per_px), Some(0));
        assert_eq!(choose_snap(&c, f64::NAN), None);
    }

    #[test]
    fn test_view_metrics_are_pixel_based() {
        let near = SketchViewMetrics::from_camera(20.0, 800.0, 38f64.to_radians());
        let far = SketchViewMetrics::from_camera(2000.0, 800.0, 38f64.to_radians());
        assert!((far.px(8.0) / near.px(8.0) - 100.0).abs() < 1e-9, "tolerances scale with zoom");
        assert!(near.px(8.0) < 0.2, "8 px at 20 mm camera distance is a fraction of a millimetre");
    }

    fn zoomed_session_with_short_line() -> ActiveSketchSession {
        let mut s = session();
        s.sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(3.0, 0.0)];
        s.sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        s.refresh_loops();
        // Zoomed far in: 0.01 mm per pixel.
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.01, overlay_pt_scale: 0.01 * 6.5 });
        s
    }

    #[test]
    fn test_zoomed_in_hover_hits_line_not_far_endpoint_or_midpoint() {
        let mut s = zoomed_session_with_short_line();
        // 3 px above the line, 60 px from the start point and 90 px from the midpoint. The old
        // fixed 0.75 mm radius snapped this to the endpoint.
        let cursor = DVec2::new(0.6, 0.03);
        s.update_cursor(cursor, 0.75);
        assert_eq!(s.active_snap, Some(SnapKind::OnCurve(1)), "{:?}", s.active_snap);
        assert_eq!(s.hovered_curve, Some(1));
        assert_eq!(s.hovered_point, None);
        let (pos, snapped) = s.cursor_uv.unwrap();
        assert!(snapped && (pos - DVec2::new(0.6, 0.0)).length() < 1e-9);

        // Selecting there selects the line, not a point.
        s.on_left_press(cursor, 0.75);
        assert!(s.on_left_release(0.75) || s.selected_curves == vec![1]);
        assert_eq!(s.selected_curves, vec![1]);
        assert!(s.selected_points.is_empty());

        // Right next to the endpoint (2 px), the endpoint wins.
        s.update_cursor(DVec2::new(0.02, 0.005), 0.75);
        assert_eq!(s.active_snap, Some(SnapKind::Endpoint(0)));
        // 10 px away from everything: no geometry snap at all.
        s.update_cursor(DVec2::new(1.2, 0.1), 0.75);
        assert!(!matches!(s.active_snap, Some(SnapKind::Endpoint(_) | SnapKind::Midpoint(_) | SnapKind::OnCurve(_))));
    }

    // ------------------------------------------------------------------------------------
    // Box selection
    // ------------------------------------------------------------------------------------

    /// Line 1 (0,0)-(10,0), line 2 (8,5)-(30,5), circle 3 at (5,20) r 3; 0.1 mm per px.
    fn box_session() -> ActiveSketchSession {
        let mut s = session();
        s.sketch.points = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(10.0, 0.0),
            DVec2::new(8.0, 5.0),
            DVec2::new(30.0, 5.0),
            DVec2::new(5.0, 20.0),
        ];
        s.sketch.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
            SketchCurve::Circle { id: 3, center_idx: 4, radius_mm: 3.0 },
        ];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s
    }

    fn box_drag(s: &mut ActiveSketchSession, from: DVec2, to: DVec2) -> bool {
        s.update_cursor(from, 1.0);
        s.on_left_press(from, 1.0);
        assert!(s.is_box_selecting(), "a press on empty space arms the box");
        assert!(s.on_left_drag(to, 1.0), "the drag moved past the threshold");
        assert!(s.box_moved());
        let (quad, _) = s.box_region().expect("region while dragging");
        assert!(quad.iter().any(|q| (*q - from).length() < 1e-9) && quad.iter().any(|q| (*q - to).length() < 1e-9));
        s.on_left_release(1.0)
    }

    #[test]
    fn box_select_window_left_to_right_selects_only_what_is_fully_inside() {
        let mut s = box_session();
        assert!(box_drag(&mut s, DVec2::new(-5.0, -5.0), DVec2::new(20.0, 30.0)));
        assert!(!s.is_dragging());
        let mut curves = s.selected_curves.clone();
        curves.sort();
        assert_eq!(curves, vec![1, 3], "line 2 sticks out of the window");
        let mut pts = s.selected_points.clone();
        pts.sort();
        assert_eq!(pts, vec![0, 1, 2, 4]);
    }

    #[test]
    fn box_select_crossing_right_to_left_also_selects_what_it_touches() {
        let mut s = box_session();
        assert!(box_drag(&mut s, DVec2::new(20.0, 30.0), DVec2::new(-5.0, -5.0)));
        let mut curves = s.selected_curves.clone();
        curves.sort();
        assert_eq!(curves, vec![1, 2, 3]);

        // A crossing box inside the circle that touches no curve selects nothing.
        let mut s = box_session();
        assert!(box_drag(&mut s, DVec2::new(6.0, 21.0), DVec2::new(5.5, 20.5)));
        assert!(s.selected_curves.is_empty() && s.selected_points.is_empty());
        // ... but one cutting through the rim selects the circle.
        assert!(box_drag(&mut s, DVec2::new(9.0, 21.0), DVec2::new(7.0, 19.0)));
        assert_eq!(s.selected_curves, vec![3]);
    }

    #[test]
    fn box_select_shift_adds_ctrl_toggles_and_a_plain_click_clears() {
        let mut s = box_session();
        // Window around line 1 only.
        assert!(box_drag(&mut s, DVec2::new(-1.0, -1.0), DVec2::new(11.0, 1.0)));
        assert_eq!(s.selected_curves, vec![1]);
        s.selected_constraints = vec![0];

        // Shift: window around the circle is added.
        s.shift_held = true;
        assert!(box_drag(&mut s, DVec2::new(1.0, 16.0), DVec2::new(9.0, 24.0)));
        s.shift_held = false;
        assert_eq!(s.selected_curves, vec![1, 3]);
        assert_eq!(s.selected_constraints, vec![0], "adding keeps the rest of the selection");

        // Ctrl: toggling line 1 off again.
        s.ctrl_held = true;
        assert!(box_drag(&mut s, DVec2::new(-1.0, -1.0), DVec2::new(11.0, 1.0)));
        s.ctrl_held = false;
        assert_eq!(s.selected_curves, vec![3]);

        // Plain window replaces.
        assert!(box_drag(&mut s, DVec2::new(-1.0, -1.0), DVec2::new(11.0, 1.0)));
        assert_eq!(s.selected_curves, vec![1]);
        assert!(s.selected_constraints.is_empty());

        // A click on empty space without dragging clears the selection.
        let empty = DVec2::new(50.0, 50.0);
        s.update_cursor(empty, 1.0);
        s.on_left_press(empty, 1.0);
        assert!(!s.on_left_drag(empty + DVec2::new(0.1, 0.0), 1.0), "1 px is not a drag");
        s.on_left_release(1.0);
        assert!(s.selected_curves.is_empty() && s.selected_points.is_empty());
    }

    #[test]
    fn box_select_needs_select_without_a_pending_constraint_and_empty_space() {
        let mut s = box_session();
        // On geometry: no box (a drag moves the geometry instead).
        s.update_cursor(DVec2::new(5.0, 0.0), 1.0);
        s.on_left_press(DVec2::new(5.0, 0.0), 1.0);
        assert!(!s.is_box_selecting());
        s.on_left_release(1.0);

        // With a constraint tool pending: no box.
        let mut s = box_session();
        let _ = s.trigger_constraint(ConstraintTool::Coincident);
        assert!(s.pending_constraint.is_some());
        s.update_cursor(DVec2::new(-5.0, -5.0), 1.0);
        s.on_left_press(DVec2::new(-5.0, -5.0), 1.0);
        assert!(!s.is_box_selecting());

        // Another tool: no box.
        let mut s = box_session();
        s.set_tool(SketchTool::Line);
        s.on_left_press(DVec2::new(-5.0, -5.0), 1.0);
        assert!(!s.is_box_selecting());
    }

    // ------------------------------------------------------------------------------------
    // Dimensions never take the cursor from constraint tools
    // ------------------------------------------------------------------------------------

    /// Line 1 (0,0)-(20,0) with an aligned 20 mm dimension labelled at (10,4); a lone point 2
    /// at (0,10); 0.1 mm per px.
    fn dimensioned_session() -> ActiveSketchSession {
        let mut s = session();
        s.sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(20.0, 0.0), DVec2::new(0.0, 10.0)];
        s.sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        s.sketch.constraints = vec![SketchConstraint::Dimension {
            id: 7,
            kind: DimensionKind::Direct { p0: 0, p1: 1 },
            value_mm: 20.0,
            label_pos_uv: DVec2::new(10.0, 4.0),
            driven: false,
            tolerance: None,
            expression: None,
        }];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s
    }

    #[test]
    fn with_a_constraint_tool_pending_the_point_under_a_dimension_wins() {
        let mut s = dimensioned_session();
        let _ = s.trigger_constraint(ConstraintTool::Coincident);
        assert_eq!(s.pending_constraint, Some(ConstraintTool::Coincident));
        assert_eq!(s.constraint_pick_mode(), ConstraintPickMode::None);
        // Over the dimensioned point (the dimension's extension line starts there).
        let near = DVec2::new(0.2, 0.3);
        s.update_cursor(near, 1.0);
        assert_eq!(s.hovered_constraint, None, "the dimension does not take the cursor");
        assert_eq!(s.hovered_point, Some(0));
        s.on_left_press(near, 1.0);
        s.on_left_release(1.0);
        assert!(s.selected_constraints.is_empty());
        assert_eq!(s.selected_points, vec![0]);
        // Second point: the coincident is applied.
        s.update_cursor(DVec2::new(0.0, 10.1), 1.0);
        s.on_left_press(DVec2::new(0.0, 10.1), 1.0);
        s.on_left_release(1.0);
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Coincident { .. })));
        // Even right on the label a pending tool ignores the dimension.
        let _ = s.trigger_constraint(ConstraintTool::Horizontal);
        s.update_cursor(DVec2::new(10.0, 4.0), 1.0);
        assert_eq!(s.hovered_constraint, None);
    }

    #[test]
    fn smart_dimension_picks_the_point_and_only_the_label_text_opens_the_dimension() {
        let mut s = dimensioned_session();
        s.set_tool(SketchTool::SmartDimension);
        assert_eq!(s.constraint_pick_mode(), ConstraintPickMode::DimensionLabels);
        let near = DVec2::new(0.2, 0.3);
        s.update_cursor(near, 1.0);
        assert_eq!(s.hovered_constraint, None);
        assert_eq!(s.hovered_point, Some(0));
        s.on_left_press(near, 1.0);
        s.on_left_release(1.0);
        assert_eq!(s.dim_stage, DimStage::PickedPoint(0));
        assert_eq!(s.editing_dimension_id, None);

        // On the dimension line (not its label): the geometry stays the target.
        s.update_cursor(DVec2::new(15.0, 4.0), 1.0);
        assert_eq!(s.hovered_constraint, None);

        // The label text itself opens the dimension for editing.
        let mut s = dimensioned_session();
        s.set_tool(SketchTool::SmartDimension);
        let label = DVec2::new(10.3, 4.1);
        s.update_cursor(label, 1.0);
        assert_eq!(s.hovered_constraint, Some(0));
        s.on_left_press(label, 1.0);
        s.on_left_release(1.0);
        assert_eq!(s.editing_dimension_id, Some(7));
    }

    #[test]
    fn plain_select_still_hovers_and_clicks_dimensions() {
        let mut s = dimensioned_session();
        assert_eq!(s.constraint_pick_mode(), ConstraintPickMode::All);
        s.update_cursor(DVec2::new(10.0, 4.2), 1.0);
        assert_eq!(s.hovered_constraint, Some(0));
        s.on_left_press(DVec2::new(10.0, 4.2), 1.0);
        s.on_left_release(1.0);
        assert_eq!(s.selected_constraints, vec![0]);
    }

    // ------------------------------------------------------------------------------------
    // Constraint badges
    // ------------------------------------------------------------------------------------

    #[test]
    fn test_badge_hover_is_sticky_selectable_and_deletable() {
        let mut s = session();
        s.sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(40.0, 0.0)];
        s.sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        s.sketch.constraints = vec![SketchConstraint::Horizontal { p0: 0, p1: 1 }];
        let view = SketchViewMetrics { mm_per_px: 0.15, overlay_pt_scale: 1.0 };
        s.set_view_metrics(view);

        // Hover the line: its badge becomes visible.
        s.update_cursor(DVec2::new(20.0, 0.1), 2.0);
        assert_eq!(s.hovered_curve, Some(1));
        // Move onto the badge (drawn above the line midpoint): still hoverable.
        let layout = inventia_render::sketch_render::layout_constraint_badges(&s.sketch, view.overlay_pt_scale, |_, _| true);
        let badge = layout[0].center;
        assert!(badge.y > 0.0, "badge is offset from the line");
        s.update_cursor(badge, 2.0);
        assert_eq!(s.hovered_constraint, Some(0));
        assert_eq!(s.hovered_curve, Some(1), "host stays highlighted so its badges stay drawn");
        assert!(s.hovered_constraint_tooltip().unwrap().contains("Horizontal"));

        // Click selects the constraint; Delete removes it.
        s.on_left_press(badge, 2.0);
        s.on_left_release(2.0);
        assert_eq!(s.selected_constraints, vec![0]);
        assert!(s.delete_selected_or_hovered());
        assert!(s.sketch.constraints.is_empty());

        // A badge of an entity that is not hovered is not a phantom target.
        let mut s2 = session();
        s2.sketch = s.sketch.clone();
        s2.sketch.constraints = vec![SketchConstraint::Horizontal { p0: 0, p1: 1 }];
        s2.set_view_metrics(view);
        s2.update_cursor(badge, 2.0);
        assert_eq!(s2.hovered_constraint, None);
    }

    // ------------------------------------------------------------------------------------
    // External references
    // ------------------------------------------------------------------------------------

    fn part_edge_line() -> ExternalRefEntity {
        ExternalRefEntity::Line {
            p0: DVec2::new(0.0, 10.0),
            p1: DVec2::new(50.0, 10.0),
            is_plane_axis: false,
            source: ExternalRefSource::PartEdge { part_id: 1, edge_id: 10007, p0_mm: [0.0, 10.0, 0.0], p1_mm: [50.0, 10.0, 0.0] },
        }
    }

    #[test]
    fn test_reference_entity_is_fixed_construction_and_deduplicated() {
        let mut s = session();
        let ent = part_edge_line();
        let MaterializedRef::Curve(id) = s.project_external_entity_into_sketch(&ent) else { panic!() };
        // Same edge after a kernel refresh (moved coordinates, same identity) reuses the entity.
        let moved = ExternalRefEntity::Line {
            p0: DVec2::new(0.0, 12.0),
            p1: DVec2::new(50.0, 12.0),
            is_plane_axis: false,
            source: ExternalRefSource::PartEdge { part_id: 1, edge_id: 10007, p0_mm: [0.0, 12.0, 0.0], p1_mm: [50.0, 12.0, 0.0] },
        };
        assert_eq!(s.project_external_entity_into_sketch_as_construction(&moved), MaterializedRef::Curve(id));
        assert_eq!(s.sketch.external_bindings.len(), 1);
        assert!(s.sketch.is_reference_curve(id));
        assert!(s.sketch.construction_curves.contains(&id), "references never form profiles");
        assert!(s.sketch.constraints.contains(&SketchConstraint::FixCurve { curve_id: id }));
        assert!(!s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::FixPoint { .. })));

        // Not draggable.
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.update_cursor(DVec2::new(25.0, 10.05), 1.0);
        s.on_left_press(DVec2::new(25.0, 10.05), 1.0);
        assert!(!s.is_dragging());

        // Constrain a user line to it, then refresh the reference: the line follows.
        s.sketch.points.extend([DVec2::new(5.0, 20.0), DVec2::new(40.0, 21.0)]);
        s.sketch.curves.push(SketchCurve::Line { id: 50, start_idx: 2, end_idx: 3 });
        s.sketch.constraints.push(SketchConstraint::Parallel { curve_a: id, curve_b: 50 });
        s.sketch.constraints.push(SketchConstraint::Dimension {
            id: 1,
            kind: DimensionKind::LineLineDistance { line_a: id, line_b: 50 },
            value_mm: 10.0,
            label_pos_uv: DVec2::ZERO,
            driven: false,
            tolerance: None,
            expression: None,
        });
        s.solve();
        assert!((s.sketch.points[2].y - 20.0).abs() < 1e-5);
    }

    #[test]
    fn test_deleting_geometry_remaps_reference_bindings() {
        let mut s = session();
        // User line first (points 0,1), then a reference line (points 2,3) and a reference point (4).
        s.sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(5.0, 0.0)];
        s.sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        let MaterializedRef::Curve(rid) = s.project_external_entity_into_sketch(&part_edge_line()) else { panic!() };
        let pt_ent = ExternalRefEntity::Point {
            uv: DVec2::new(7.0, 7.0),
            source: ExternalRefSource::PartVertex { part_id: 1, local_pos_mm: [7.0, 7.0, 0.0], edge_id: Some(3), at_end: false },
        };
        let MaterializedRef::Point(rp) = s.project_external_entity_into_sketch(&pt_ent) else { panic!() };
        assert_eq!(rp, 4);

        // Deleting the user line compacts points 2.. down by two: bindings must follow.
        s.delete_curve_by_id(1);
        let line_b = s.sketch.external_bindings.iter().find(|b| b.local_curve_id == Some(rid)).unwrap();
        assert_eq!(line_b.local_pt_indices, vec![0, 1]);
        let pt_b = s.sketch.external_bindings.iter().find(|b| b.local_curve_id.is_none()).unwrap();
        assert_eq!(pt_b.local_pt_indices, vec![2], "lone reference point survives orphan pruning");
        assert_eq!(s.sketch.points[2], DVec2::new(7.0, 7.0));
        assert!(s.sketch.constraints.contains(&SketchConstraint::FixPoint { pt_idx: 2, target_uv: DVec2::new(7.0, 7.0) }));

        // Deleting the reference curve drops its binding.
        s.delete_curve_by_id(rid);
        assert_eq!(s.sketch.external_bindings.len(), 1);
        assert_eq!(s.sketch.external_bindings[0].local_pt_indices, vec![0]);
        // Trim never cuts a reference.
        let MaterializedRef::Curve(rid2) = s.project_external_entity_into_sketch(&part_edge_line()) else { panic!() };
        let before = s.sketch.curves.clone();
        s.trim_curve_at(rid2, DVec2::new(25.0, 10.0));
        assert_eq!(s.sketch.curves, before);
    }

    #[test]
    fn test_upstream_scope_rejects_downstream_parts_and_sketches() {
        use crate::sketch_refs::UpstreamScope;
        let sk = |id| FeatureNode::Sketch(SketchData::new(id, format!("S{id}"), SketchPlaneRef::Datum(DatumPlane::Top)));
        let ext = FeatureNode::Extrude(inventia_protocol::ExtrudeData {
            id: 3,
            name: "E".into(),
            sketch_id: 1,
            selected_regions: Vec::new(),
            selected_faces: Vec::new(),
            depth_mm: 10.0,
            symmetric: false,
            mode: inventia_protocol::ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
            offset_mm: 0.0,
            depth_expr: None,
            offset_expr: None,
        });
        let mut snap = DocumentSnapshot { features: vec![sk(1), sk(2), ext, sk(4)], ..Default::default() };
        // Editing sketch 2 while the snapshot is fully evaluated: parts include the extrude AFTER it.
        let scope = UpstreamScope::new(2, &snap);
        assert!(!scope.parts_are_upstream);
        assert!(scope.feature_is_upstream(0) && !scope.feature_is_upstream(1) && !scope.feature_is_upstream(3));
        // Rolled back to just after sketch 2: parts are upstream.
        snap.rollback_before = Some(3);
        assert!(UpstreamScope::new(2, &snap).parts_are_upstream);
        // Sketch 4 sees everything before it once evaluated.
        snap.rollback_before = None;
        let scope4 = UpstreamScope::new(4, &snap);
        assert!(scope4.parts_are_upstream && scope4.feature_is_upstream(2));
    }

    // ------------------------------------------------------------------------------------
    // Polygon tool & constraint hygiene
    // ------------------------------------------------------------------------------------

    fn polygon_session(inscribed: bool) -> ActiveSketchSession {
        let mut s = session();
        s.set_tool(SketchTool::Polygon);
        s.polygon_sides = 6;
        s.polygon_inscribed = inscribed;
        s.update_cursor(DVec2::new(3.3, 2.2), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(13.0, 4.0), 1.0);
        assert!(s.on_left_click(1.0));
        s
    }

    #[test]
    fn test_polygon_tool_stays_regular_after_side_dimension() {
        for inscribed in [true, false] {
            let mut s = polygon_session(inscribed);
            let sides: Vec<(usize, usize)> = s
                .sketch
                .curves
                .iter()
                .filter_map(|c| match *c {
                    SketchCurve::Line { start_idx, end_idx, .. } => Some((start_idx, end_idx)),
                    _ => None,
                })
                .collect();
            assert_eq!(sides.len(), 6);
            let circles = s.sketch.curves.iter().filter(|c| matches!(c, SketchCurve::Circle { .. })).count();
            assert_eq!(circles, if inscribed { 1 } else { 2 });
            let (a, b) = sides[0];
            let id = s.sketch.next_dimension_id();
            s.sketch.constraints.push(SketchConstraint::Dimension {
                id,
                kind: DimensionKind::Direct { p0: a, p1: b },
                value_mm: 17.0,
                label_pos_uv: DVec2::ZERO,
                driven: false,
                tolerance: None,
                expression: None,
            });
            s.solve();
            for (a, b) in sides {
                let l = (s.sketch.points[b] - s.sketch.points[a]).length();
                assert!((l - 17.0).abs() < 1e-5, "inscribed={inscribed}: side {l}");
            }
            assert!(!s.sketch.regions.is_empty(), "polygon still forms a profile");
        }
    }

    #[test]
    fn test_duplicate_and_degenerate_constraints_are_not_added() {
        let mut s = session();
        s.sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(10.0, 0.0), DVec2::new(0.0, 5.0), DVec2::new(10.0, 6.0)];
        s.sketch.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        s.selected_curves = vec![1, 2];
        s.trigger_constraint(ConstraintTool::Equal).unwrap();
        s.selected_curves = vec![2, 1];
        s.trigger_constraint(ConstraintTool::Equal).unwrap();
        assert_eq!(s.sketch.constraints.iter().filter(|c| matches!(c, SketchConstraint::Equal { .. })).count(), 1);
        s.selected_curves = vec![1, 1];
        s.trigger_constraint(ConstraintTool::Parallel).unwrap();
        assert!(!s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Parallel { .. })));
    }

    // ------------------------------------------------------------------------------------
    // Projected hole edges are exact circles, never the tessellation polygon
    // ------------------------------------------------------------------------------------

    fn part_with_hex_hole_edge(closed: bool) -> DocumentSnapshot {
        let (cx, cy, z, r) = (20.0_f64, 30.0_f64, 10.0_f64, 5.0_f64);
        // Coarse hexagonal tessellation of the hole rim, rotated so no sample sits on an axis,
        // with tessellation noise (samples a few hundredths off the true rim).
        let mut pts: Vec<[f32; 3]> = (0..6)
            .map(|i| {
                let a = 0.3 + std::f64::consts::TAU * f64::from(i) / 6.0;
                let rr = r + if i % 2 == 0 { -0.02 } else { 0.03 };
                [(cx + rr * a.cos()) as f32, (cy + rr * a.sin()) as f32, z as f32]
            })
            .collect();
        if closed {
            pts.push(pts[0]);
        }
        let mesh = BRepSceneMesh {
            faces: vec![FaceDescriptor {
                face_id: 7,
                kind: FaceSurfaceKind::Cylinder { axis_origin: DVec3::new(cx, cy, 0.0), axis_dir: DVec3::Z, radius_mm: r },
                area_mm2: 100.0,
            }],
            edges: vec![inventia_protocol::EdgePolyline { edge_id: 40, part_id: 1, local_edge_index: 0, points_mm: pts }],
            ..Default::default()
        };
        let mut snapshot = DocumentSnapshot::default();
        snapshot.parts.push(PartBody {
            part_id: 1,
            name: "P".into(),
            color_rgba: [0.5; 4],
            visible: true,
            transparent: false,
            mesh: mesh.into(),
            material: None,
            mate_references: Vec::new(),
            mass_props: inventia_protocol::PartMassProps::default(),
            info: Default::default(),
        });
        snapshot
    }

    #[test]
    fn test_projected_hole_edge_is_an_exact_circle_not_the_mesh_polygon() {
        for closed in [false, true] {
            let snapshot = part_with_hex_hole_edge(closed);
            let refs = ProjectedSketchRefs::from_snapshot(0, PlaneFrame3::from_datum(DatumPlane::Top), &snapshot, false);
            // The rim edge itself projects as a circle (not six segments).
            assert!(
                !refs.entities.iter().any(|e| matches!(
                    e,
                    ExternalRefEntity::Line { source: ExternalRefSource::PartEdge { edge_id: 40, .. }, .. }
                )),
                "closed={closed}: hole rim must not project as polygon segments"
            );
            let mut s = session();
            s.set_refs(refs.clone());
            for e in refs.entities.iter().filter(|e| {
                matches!(e.source(), ExternalRefSource::PartEdge { .. } | ExternalRefSource::CylinderFace { .. })
            }) {
                s.project_external_entity_into_sketch(e);
            }
            let circles: Vec<(DVec2, f64)> = s
                .sketch
                .curves
                .iter()
                .filter_map(|c| match *c {
                    SketchCurve::Circle { center_idx, radius_mm, .. } => Some((s.sketch.points[center_idx], radius_mm)),
                    _ => None,
                })
                .collect();
            assert!(!circles.is_empty(), "closed={closed}: projected hole must be a SketchCurve::Circle");
            for (c, r) in circles {
                assert!((c - DVec2::new(20.0, 30.0)).length() < 1e-6, "closed={closed}: exact centre, got {c:?}");
                assert!((r - 5.0).abs() < 1e-9, "closed={closed}: exact radius (not a mesh fit), got {r}");
            }
            assert!(
                !s.sketch.curves.iter().any(|c| matches!(c, SketchCurve::Line { .. })),
                "closed={closed}: no polygon Line segments"
            );
        }
    }

    // ------------------------------------------------------------------------------------
    // A dimension needs a third click that places the label (and picks its orientation)
    // ------------------------------------------------------------------------------------

    /// Circle (centre point 0, r = 5) at the origin, a free point (1) at (30, 20) and a
    /// vertical line (points 2, 3) at x = 50.
    fn circle_point_line_session() -> (ActiveSketchSession, u32, u32) {
        let mut s = session();
        s.sketch.points = vec![DVec2::ZERO, DVec2::new(30.0, 20.0), DVec2::new(50.0, -10.0), DVec2::new(50.0, 40.0)];
        s.sketch.user_points.push(1);
        s.sketch.curves = vec![
            SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 5.0 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.set_tool(SketchTool::SmartDimension);
        (s, 1, 2)
    }

    fn click_at(s: &mut ActiveSketchSession, uv: DVec2) -> bool {
        s.update_cursor(uv, 1.0);
        s.on_left_click(1.0)
    }

    fn dims(s: &ActiveSketchSession) -> Vec<(DimensionKind, DVec2)> {
        s.sketch
            .constraints
            .iter()
            .filter_map(|c| match *c {
                SketchConstraint::Dimension { kind, label_pos_uv, .. } => Some((kind, label_pos_uv)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_dimension_waits_for_placement_click_and_orientation() {
        // Centre point -> free point: nothing is committed until the label is placed; the
        // placement position picks Horizontal / Vertical / Direct.
        for (place, want) in [
            (DVec2::new(15.0, 40.0), LinearDimOrientation::Horizontal),
            (DVec2::new(45.0, 10.0), LinearDimOrientation::Vertical),
            (DVec2::new(25.0, 2.0), LinearDimOrientation::Direct),
        ] {
            let (mut s, _, _) = circle_point_line_session();
            assert!(!click_at(&mut s, DVec2::ZERO));
            assert_eq!(s.dim_stage, DimStage::PickedPoint(0));
            assert!(!click_at(&mut s, DVec2::new(30.0, 20.0)));
            assert!(dims(&s).is_empty(), "second pick must not commit");
            assert!(matches!(s.dim_stage, DimStage::Placing(_)));
            assert!(!s.preview_segments().is_empty(), "placement shows a preview");
            assert!(click_at(&mut s, place));
            let d = dims(&s);
            assert_eq!(d.len(), 1);
            let (kind, label) = d[0];
            assert_eq!(label, place, "label goes where the third click was");
            let got = match kind {
                DimensionKind::Horizontal { p0: 0, p1: 1 } => LinearDimOrientation::Horizontal,
                DimensionKind::Vertical { p0: 0, p1: 1 } => LinearDimOrientation::Vertical,
                DimensionKind::Direct { p0: 0, p1: 1 } => LinearDimOrientation::Direct,
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(got, want);
            assert_eq!(s.dim_stage, DimStage::Idle);
        }

        // Centre point -> line, and circle -> point / line: all wait for placement too.
        let cases: [(DVec2, DVec2); 3] = [
            (DVec2::ZERO, DVec2::new(50.0, 15.0)),
            (DVec2::new(5.0, 0.0), DVec2::new(30.0, 20.0)),
            (DVec2::new(0.0, 5.0), DVec2::new(50.0, 15.0)),
        ];
        for (first, second) in cases {
            let (mut s, circle, line) = circle_point_line_session();
            assert!(!click_at(&mut s, first));
            assert!(!click_at(&mut s, second));
            assert!(dims(&s).is_empty(), "{first:?} -> {second:?} must not commit yet");
            // The placement click lands on the line: it is a position, not a pick.
            let place = DVec2::new(50.0, 30.0);
            assert!(click_at(&mut s, place));
            let d = dims(&s);
            assert_eq!(d.len(), 1, "{first:?} -> {second:?}");
            assert_eq!(d[0].1, place);
            match d[0].0 {
                DimensionKind::LinePointDistance { line_id, pt_idx: 0 } => assert_eq!(line_id, line),
                DimensionKind::CirclePointDistance { circle_id, pt_idx: 1, .. } => assert_eq!(circle_id, circle),
                DimensionKind::CircleLineDistance { circle_id, line_id, .. } => {
                    assert_eq!((circle_id, line_id), (circle, line));
                }
                other => panic!("unexpected {other:?}"),
            }
        }

        // Esc during placement drops the pending dimension.
        let (mut s, _, _) = circle_point_line_session();
        click_at(&mut s, DVec2::ZERO);
        click_at(&mut s, DVec2::new(30.0, 20.0));
        s.cancel_or_escape();
        assert_eq!(s.dim_stage, DimStage::Idle);
        assert!(dims(&s).is_empty());
    }

    // ------------------------------------------------------------------------------------
    // Geometry snapped to the origin stays on the origin
    // ------------------------------------------------------------------------------------

    #[test]
    fn test_origin_snap_holds_circle_center_and_line_start_on_origin() {
        // Circle centred on the origin snap.
        let mut s = session();
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.set_tool(SketchTool::Circle);
        s.update_cursor(DVec2::new(0.2, -0.1), 1.0);
        assert_eq!(s.active_snap, Some(SnapKind::Origin));
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(10.3, 0.4), 1.0);
        assert!(s.on_left_click(1.0));
        let SketchCurve::Circle { center_idx, .. } = s.sketch.curves[0] else { panic!("expected circle") };
        assert_eq!(s.sketch.points[center_idx], DVec2::ZERO);

        // Try to drag the centre away.
        s.set_tool(SketchTool::Select);
        s.update_cursor(DVec2::ZERO, 1.0);
        s.on_left_press(DVec2::ZERO, 1.0);
        s.on_left_drag(DVec2::new(7.0, 3.0), 1.0);
        s.on_left_drag(DVec2::new(12.0, -4.0), 1.0);
        s.on_left_release(1.0);
        assert!(s.sketch.points[center_idx].length() < 1e-9, "centre moved to {:?}", s.sketch.points[center_idx]);
        // Dragging the rim resizes the circle but the centre still holds.
        s.update_cursor(DVec2::new(10.3, 0.0), 1.0);
        s.on_left_press(DVec2::new(10.3, 0.0), 1.0);
        s.on_left_drag(DVec2::new(15.0, 2.0), 1.0);
        s.on_left_release(1.0);
        s.solve();
        assert!(s.sketch.points[center_idx].length() < 1e-9);

        // Line started on the origin snap.
        let mut s = session();
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.set_tool(SketchTool::Line);
        s.update_cursor(DVec2::new(-0.3, 0.2), 1.0);
        assert_eq!(s.active_snap, Some(SnapKind::Origin));
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(20.0, 13.0), 1.0);
        assert!(s.on_left_click(1.0));
        let SketchCurve::Line { start_idx, end_idx, .. } = s.sketch.curves[0] else { panic!("expected line") };
        assert_eq!(s.sketch.points[start_idx], DVec2::ZERO);
        s.cancel_or_escape();
        s.set_tool(SketchTool::Select);
        s.update_cursor(DVec2::ZERO, 1.0);
        s.on_left_press(DVec2::ZERO, 1.0);
        s.on_left_drag(DVec2::new(5.0, 5.0), 1.0);
        s.on_left_release(1.0);
        assert!(s.sketch.points[start_idx].length() < 1e-9);
        // Translating the whole line keeps the origin end in place.
        let mid = (s.sketch.points[start_idx] + s.sketch.points[end_idx]) * 0.5;
        s.update_cursor(mid, 1.0);
        s.on_left_press(mid, 1.0);
        s.on_left_drag(mid + DVec2::new(4.0, -6.0), 1.0);
        s.on_left_release(1.0);
        assert!(s.sketch.points[start_idx].length() < 1e-9);
    }

    // ------------------------------------------------------------------------------------
    // Midpoint (and Symmetric) on three points
    // ------------------------------------------------------------------------------------

    #[test]
    fn test_midpoint_and_symmetric_on_three_points() {
        for use_symmetric in [false, true] {
            let mut s = session();
            s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
            // Two segment ends and a third point roughly between them (selection order mixed).
            let (pa, pb, pm) = (DVec2::new(0.0, 0.0), DVec2::new(20.0, 10.0), DVec2::new(8.0, 7.0));
            s.sketch.points = vec![pa, DVec2::new(0.0, -15.0), pm, pb, DVec2::new(20.0, -15.0)];
            s.sketch.curves = vec![
                SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
                SketchCurve::Line { id: 2, start_idx: 3, end_idx: 4 },
            ];
            s.sketch.user_points.push(2);
            s.selected_points = vec![0, 2, 3];
            let res = if use_symmetric { s.apply_symmetric() } else { s.apply_midpoint_cmd() };
            assert!(res.is_ok(), "{res:?}");
            let mid = (s.sketch.points[0] + s.sketch.points[3]) * 0.5;
            assert!((s.sketch.points[2] - mid).length() < 1e-6, "symmetric={use_symmetric}: {:?} vs {mid:?}", s.sketch.points[2]);

            // Move one endpoint: the midpoint follows.
            s.update_cursor(s.sketch.points[4], 1.0);
            let start = s.sketch.points[4];
            s.on_left_press(start, 1.0);
            s.on_left_drag(start + DVec2::new(6.0, 9.0), 1.0);
            s.on_left_release(1.0);
            let line_end = s.sketch.points[3];
            assert!((line_end - pb).length() > 1.0, "the dragged line moved its end point");
            s.update_cursor(line_end, 1.0);
            s.on_left_press(line_end, 1.0);
            s.on_left_drag(line_end + DVec2::new(10.0, -4.0), 1.0);
            s.on_left_drag(line_end + DVec2::new(12.0, -5.0), 1.0);
            s.on_left_release(1.0);
            let mid = (s.sketch.points[0] + s.sketch.points[3]) * 0.5;
            assert!((s.sketch.points[3] - line_end).length() > 1.0, "endpoint was dragged");
            assert!((s.sketch.points[2] - mid).length() < 1e-4, "symmetric={use_symmetric}: midpoint kept after drag");
        }

        // Clicking the third point with the Midpoint tool pending applies it.
        let mut s = session();
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.sketch.points = vec![DVec2::new(0.0, 0.0), DVec2::new(30.0, 0.0), DVec2::new(14.0, 3.0)];
        s.sketch.user_points = vec![0, 1, 2];
        assert!(s.apply_midpoint_cmd().is_ok());
        for p in [DVec2::new(0.0, 0.0), DVec2::new(30.0, 0.0), DVec2::new(14.0, 3.0)] {
            s.update_cursor(p, 1.0);
            s.on_left_click(1.0);
        }
        assert!(s.sketch.constraints.iter().any(|c| matches!(c, SketchConstraint::Midpoint { pt_idx: 2, .. })));
        let mid = (s.sketch.points[0] + s.sketch.points[1]) * 0.5;
        assert!((s.sketch.points[2] - mid).length() < 1e-6);
    }

    // ------------------------------------------------------------------------------------
    // Project upstream geometry picked in 3D, not at its projected 2D location
    // ------------------------------------------------------------------------------------

    #[test]
    fn test_project_upstream_entity_by_source_regardless_of_cursor() {
        // Part: hex-tessellated hole rim (edge 40) on cylinder face 7, plus a straight top edge
        // (edge 41) at z = 10. Upstream sketch 5 with one line (curve 3).
        let mut snapshot = part_with_hex_hole_edge(true);
        {
            let mut mesh = (*snapshot.parts[0].mesh).clone();
            mesh.edges.push(inventia_protocol::EdgePolyline {
                edge_id: 41,
                part_id: 1,
                local_edge_index: 1,
                points_mm: vec![[0.0, 60.0, 10.0], [40.0, 60.0, 10.0]],
            });
            snapshot.parts[0].mesh = mesh.into();
        }
        let mut upstream = SketchData::new(5, "S5".into(), SketchPlaneRef::Datum(DatumPlane::Top));
        upstream.points = vec![DVec2::new(-30.0, -20.0), DVec2::new(-10.0, -25.0)];
        upstream.curves = vec![SketchCurve::Line { id: 3, start_idx: 0, end_idx: 1 }];
        snapshot.features.push(FeatureNode::Sketch(upstream));

        let refs = ProjectedSketchRefs::from_snapshot(9, PlaneFrame3::from_datum(DatumPlane::Top), &snapshot, false);
        let cursor_far_away = DVec2::new(500.0, -400.0);
        let edge_line = ExternalRefSource::PartEdge { part_id: 1, edge_id: 41, p0_mm: [0.0, 60.0, 10.0], p1_mm: [40.0, 60.0, 10.0] };
        let rim_edge = ExternalRefSource::PartEdge { part_id: 1, edge_id: 40, p0_mm: [0.0; 3], p1_mm: [0.0; 3] };
        let vertex = ExternalRefSource::PartVertex { part_id: 1, local_pos_mm: [40.0, 60.0, 10.0], edge_id: Some(41), at_end: true };
        let cyl = ExternalRefSource::CylinderFace {
            part_id: 1,
            face_id: 7,
            axis_origin_mm: [20.0, 30.0, 0.0],
            axis_dir: [0.0, 0.0, 1.0],
            radius_mm: 5.0,
        };
        let sk_curve = ExternalRefSource::SketchCurve { sketch_id: 5, curve_id: 3 };

        // Direct API.
        let mut s = session();
        s.set_refs(refs.clone());
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.update_cursor(cursor_far_away, 1.0);
        let Some(MaterializedRef::Curve(l)) = s.project_external_source(&edge_line) else { panic!("edge") };
        let Some(SketchCurve::Line { start_idx, end_idx, .. }) = s.sketch.curves.iter().find(|c| c.id() == l).copied() else { panic!() };
        assert_eq!((s.sketch.points[start_idx], s.sketch.points[end_idx]), (DVec2::new(0.0, 60.0), DVec2::new(40.0, 60.0)));
        let Some(MaterializedRef::Point(v)) = s.project_external_source(&vertex) else { panic!("vertex") };
        assert_eq!(s.sketch.points[v], DVec2::new(40.0, 60.0));
        for src in [&cyl, &rim_edge] {
            let Some(MaterializedRef::Curve(c)) = s.project_external_source(src) else { panic!("{src:?}") };
            let Some(SketchCurve::Circle { center_idx, radius_mm, .. }) = s.sketch.curves.iter().find(|k| k.id() == c).copied()
            else {
                panic!("{src:?} must project as a circle")
            };
            assert_eq!(s.sketch.points[center_idx], DVec2::new(20.0, 30.0));
            assert!((radius_mm - 5.0).abs() < 1e-9);
        }
        let Some(MaterializedRef::Curve(k)) = s.project_external_source(&sk_curve) else { panic!("sketch curve") };
        assert!(s.sketch.is_reference_curve(k));
        assert!(s.project_external_source(&ExternalRefSource::SketchCurve { sketch_id: 5, curve_id: 99 }).is_none());

        // Interactive: hover the 3D pick, then click with Use/Project while the 2D cursor is
        // nowhere near the projection.
        let mut s = session();
        s.set_refs(refs);
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.set_tool(SketchTool::UseProject);
        for src in [&edge_line, &vertex, &cyl, &sk_curve] {
            s.update_cursor(cursor_far_away, 1.0);
            assert!(s.hover_external_source(src), "{src:?}");
            assert!(!s.external_hover_lines.is_empty());
            assert!(s.on_left_click(1.0), "{src:?} projected on click");
        }
        assert_eq!(s.sketch.external_bindings.len(), 4);
        assert!(s.sketch.external_bindings.iter().any(|b| b.source.same_entity(&sk_curve)));
    }

    // ------------------------------------------------------------------------------------
    // Smart Dimension preview == commit
    // ------------------------------------------------------------------------------------

    /// Circle 1 at (0, 0) r 5 and circle 2 at (30, 30) r 5 (centres are points 0 and 1),
    /// Smart Dimension tool active.
    fn two_circles_session() -> ActiveSketchSession {
        let mut s = session();
        s.sketch.points = vec![DVec2::ZERO, DVec2::new(30.0, 30.0)];
        s.sketch.curves = vec![
            SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 5.0 },
            SketchCurve::Circle { id: 2, center_idx: 1, radius_mm: 5.0 },
        ];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.set_tool(SketchTool::SmartDimension);
        s
    }

    #[test]
    fn c017_placement_preview_kind_is_the_committed_kind() {
        // Every placement position, including ones next to the centres' H/V guides where the
        // cursor snaps, commits exactly the kind the preview showed.
        let mut seen = Vec::new();
        for ix in -4..=10 {
            for iy in -4..=10 {
                let place = DVec2::new(ix as f64 * 5.0 + 0.3, iy as f64 * 5.0 - 0.2);
                let mut s = two_circles_session();
                assert!(!click_at(&mut s, DVec2::ZERO));
                assert!(!click_at(&mut s, DVec2::new(30.0, 30.0)));
                assert!(matches!(s.dim_stage, DimStage::Placing(_)));
                s.update_cursor(place, 1.0);
                let preview = s.dimension_preview().expect("placement has a preview");
                assert!(!s.preview_segments().is_empty());
                assert!(s.on_left_click(1.0));
                let d = dims(&s);
                assert_eq!(d.len(), 1);
                assert_eq!(d[0].0, preview.kind, "placing at {place:?}");
                assert_eq!(d[0].1, preview.label_pos_uv, "label where the preview showed it");
                seen.push(preview.kind);
            }
        }
        for want in [
            DimensionKind::Horizontal { p0: 0, p1: 1 },
            DimensionKind::Vertical { p0: 0, p1: 1 },
            DimensionKind::Direct { p0: 0, p1: 1 },
        ] {
            assert!(seen.contains(&want), "{want:?} is reachable");
        }

        // Two centres placed in the aligned zone commit Direct.
        let mut s = two_circles_session();
        click_at(&mut s, DVec2::ZERO);
        click_at(&mut s, DVec2::new(30.0, 30.0));
        s.update_cursor(DVec2::new(25.0, 5.0), 1.0);
        assert_eq!(s.dimension_preview().unwrap().kind, DimensionKind::Direct { p0: 0, p1: 1 });
        assert!(s.on_left_click(1.0));
        assert_eq!(dims(&s)[0].0, DimensionKind::Direct { p0: 0, p1: 1 });
    }

    #[test]
    fn c018_one_picked_circle_previews_only_its_diameter_while_hovering_other_curves() {
        let (mut s, circle, _line) = circle_point_line_session();
        assert!(!click_at(&mut s, DVec2::new(5.0, 0.0)), "first click picks the circle");
        assert!(matches!(s.dim_stage, DimStage::PickedCircle { circle_id, .. } if circle_id == circle));
        // Hover the line (another curve) without clicking.
        s.update_cursor(DVec2::new(50.0, 15.0), 1.0);
        assert!(s.hovered_curve.is_some(), "the line is hovered");
        let p = s.dimension_preview().expect("diameter preview");
        assert_eq!(p.kind, DimensionKind::Diameter { curve_id: circle });
        assert_eq!(p.label_pos_uv, DVec2::new(50.0, 15.0), "label under the cursor");
        assert!((p.value_mm - 10.0).abs() < 1e-9);
        let segs = s.preview_segments();
        assert_eq!(
            segs,
            dimension_shape_segments(p.kind, p.label_pos_uv, &s.sketch.points, &s.sketch.curves),
            "nothing but the diameter shape"
        );
        // No segment ends on the hovered line (no triangle towards it).
        let on_line = |q: DVec2| (q.x - 50.0).abs() < 1e-6 && q != DVec2::new(50.0, 15.0);
        assert!(segs.iter().all(|(a, b)| !on_line(*a) && !on_line(*b)), "{segs:?}");

        // Same for a picked line hovering a circle: only its length at the cursor.
        let (mut s, circle, line) = circle_point_line_session();
        click_at(&mut s, DVec2::new(50.0, 15.0));
        assert!(matches!(s.dim_stage, DimStage::PickedLine { line_id, .. } if line_id == line));
        s.update_cursor(DVec2::new(0.0, 5.0), 1.0);
        assert_eq!(s.hovered_curve, Some(circle));
        let p = s.dimension_preview().unwrap();
        assert!(matches!(p.kind, DimensionKind::Vertical { p0: 2, p1: 3 }), "{:?}", p.kind);
    }

    #[test]
    fn c019_second_geometry_click_enters_placement_and_the_placing_click_commits_the_preview() {
        // Line A (0,0)-(0,20) id 1, line B (10,0)-(10,20) id 2 (parallel), line C (20,0)-(40,20)
        // id 3 (angled), circle id 4 at (60,10) r 5.
        let fresh = || {
            let mut s = session();
            s.sketch.points = vec![
                DVec2::new(0.0, 0.0),
                DVec2::new(0.0, 20.0),
                DVec2::new(10.0, 0.0),
                DVec2::new(10.0, 20.0),
                DVec2::new(20.0, 0.0),
                DVec2::new(40.0, 20.0),
                DVec2::new(60.0, 10.0),
            ];
            s.sketch.curves = vec![
                SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
                SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
                SketchCurve::Line { id: 3, start_idx: 4, end_idx: 5 },
                SketchCurve::Circle { id: 4, center_idx: 6, radius_mm: 5.0 },
            ];
            s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
            s.set_tool(SketchTool::SmartDimension);
            s
        };
        let cases: [(DVec2, DVec2, DVec2, fn(DimensionKind) -> bool); 5] = [
            (DVec2::new(0.0, 7.0), DVec2::new(10.0, 13.0), DVec2::new(5.0, 30.0), |k| {
                k == DimensionKind::LineLineDistance { line_a: 1, line_b: 2 }
            }),
            (DVec2::new(0.0, 7.0), DVec2::new(30.0, 10.0), DVec2::new(8.0, 25.0), |k| {
                k == DimensionKind::Angle { line_a: 1, line_b: 3 }
            }),
            (DVec2::new(0.0, 7.0), DVec2::new(0.0, 13.0), DVec2::new(-8.0, 10.0), |k| {
                k == DimensionKind::Vertical { p0: 0, p1: 1 }
            }),
            (DVec2::new(65.0, 10.0), DVec2::new(60.0, 15.0), DVec2::new(75.0, 25.0), |k| {
                k == DimensionKind::Diameter { curve_id: 4 }
            }),
            (DVec2::new(65.0, 10.0), DVec2::new(10.0, 13.0), DVec2::new(40.0, 40.0), |k| {
                matches!(k, DimensionKind::CircleLineDistance { circle_id: 4, line_id: 2, .. })
            }),
        ];
        for (first, second, place, want) in cases {
            let mut s = fresh();
            assert!(!click_at(&mut s, first));
            assert!(!click_at(&mut s, second), "{first:?} -> {second:?}: the second pick commits nothing");
            assert!(dims(&s).is_empty());
            assert!(matches!(s.dim_stage, DimStage::Placing(_)), "{first:?} -> {second:?}");
            s.update_cursor(place, 1.0);
            let p = s.dimension_preview().expect("placement preview");
            assert!(want(p.kind), "{first:?} -> {second:?}: preview {:?}", p.kind);
            assert_eq!(p.label_pos_uv, place, "the preview label sits at the cursor");
            assert!(!s.preview_segments().is_empty());
            assert!(s.on_left_click(1.0));
            assert_eq!(dims(&s), vec![(p.kind, place)], "the placing click commits the preview");
            assert_eq!(s.dim_stage, DimStage::Idle);
        }
    }

    #[test]
    fn c020_two_circle_perimeter_clicks_measure_outer_to_outer() {
        // Circles 1 at (0,0) and 2 at (30,30), r 5. Clicks on the far / side rims are outer.
        let d = std::f64::consts::FRAC_1_SQRT_2 * 5.0;
        for (first, second) in [
            (DVec2::new(-d, -d), DVec2::new(30.0 + d, 30.0 + d)), // far sides
            (DVec2::new(-4.0, 3.0), DVec2::new(34.0, 27.0)),      // sides, away from the centre line
            (DVec2::new(-5.0, 0.0), DVec2::new(30.0, 35.0)),
        ] {
            let mut s = two_circles_session();
            assert!(!click_at(&mut s, first));
            assert!(matches!(s.dim_stage, DimStage::PickedCircle { circle_id: 1, .. }), "{first:?} picks circle 1's rim");
            assert!(!click_at(&mut s, second));
            let want = DimensionKind::CircleCircleDistance { circle_a: 1, circle_b: 2, anchor_a: 2, anchor_b: 2 };
            s.update_cursor(DVec2::new(5.0, 30.0), 1.0);
            let p = s.dimension_preview().expect("placement preview");
            assert_eq!(p.kind, want, "{first:?} -> {second:?}");
            let span = (DVec2::new(30.0, 30.0)).length() + 10.0;
            assert!((p.value_mm - span).abs() < 1e-9, "outer-to-outer span previewed");
            // The previewed witness lines start on the two outer rim points.
            let segs = s.preview_segments();
            let u = DVec2::new(30.0, 30.0).normalize();
            let (rim_a, rim_b) = (-u * 5.0, DVec2::new(30.0, 30.0) + u * 5.0);
            assert!(segs.iter().any(|(a, _)| (*a - rim_a).length() < 1e-9), "{segs:?}");
            assert!(segs.iter().any(|(a, _)| (*a - rim_b).length() < 1e-9), "{segs:?}");
            assert!(s.on_left_click(1.0));
            assert_eq!(dims(&s)[0].0, want, "committed anchors match the preview");
        }

        // Facing rims give inner-to-inner.
        let mut s = two_circles_session();
        click_at(&mut s, DVec2::new(d, d));
        click_at(&mut s, DVec2::new(30.0 - d, 30.0 - d));
        click_at(&mut s, DVec2::new(5.0, 30.0));
        assert_eq!(dims(&s)[0].0, DimensionKind::CircleCircleDistance { circle_a: 1, circle_b: 2, anchor_a: 1, anchor_b: 1 });

        // Both centres: centre-to-centre.
        let mut s = two_circles_session();
        click_at(&mut s, DVec2::ZERO);
        click_at(&mut s, DVec2::new(30.0, 30.0));
        s.update_cursor(DVec2::new(25.0, 5.0), 1.0);
        let p = s.dimension_preview().unwrap();
        assert!((p.value_mm - DVec2::new(30.0, 30.0).length()).abs() < 1e-9);
        assert!(s.on_left_click(1.0));
        assert_eq!(dims(&s)[0].0, DimensionKind::Direct { p0: 0, p1: 1 }, "centre to centre");
    }

    #[test]
    fn b4_001_undo_after_a_line_leaves_no_points_or_curves() {
        let mut s = session();
        let before = s.sketch.clone();
        s.set_tool(SketchTool::Line);
        s.update_cursor(DVec2::new(0.0, 0.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(20.0, 5.0), 1.0);
        assert!(s.on_left_click(1.0));
        assert_eq!(s.sketch.curves.len(), 1);
        assert!(s.undo());
        assert!(s.sketch.points.is_empty(), "undo left points behind: {:?}", s.sketch.points);
        assert!(s.sketch.curves.is_empty());
        assert_eq!(s.sketch, before, "undo restores the state before the line");
        // Redo brings the line back with exactly its two endpoints.
        assert!(s.redo());
        assert_eq!((s.sketch.curves.len(), s.sketch.points.len()), (1, 2));
    }

    /// Two lines (0,0)-(10,0) and (10,0)-(10,10) drawn as one chain: they share point 1.
    fn two_line_chain() -> ActiveSketchSession {
        let mut s = session();
        s.set_tool(SketchTool::Line);
        for uv in [DVec2::ZERO, DVec2::new(10.0, 0.0), DVec2::new(10.0, 10.0)] {
            s.update_cursor(uv, 1.0);
            s.on_left_click(1.0);
        }
        s.cancel_or_escape();
        s.set_tool(SketchTool::Select);
        assert_eq!((s.sketch.curves.len(), s.sketch.points.len()), (2, 3));
        s
    }

    #[test]
    fn b4_007_deleting_a_shared_endpoint_keeps_both_lines() {
        let mut s = two_line_chain();
        let corner = DVec2::new(10.0, 0.0);
        s.update_cursor(corner, 1.0);
        s.on_left_click(1.0);
        assert_eq!(s.selected_points, vec![1]);
        let before = s.sketch.clone();
        s.delete_selected_or_hovered();
        assert_eq!(s.sketch.curves.len(), 2, "lines through the endpoint must remain");
        assert_eq!(s.sketch.points.len(), 3);
        assert_eq!(s.sketch, before, "deleting a plain endpoint changes nothing");
        assert!(s.undo());
        assert_eq!(s.sketch.curves.len(), 1, "the no-op delete added no undo step: undo removes the second line");

        // Hovered (not selected) endpoint + Delete: same rule.
        let mut s = two_line_chain();
        s.update_cursor(corner, 1.0);
        assert_eq!(s.hovered_point, Some(1));
        s.delete_selected_or_hovered();
        assert_eq!((s.sketch.curves.len(), s.sketch.points.len()), (2, 3));
    }

    #[test]
    fn b4_007_deleting_a_user_point_on_an_endpoint_removes_only_the_point() {
        let mut s = two_line_chain();
        let corner = DVec2::new(10.0, 0.0);
        s.set_tool(SketchTool::Point);
        s.update_cursor(corner, 1.0);
        assert!(s.on_left_click(1.0));
        assert_eq!(s.sketch.user_points, vec![1], "the point is placed on the shared endpoint");
        s.set_tool(SketchTool::Select);
        s.update_cursor(corner, 1.0);
        s.on_left_click(1.0);
        assert_eq!(s.selected_points, vec![1]);
        s.delete_selected_or_hovered();
        assert!(s.sketch.user_points.is_empty(), "the user point is deleted");
        assert_eq!(s.sketch.curves.len(), 2, "lines remain");
        assert_eq!(s.sketch.points.len(), 3, "endpoints remain");
        assert_eq!(s.sketch.points[1], corner);
        // Undo brings the user point back.
        assert!(s.undo());
        assert_eq!(s.sketch.user_points, vec![1]);

        // A free-standing user point is still deleted outright.
        let mut s = session();
        s.set_tool(SketchTool::Point);
        s.update_cursor(DVec2::new(5.0, 5.0), 1.0);
        s.on_left_click(1.0);
        s.set_tool(SketchTool::Select);
        s.selected_points = vec![0];
        s.delete_selected_or_hovered();
        assert!(s.sketch.points.is_empty() && s.sketch.user_points.is_empty());
    }

    /// Hovers and clicks `uv` in plain Select; returns the hovered and the selected constraint.
    fn hover_and_click(s: &mut ActiveSketchSession, uv: DVec2) -> (Option<usize>, Vec<usize>) {
        s.update_cursor(uv, 1.0);
        let hovered = s.hovered_constraint;
        s.on_left_press(uv, 1.0);
        s.on_left_release(1.0);
        let selected = std::mem::take(&mut s.selected_constraints);
        (hovered, selected)
    }

    #[test]
    fn b4_027_dimension_picking_matches_the_rendered_dimension() {
        // 0.1 mm per px: the pick tolerance is CURVE_SNAP_PX = 6 px = 0.6 mm, 2 px = 0.2 mm.
        let tol = CURVE_SNAP_PX * 0.1;
        let two_px = 0.2;

        // Direct dimension (0,0)-(20,0), label at (10,4): witness line at x = 0.
        let mut s = dimensioned_session();
        assert_eq!(hover_and_click(&mut s, DVec2::new(10.0, 4.0)), (Some(0), vec![0]), "label");
        assert_eq!(hover_and_click(&mut s, DVec2::new(0.0, 2.0)), (Some(0), vec![0]), "witness line");
        assert_eq!(hover_and_click(&mut s, DVec2::new(tol + two_px, 2.0)), (None, vec![]), "2 px beside the witness");

        // Angle dimension between the X and Y lines: drawn as an arc of radius |label| = 20.
        let mut s = session();
        s.sketch.points = vec![DVec2::ZERO, DVec2::new(30.0, 0.0), DVec2::new(0.0, 30.0)];
        s.sketch.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 0, end_idx: 2 },
        ];
        let label = DVec2::new(1.0, 1.0).normalize() * 20.0;
        s.sketch.constraints = vec![SketchConstraint::Dimension {
            id: 9,
            kind: DimensionKind::Angle { line_a: 1, line_b: 2 },
            value_mm: 90.0,
            label_pos_uv: label,
            driven: false,
            tolerance: None,
            expression: None,
        }];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        let on_arc = DVec2::from_angle(10f64.to_radians());
        assert_eq!(hover_and_click(&mut s, label), (Some(0), vec![0]), "angle label");
        assert_eq!(hover_and_click(&mut s, on_arc * 20.0), (Some(0), vec![0]), "angle arc");
        assert_eq!(hover_and_click(&mut s, on_arc * (20.0 + tol + two_px)), (None, vec![]), "2 px outside the arc");
        assert_eq!(hover_and_click(&mut s, on_arc * (20.0 - tol - two_px)), (None, vec![]), "2 px inside the arc");
    }

    // ------------------------------------------------------------------------------------
    // Tangent inference while drawing a line / 3-point arc
    // ------------------------------------------------------------------------------------

    const S45: f64 = std::f64::consts::FRAC_1_SQRT_2;

    /// A 45 degree arc (id 1) about the origin, r = 10, from (10, 0) to (7.07, 7.07)
    /// (points: 0 centre, 1 start, 2 end), at 0.1 mm per pixel.
    fn arc_session() -> ActiveSketchSession {
        let mut s = session();
        s.sketch.points = vec![DVec2::ZERO, DVec2::new(10.0, 0.0), DVec2::new(10.0 * S45, 10.0 * S45)];
        s.sketch.curves = vec![SketchCurve::Arc { id: 1, center_idx: 0, start_idx: 1, end_idx: 2, ccw: true }];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s
    }

    /// A circle (id 1) about the origin, r = 10 (point 0 = centre), at 0.1 mm per pixel.
    fn circle_session() -> ActiveSketchSession {
        let mut s = session();
        s.sketch.points = vec![DVec2::ZERO];
        s.sketch.curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 }];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s
    }

    fn tangents(s: &ActiveSketchSession) -> Vec<(u32, u32)> {
        s.sketch
            .constraints
            .iter()
            .filter_map(|c| match *c {
                SketchConstraint::Tangent { curve_a, curve_b } => Some((curve_a, curve_b)),
                _ => None,
            })
            .collect()
    }

    fn line_of(s: &ActiveSketchSession, id: u32) -> (DVec2, DVec2) {
        match s.sketch.curves.iter().find(|c| c.id() == id) {
            Some(SketchCurve::Line { start_idx, end_idx, .. }) => (s.sketch.points[*start_idx], s.sketch.points[*end_idx]),
            other => panic!("curve {id} is not a line: {other:?}"),
        }
    }

    /// Distance from `c` to the infinite line through `a`, `b`.
    fn line_distance(a: DVec2, b: DVec2, c: DVec2) -> f64 {
        (b - a).normalize().perp_dot(c - a).abs()
    }

    #[test]
    fn b4_004a_line_from_an_arc_endpoint_near_the_tangent_gets_a_tangent_constraint() {
        let mut s = arc_session();
        s.set_tool(SketchTool::Line);
        let end = DVec2::new(10.0 * S45, 10.0 * S45);
        let tangent = DVec2::new(-S45, S45);
        // Start on the arc end point.
        s.update_cursor(end, 1.0);
        assert_eq!(s.active_snap, Some(SnapKind::Endpoint(2)));
        assert!(!s.on_left_click(1.0));
        assert_eq!(s.chain_last_idx, Some(2));
        // Drawn direction 2 degrees off the tangent: inferred, the cursor sits on the tangent.
        let off = DVec2::from_angle(2f64.to_radians()).rotate(tangent);
        s.update_cursor(end + off * 15.0, 1.0);
        let hint = s.tangent_hint.expect("tangent inferred while drawing");
        assert_eq!(hint.curve_id, 1);
        assert_eq!(s.active_snap, Some(SnapKind::Tangent(1)), "badge / snap label");
        let (cur, snapped) = s.cursor_uv.unwrap();
        assert!(snapped && line_distance(end, end + tangent, cur) < 1e-9, "cursor on the tangent: {cur:?}");
        assert!(s.on_left_click(1.0));
        let line_id = s.sketch.curves.last().unwrap().id();
        assert_eq!(tangents(&s), vec![(line_id, 1)]);
        // The solved line is tangent: perpendicular to the radius at the shared end point.
        let (a, b) = line_of(&s, line_id);
        let c = s.sketch.points[0];
        let radial = (a - c).normalize();
        assert!((b - a).normalize().dot(radial).abs() < 1e-6, "solved line is tangent");
        assert!(s.tangent_hint.is_none());
    }

    #[test]
    fn b4_004a_line_far_from_the_tangent_gets_no_tangent() {
        let mut s = arc_session();
        s.set_tool(SketchTool::Line);
        let end = DVec2::new(10.0 * S45, 10.0 * S45);
        s.update_cursor(end, 1.0);
        s.on_left_click(1.0);
        let off = DVec2::from_angle(20f64.to_radians()).rotate(DVec2::new(-S45, S45));
        s.update_cursor(end + off * 15.0, 1.0);
        assert!(s.tangent_hint.is_none());
        assert!(s.on_left_click(1.0));
        assert!(tangents(&s).is_empty());
    }

    #[test]
    fn b4_004a_line_started_on_a_circle_near_the_tangent_is_tangent_to_it() {
        let mut s = circle_session();
        s.set_tool(SketchTool::Line);
        let on = DVec2::from_angle(30f64.to_radians()) * 10.0;
        s.update_cursor(on, 1.0);
        assert_eq!(s.active_snap, Some(SnapKind::OnCurve(1)));
        s.on_left_click(1.0);
        let tangent = DVec2::from_angle(120f64.to_radians());
        let off = DVec2::from_angle(-3f64.to_radians()).rotate(tangent);
        s.update_cursor(on + off * 25.0, 1.0);
        assert_eq!(s.tangent_hint.map(|h| h.curve_id), Some(1));
        assert!(s.on_left_click(1.0));
        let line_id = s.sketch.curves.last().unwrap().id();
        assert_eq!(tangents(&s), vec![(line_id, 1)]);
        let (a, b) = line_of(&s, line_id);
        let SketchCurve::Circle { center_idx, radius_mm, .. } = s.sketch.curves[0] else { panic!() };
        assert!((line_distance(a, b, s.sketch.points[center_idx]) - radius_mm).abs() < 1e-6, "solved line touches the circle");

        // Away from tolerance (25 degrees): no Tangent.
        let mut s = circle_session();
        s.set_tool(SketchTool::Line);
        s.update_cursor(on, 1.0);
        s.on_left_click(1.0);
        s.update_cursor(on + DVec2::from_angle(-25f64.to_radians()).rotate(tangent) * 20.0, 1.0);
        assert!(s.tangent_hint.is_none());
        s.on_left_click(1.0);
        assert!(tangents(&s).is_empty());
    }

    /// A line coming from a free point up to a circle / arc snaps to the tangent touch point.
    #[test]
    fn a_line_ending_near_a_curve_snaps_tangent_to_it() {
        // From (-20, 10) the upper tangent of the r = 10 circle touches at (0, 10).
        for past in [false, true] {
            let mut s = circle_session();
            s.set_tool(SketchTool::Line);
            click_at(&mut s, DVec2::new(-20.0, 10.0));
            let target = if past { DVec2::new(15.0, 10.6) } else { DVec2::new(-0.5, 10.6) };
            s.update_cursor(target, 1.0);
            assert_eq!(s.active_snap, Some(if past { SnapKind::Tangent(1) } else { SnapKind::TangentPoint(1) }), "past {past}");
            assert!(s.on_left_click(1.0));
            let line_id = s.sketch.curves.last().unwrap().id();
            assert_eq!(tangents(&s), vec![(line_id, 1)]);
            let (a, b) = line_of(&s, line_id);
            assert!((line_distance(a, b, s.sketch.points[0]) - 10.0).abs() < 1e-6, "touches the circle");
            assert!(if past { b.x > 10.0 } else { b.length() - 10.0 < 1e-6 }, "end {b:?}");
        }
        // A line that clearly crosses the circle stays as drawn.
        let mut s = circle_session();
        s.set_tool(SketchTool::Line);
        click_at(&mut s, DVec2::new(-20.0, 10.0));
        s.update_cursor(DVec2::new(-9.9, 1.0), 1.0);
        assert!(s.tangent_hint.is_none(), "{:?}", s.active_snap);
        // The missing part of an arc's circle does not catch lines.
        let mut s = arc_session();
        s.set_tool(SketchTool::Line);
        click_at(&mut s, DVec2::new(-20.0, -10.0));
        s.update_cursor(DVec2::new(-0.5, -10.6), 1.0);
        assert!(s.tangent_hint.is_none(), "{:?}", s.active_snap);
    }

    #[test]
    fn a_line_ending_on_an_arc_end_point_along_the_tangent_turns_tangent() {
        let mut s = arc_session();
        s.set_tool(SketchTool::Line);
        click_at(&mut s, DVec2::new(10.4, -20.0));
        s.update_cursor(DVec2::new(10.1, 0.1), 1.0);
        assert_eq!(s.active_snap, Some(SnapKind::Endpoint(1)));
        assert!(s.on_left_click(1.0));
        let line_id = s.sketch.curves.last().unwrap().id();
        assert_eq!(tangents(&s), vec![(line_id, 1)]);
        let (a, b) = line_of(&s, line_id);
        assert!((b - a).normalize().dot((b - s.sketch.points[0]).normalize()).abs() < 1e-6, "tangent at the shared point");
    }

    /// Draws a 3-point arc from `p1` to `p2`, the third click near `p3`.
    fn draw_arc(s: &mut ActiveSketchSession, p1: DVec2, p2: DVec2, p3: DVec2) -> u32 {
        s.set_tool(SketchTool::Arc);
        click_at(s, p1);
        click_at(s, p2);
        s.update_cursor(p3, 1.0);
        assert!(s.on_left_click(1.0), "arc committed");
        s.sketch.curves.last().unwrap().id()
    }

    fn arc_center_radius(s: &ActiveSketchSession, id: u32) -> (DVec2, f64, usize, usize) {
        match s.sketch.curves.iter().find(|c| c.id() == id) {
            Some(SketchCurve::Arc { center_idx, start_idx, end_idx, .. }) => {
                let c = s.sketch.points[*center_idx];
                (c, (s.sketch.points[*start_idx] - c).length(), *start_idx, *end_idx)
            }
            other => panic!("curve {id} is not an arc: {other:?}"),
        }
    }

    #[test]
    fn b4_004b_arc_from_an_arc_endpoint_near_tangency_gets_a_tangent_constraint() {
        // Existing arc (id 1) about the origin ends at (10, 0) (point 1); its tangent there is
        // vertical. A tangent new arc from (10, 0) to (20, 10) has its centre on the X axis:
        // c = (20, 0), r = 10, so it passes (10 + 10 - 10 cos 45, 10 sin 45).
        let mut s = arc_session();
        let start = DVec2::new(10.0, 0.0);
        let end = DVec2::new(20.0, 10.0);
        let c_tan = DVec2::new(20.0, 0.0);
        // Third point a little off the tangent arc (the drawn arc is within a few degrees).
        let on_tan = c_tan + DVec2::from_angle(135f64.to_radians()) * 10.0;
        let near = on_tan + DVec2::new(0.15, 0.1);
        s.set_tool(SketchTool::Arc);
        click_at(&mut s, start);
        click_at(&mut s, end);
        s.update_cursor(near, 1.0);
        let hint = s.tangent_hint.expect("tangent inferred while drawing the arc");
        assert_eq!((hint.curve_id, hint.at_point), (1, 1));
        assert_eq!(s.active_snap, Some(SnapKind::Tangent(1)));
        let (cur, _) = s.cursor_uv.unwrap();
        assert!(((cur - c_tan).length() - 10.0).abs() < 1e-6, "third point snapped onto the tangent arc: {cur:?}");
        assert!(s.on_left_click(1.0));
        let id = s.sketch.curves.last().unwrap().id();
        assert_eq!(tangents(&s), vec![(id, 1)]);
        // Solved geometry: both centres on one line through the shared point (tangent there).
        let (c_new, _, a, _) = arc_center_radius(&s, id);
        let shared = s.sketch.points[a];
        let c_old = s.sketch.points[0];
        assert!((shared - c_new).normalize().perp_dot((shared - c_old).normalize()).abs() < 1e-6, "solved arcs are tangent");

        // Far from tangency: no Tangent.
        let mut s = arc_session();
        let id = draw_arc(&mut s, start, end, DVec2::new(12.0, 9.0));
        assert!(tangents(&s).is_empty(), "arc {id} is not tangent");
    }

    #[test]
    fn b4_004b_arc_started_on_a_circle_near_tangency_is_tangent_to_it() {
        // Circle r = 10 about the origin; start the arc on it at (0, -10) + 30 degrees off the
        // quadrant, end it outside. The tangent arc's centre lies on the radial line there.
        let mut s = circle_session();
        let start = DVec2::from_angle(-60f64.to_radians()) * 10.0;
        assert!(s.find_snap(start, 0.6).is_some_and(|r| r.kind == SnapKind::OnCurve(1)));
        let end = start + DVec2::new(15.0, 4.0);
        // The unique tangent circle through start and end with its centre on the radial line.
        let n = start.normalize();
        let q = start - end;
        let t = -q.length_squared() / (2.0 * n.dot(q));
        let c_tan = start + n * t;
        let r = t.abs();
        let mid = c_tan + (0.5 * (start + end) - c_tan).normalize() * r;
        s.set_tool(SketchTool::Arc);
        click_at(&mut s, start);
        click_at(&mut s, end);
        s.update_cursor(mid + (mid - c_tan).normalize() * 0.2, 1.0);
        assert_eq!(s.tangent_hint.map(|h| h.curve_id), Some(1));
        assert!(s.on_left_click(1.0));
        let id = s.sketch.curves.last().unwrap().id();
        assert_eq!(tangents(&s), vec![(id, 1)]);
        let (c_new, r_new, _, _) = arc_center_radius(&s, id);
        let SketchCurve::Circle { center_idx, radius_mm, .. } = s.sketch.curves[0] else { panic!() };
        let d = (c_new - s.sketch.points[center_idx]).length();
        let touch = (d - (r_new + radius_mm)).abs().min((d - (r_new - radius_mm).abs()).abs());
        assert!(touch < 1e-6, "solved arc touches the circle: d = {d}, r = {r_new}");
    }

    // ------------------------------------------------------------------------------------
    // Planes as references, Shift without constraints, centerpoint / tangent arcs
    // ------------------------------------------------------------------------------------

    use inventia_protocol::ExternalRefSource as Src;

    fn right_plane() -> (Src, PlaneFrame3) {
        (Src::DatumPlane { plane: DatumPlane::Right }, PlaneFrame3::from_datum(DatumPlane::Right))
    }

    #[test]
    fn a_plane_from_the_tree_takes_coincident_and_symmetric() {
        // Sketch on Top: the Right plane is the line x = 0.
        let (src, frame) = right_plane();
        let mut s = session();
        s.sketch.points = vec![DVec2::new(3.0, 5.0), DVec2::new(-9.0, 7.0)];
        s.sketch.user_points = vec![0, 1];
        s.selected_points = vec![0];
        let _ = s.apply_coincident();
        s.select_plane(src.clone(), &frame).unwrap();
        assert!(s.sketch.points[0].x.abs() < 1e-6, "on the plane: {:?}", s.sketch.points[0]);
        assert!(s.pending_constraint.is_none() && s.selected_curves.is_empty());

        // Symmetric, the plane picked first; the same plane is referenced once.
        let mut s = session();
        s.sketch.points = vec![DVec2::new(3.0, 5.0), DVec2::new(-9.0, 7.0)];
        s.sketch.user_points = vec![0, 1];
        s.select_plane(src.clone(), &frame).unwrap();
        s.selected_points = vec![0, 1];
        s.apply_symmetric_cmd().unwrap();
        let (a, b) = (s.sketch.points[0], s.sketch.points[1]);
        assert!((a.x + b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6, "{a:?} {b:?}");
        s.select_plane(src.clone(), &frame).unwrap();
        assert_eq!((s.sketch.external_bindings.len(), s.selected_curves.len()), (1, 1));
        s.select_plane(src, &frame).unwrap();
        assert!(s.selected_curves.is_empty(), "a second click unselects");

        // The sketch's own plane makes no line in it.
        let own = PlaneFrame3::from_datum(DatumPlane::Top);
        assert!(s.select_plane(Src::DatumPlane { plane: DatumPlane::Top }, &own).is_err());
    }

    #[test]
    fn symmetric_lines_and_mirror_take_the_plane_as_axis_in_any_order() {
        let (src, frame) = right_plane();
        let two_lines = || {
            let mut s = session();
            s.sketch.points = vec![DVec2::new(5.0, 0.0), DVec2::new(8.0, 9.0), DVec2::new(-4.0, 1.0), DVec2::new(-9.0, 9.0)];
            s.sketch.curves = vec![
                SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
                SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
            ];
            s
        };
        let mut s = two_lines();
        s.select_plane(src.clone(), &frame).unwrap();
        s.selected_curves.extend([1, 2]);
        s.apply_symmetric_cmd().unwrap();
        for (a, b) in [(0, 2), (1, 3)] {
            let (a, b) = (s.sketch.points[a], s.sketch.points[b]);
            assert!((a.x + b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6, "{a:?} {b:?}");
        }
        let mut s = two_lines();
        s.select_plane(src.clone(), &frame).unwrap();
        s.selected_curves.push(1);
        s.apply_mirror().unwrap();
        let (a, b) = line_of(&s, s.sketch.curves.last().unwrap().id());
        assert!((a - DVec2::new(-5.0, 0.0)).length() < 1e-6 && (b - DVec2::new(-8.0, 9.0)).length() < 1e-6, "{a:?} {b:?}");

        // Coincident of a line and a plane lays the line on it.
        let mut s = two_lines();
        s.selected_curves = vec![1];
        let _ = s.apply_coincident();
        s.select_plane(src, &frame).unwrap();
        let (a, b) = line_of(&s, 1);
        assert!(a.x.abs() < 1e-6 && b.x.abs() < 1e-6 && (a - b).length() > 1.0, "{a:?} {b:?}");
    }

    #[test]
    fn shift_draws_without_snaps_or_constraints() {
        let end = DVec2::new(10.0 * S45, 10.0 * S45);
        let along = end + DVec2::new(-S45, S45) * 15.0;
        let mut s = arc_session();
        s.set_tool(SketchTool::Line);
        click_at(&mut s, end);
        s.update_cursor(along, 1.0);
        assert!(s.tangent_hint.is_some());
        // Pressing Shift drops the inference without moving the mouse, releasing brings it back.
        assert!(s.set_shift_held(true));
        assert!(s.tangent_hint.is_none() && s.active_snap.is_none() && s.inference_lines.is_empty());
        assert!(s.set_shift_held(false));
        assert!(s.tangent_hint.is_some());
        s.set_shift_held(true);
        s.on_left_click(1.0);
        assert_eq!((s.sketch.curves.len(), s.sketch.constraints.len()), (2, 0));
        // Exactly level, ending on an existing point: neither horizontal nor joined to it.
        let mut s = session();
        s.sketch.points = vec![DVec2::new(20.0, 0.0)];
        s.set_tool(SketchTool::Line);
        s.set_shift_held(true);
        click_at(&mut s, DVec2::new(5.0, 0.0));
        assert!(click_at(&mut s, DVec2::new(20.0, 0.0)));
        assert!(s.sketch.constraints.is_empty() && s.sketch.points.len() == 3, "{:?}", s.sketch.constraints);
        // Outside the drawing tools Shift only adds to a box selection.
        s.set_tool(SketchTool::Select);
        assert!(!s.draws_free());
    }

    #[test]
    fn centerpoint_arc_follows_the_cursor_past_180_degrees_and_both_ways() {
        for dir in [1.0, -1.0] {
            let mut s = session();
            s.snap_grid_mm = None;
            s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
            s.set_tool(SketchTool::CenterPointArc);
            click_at(&mut s, DVec2::new(50.0, 50.0));
            click_at(&mut s, DVec2::new(60.0, 50.0));
            for deg in [40.0, 100.0, 170.0, 230.0] {
                let at = DVec2::from_angle(dir * f64::to_radians(deg));
                s.update_cursor(DVec2::new(50.0, 50.0) + at * 14.0, 1.0);
            }
            let length: f64 = s.preview_segments().iter().map(|(a, b)| (*b - *a).length()).sum();
            assert!((length - 10.0 * 230f64.to_radians()).abs() < 0.1, "preview length {length}");
            assert!(s.on_left_click(1.0));
            let Some(&SketchCurve::Arc { ccw, end_idx, .. }) = s.sketch.curves.last() else { panic!("no arc") };
            assert_eq!(ccw, dir > 0.0);
            let e = s.sketch.points[end_idx] - DVec2::new(50.0, 50.0);
            assert!((e - DVec2::from_angle(dir * 230f64.to_radians()) * 10.0).length() < 1e-6, "{e:?}");
        }
    }

    /// Angle between the arc `id` and `dir` at the arc's start point.
    fn arc_start_dir(s: &ActiveSketchSession, id: u32) -> DVec2 {
        match s.sketch.curves.iter().find(|c| c.id() == id) {
            Some(&SketchCurve::Arc { center_idx, start_idx, ccw, .. }) => {
                let r = (s.sketch.points[start_idx] - s.sketch.points[center_idx]).normalize();
                if ccw { r.perp() } else { -r.perp() }
            }
            other => panic!("curve {id} is not an arc: {other:?}"),
        }
    }

    #[test]
    fn tangent_arc_tool_starts_on_a_curve_and_continues() {
        let mut s = session();
        s.sketch.points = vec![DVec2::ZERO, DVec2::new(20.0, 0.0)];
        s.sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.set_tool(SketchTool::TangentArc);
        click_at(&mut s, DVec2::new(5.0, 15.0));
        assert!(s.chain_last_idx.is_none() && s.sketch.points.len() == 2, "empty space gives no direction");
        click_at(&mut s, DVec2::new(20.0, 0.0));
        assert!(click_at(&mut s, DVec2::new(30.0, 12.0)));
        let first = s.sketch.curves.last().unwrap().id();
        assert!((arc_start_dir(&s, first) - DVec2::X).length() < 1e-6, "leaves along the line");
        assert_eq!(tangents(&s), vec![(first, 1)]);
        // The next arc is tangent to the first.
        assert!(click_at(&mut s, DVec2::new(45.0, 20.0)));
        let second = s.sketch.curves.last().unwrap().id();
        assert_eq!(tangents(&s), vec![(first, 1), (second, first)]);
        // Backwards: more than half a circle, still leaving along the line.
        let mut s2 = session();
        s2.sketch.points = vec![DVec2::ZERO, DVec2::new(20.0, 0.0)];
        s2.sketch.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        s2.set_tool(SketchTool::TangentArc);
        click_at(&mut s2, DVec2::new(20.0, 0.0));
        assert!(click_at(&mut s2, DVec2::new(13.0, 9.0)));
        let id = s2.sketch.curves.last().unwrap().id();
        assert!((arc_start_dir(&s2, id) - DVec2::X).length() < 1e-6);
    }

    #[test]
    fn line_tool_switches_to_a_tangent_arc_and_back_at_the_start_point() {
        let mut s = session();
        s.set_view_metrics(SketchViewMetrics { mm_per_px: 0.1, overlay_pt_scale: 1.0 });
        s.set_tool(SketchTool::Line);
        click_at(&mut s, DVec2::new(3.0, 4.0));
        // The very first point continues nothing: going back to it changes nothing.
        s.update_cursor(DVec2::new(10.0, 9.0), 1.0);
        s.update_cursor(DVec2::new(3.0, 4.0), 1.0);
        assert!(!s.drawing_tangent_arc());
        click_at(&mut s, DVec2::new(23.0, 9.0));
        let end = DVec2::new(23.0, 9.0);
        assert!(!s.drawing_tangent_arc(), "still at the point just clicked");
        let away = DVec2::new(30.0, 22.0);
        for arc in [true, false, true] {
            s.update_cursor(away, 1.0);
            s.update_cursor(end, 1.0);
            assert_eq!(s.drawing_tangent_arc(), arc);
            s.update_cursor(away, 1.0);
            assert_eq!(s.preview_segments().len() > 1, arc);
            // Resting on the point does not switch again.
            assert_eq!(s.drawing_tangent_arc(), arc);
        }
        assert!(s.on_left_click(1.0));
        let id = s.sketch.curves.last().unwrap().id();
        let line = line_of(&s, s.sketch.curves[0].id());
        assert!((arc_start_dir(&s, id) - (line.1 - line.0).normalize()).length() < 1e-6);
        // The segment after an arc is a line again.
        s.update_cursor(DVec2::new(40.0, 41.0), 1.0);
        assert!(!s.drawing_tangent_arc());
        assert!(s.on_left_click(1.0));
        assert!(matches!(s.sketch.curves.last(), Some(SketchCurve::Line { .. })));
    }
}
