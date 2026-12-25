#![forbid(unsafe_code)]

use egui::Color32;
use inventia_math::{DimensionKind, PlaneFrame3, SketchConstraint, Vec2, Vec3};
use inventia_protocol::{ClientRequest, FeatureNode, PlaneCreationMode, PlaneData, SketchPlaneRef};
use inventia_render::OrbitCamera;

use crate::rpc_client::RpcClientHandle;
use crate::sketch_session::{ActiveSketchSession, DimStage, SketchTool, SnapKind};
use crate::ui_state::ClientUiState;
use crate::widgets::WindowPlacement as _;

pub fn format_dim_value(val: f64) -> String {
    if (val - val.round()).abs() < 1e-4 {
        format!("{:.0}", val.round())
    } else if (val * 10.0 - (val * 10.0).round()).abs() < 1e-3 {
        format!("{:.1}", val)
    } else {
        format!("{:.2}", val)
    }
}

/// Label of the Smart Dimension preview: the kind it will commit and its value.
pub fn dimension_preview_text(kind: DimensionKind, value_mm: f64) -> String {
    let v = format_dim_value(value_mm);
    match kind {
        DimensionKind::Horizontal { .. } => format!("Horizontal {v}"),
        DimensionKind::Vertical { .. } => format!("Vertical {v}"),
        DimensionKind::Direct { .. } => format!("Aligned {v}"),
        DimensionKind::Diameter { .. } => format!("Diameter Ø{v}"),
        DimensionKind::Radius { .. } => format!("Radius R{v}"),
        DimensionKind::Angle { .. } => format!("Angle {v}°"),
        DimensionKind::LineLineDistance { .. }
        | DimensionKind::LinePointDistance { .. }
        | DimensionKind::CircleLineDistance { .. }
        | DimensionKind::CirclePointDistance { .. }
        | DimensionKind::CircleCircleDistance { .. } => format!("Distance {v}"),
    }
}

pub fn draw_floating_dialogs(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
    camera: &OrbitCamera,
) {
    draw_active_sketch_dialog(ctx, ui_state, rpc, camera);
    draw_plane_dialog(ctx, ui_state, rpc);
    draw_section_view_dialog(ctx, ui_state, camera);
}

fn format_snap(snap: &SnapKind) -> &'static str {
    match snap {
        SnapKind::Origin => "Origin",
        SnapKind::Endpoint(_) => "Endpoint",
        SnapKind::Center(_) => "Center",
        SnapKind::Midpoint(_) => "Midpoint",
        SnapKind::Quadrant(_) => "Quadrant",
        SnapKind::OnCurve(_) => "OnCurve",
        SnapKind::ExternalPoint(_) => "ExternalPoint",
        SnapKind::ExternalCurve(_) => "ExternalCurve",
        SnapKind::PlaneAxis => "PlaneAxis",
        SnapKind::HorizontalGuide => "HorizontalGuide",
        SnapKind::VerticalGuide => "VerticalGuide",
        SnapKind::Grid => "Grid",
        SnapKind::Tangent(_) | SnapKind::TangentPoint(_) => "Tangent",
    }
}

/// Line and arc ends that nothing continues from.
pub(crate) fn open_ends(sketch: &inventia_protocol::SketchData) -> usize {
    let mut uses = vec![0usize; sketch.points.len()];
    for c in sketch.curves.iter().filter(|c| !sketch.construction_curves.contains(&c.id())) {
        if let inventia_math::SketchCurve::Line { start_idx, end_idx, .. } | inventia_math::SketchCurve::Arc { start_idx, end_idx, .. }
            | inventia_math::SketchCurve::Spline { start_idx, end_idx, .. } = *c
        {
            for i in [start_idx, end_idx] {
                if let Some(u) = uses.get_mut(i) {
                    *u += 1;
                }
            }
        }
    }
    uses.iter().filter(|u| **u == 1).count()
}

/// Size of the shape the next click completes, and the cursor position.
fn drawn_size(session: &ActiveSketchSession) -> Option<(String, inventia_math::DVec2)> {
    use crate::sketch_session::SketchTool;
    let (uv, _) = session.cursor_uv?;
    let from = |i: Option<usize>| i.and_then(|i| session.sketch.points.get(i)).map(|p| uv - *p);
    let text = match session.tool {
        SketchTool::Rectangle => {
            let d = uv - session.rect_start_uv?;
            format!("{:.1} × {:.1} mm", d.x.abs(), d.y.abs())
        }
        SketchTool::Circle => format!("Ø {:.1} mm", 2.0 * from(session.circle_center_idx)?.length()),
        SketchTool::Line => {
            let d = from(session.chain_last_idx)?;
            format!("{:.1} mm, {:.0}°", d.length(), d.y.atan2(d.x).to_degrees())
        }
        _ => return None,
    };
    Some((text, uv))
}

#[derive(Clone, Default)]
struct ConstraintSelectionSync {
    last: Vec<usize>,
    count: usize,
}

/// Two-way sync of the constraint selection between the sketch session and `ui_state`
/// (panels push indices into `ui_state`, the viewport selects in the session). Indices are
/// dropped when out of range, and the whole selection is cleared when constraints were
/// deleted (indices shift), so deleted constraints are never re-selected.
fn sync_selected_constraints(ctx: &egui::Context, session_sel: &mut Vec<usize>, ui_sel: &mut Vec<usize>, count: usize) {
    let id = egui::Id::new("sketch_constraint_selection_sync");
    let prev: ConstraintSelectionSync = ctx.data(|d| d.get_temp(id)).unwrap_or_default();
    let merged = merge_constraint_selection(&prev.last, prev.count, session_sel, ui_sel, count);
    session_sel.clone_from(&merged);
    ui_sel.clone_from(&merged);
    ctx.data_mut(|d| d.insert_temp(id, ConstraintSelectionSync { last: merged, count }));
}

/// Pure merge rule behind [`sync_selected_constraints`]: `prev` is last frame's synced list.
pub(crate) fn merge_constraint_selection(prev: &[usize], prev_count: usize, session: &[usize], ui: &[usize], count: usize) -> Vec<usize> {
    if count < prev_count {
        return Vec::new();
    }
    let added_by_ui = ui.iter().filter(|i| !prev.contains(i));
    let removed_by_ui: Vec<usize> = prev.iter().filter(|i| !ui.contains(i)).copied().collect();
    let mut out: Vec<usize> = Vec::new();
    for &i in session.iter().filter(|i| !removed_by_ui.contains(i)).chain(added_by_ui) {
        if i < count && !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

fn draw_active_sketch_dialog(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
    camera: &OrbitCamera,
) {
    let mut dirty = false;
    let vars = ui_state.snapshot.variables.clone();
    if let Some(session) = &mut ui_state.active_sketch {
        session.ctrl_held = ui_state.ctrl_held;
        if session.set_shift_held(ui_state.shift_held) {
            ui_state.overlay_dirty = true;
        }
        session.show_all_constraints = ui_state.show_all_sketch_constraints;
        ui_state.sketch_hovered_constraint = session.hovered_constraint;
        sync_selected_constraints(ctx, &mut session.selected_constraints, &mut ui_state.sketch_selected_constraints, session.sketch.constraints.len());
        if let Some(tip) = session.hovered_constraint_tooltip()
            && !ctx.is_pointer_over_area()
        {
            egui::show_tooltip_at_pointer(ctx, egui::LayerId::background(), egui::Id::new("sketch_constraint_badge_tip"), |ui| {
                ui.label(tip);
            });
        }
        if session.drawing_tangent_arc() && !ctx.is_pointer_over_area() {
            egui::show_tooltip_at_pointer(ctx, egui::LayerId::background(), egui::Id::new("sketch_tangent_arc_badge"), |ui| {
                ui.label("Tangent arc");
            });
        }
        // Tangent inference badge beside the cursor while drawing.
        if session.tangent_hint.is_some() && !ctx.is_pointer_over_area() {
            egui::show_tooltip_at_pointer(ctx, egui::LayerId::background(), egui::Id::new("sketch_tangent_badge"), |ui| {
                ui.label("Tangent");
            });
        }
        draw_dimension_callouts(ctx, session, &vars, camera, &mut dirty);
    }
    if dirty {
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
    if ui_state.active_sketch.is_none() {
        return;
    }

    let mut commit_now = false;
    let mut extrude_now = false;
    let mut cancel_now = false;

    egui::Window::new("Active Sketch")
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let plane_label = ui_state.active_sketch.as_ref().map(|s| ui_state.plane_ref_label(&s.sketch.plane)).unwrap_or_default();
            if let Some(session) = &mut ui_state.active_sketch {
                ui.horizontal(|ui| {
                    ui.label(format!("Plane: {plane_label}"));
                    if ui.selectable_label(ui_state.sketch_changing_plane, "[Change Plane]").clicked() {
                        ui_state.sketch_changing_plane = !ui_state.sketch_changing_plane;
                    }
                });

                if matches!(session.sketch.plane, SketchPlaneRef::PlanarFace { .. }) {
                    let mut imprint = session.sketch.imprint_face();
                    if ui.checkbox(&mut imprint, "Imprint Face Geometry (Boundary & Holes)").changed() {
                        session.sketch.set_imprint_face(imprint);
                        session.external_refs = crate::sketch_refs::ProjectedSketchRefs::build_projected_sketch_refs(
                            &session.sketch,
                            &ui_state.snapshot,
                            ui_state.show_datums,
                        );
                        rpc.send(ClientRequest::UpsertSketch { sketch: session.sketch.clone() });
                        dirty = true;
                    }
                }

                if ui_state.sketch_changing_plane {
                    ui.colored_label(
                        Color32::from_rgb(241, 196, 15),
                        "[*] Click any Datum, Custom Plane, or Planar Face in 3D viewport",
                    );
                }

                if session.construction_mode {
                    ui.colored_label(
                        Color32::from_rgb(52, 152, 219),
                        "[*] Construction [Q]: ON - new geometry is dashed construction",
                    );
                }

                if let Some(tool) = session.pending_constraint {
                    ui.colored_label(
                        Color32::from_rgb(230, 126, 34),
                        format!("[...] Applying {tool:?} constraint: click geometry or Esc to cancel"),
                    );
                }

                if !ui_state.sketch_selected_constraints.is_empty() {
                    ui.horizontal(|ui| {
                        ui.label(format!("Selected Constraint(s): {}", ui_state.sketch_selected_constraints.len()));
                        if ui.button("Delete Selected Constraint").clicked() {
                            session.push_undo();
                            let mut sorted = ui_state.sketch_selected_constraints.clone();
                            sorted.sort_unstable();
                            sorted.dedup();
                            for &idx in sorted.iter().rev() {
                                if idx < session.sketch.constraints.len() {
                                    session.sketch.constraints.remove(idx);
                                }
                            }
                            session.selected_constraints.clear();
                            ui_state.sketch_selected_constraints.clear();
                            session.solve();
                            rpc.send(ClientRequest::UpsertSketch { sketch: session.sketch.clone() });
                            dirty = true;
                        }
                    });
                }

                match session.dim_stage {
                    DimStage::PickedLine { .. } => {
                        ui.colored_label(
                            Color32::from_rgb(46, 204, 113),
                            "Dim: Click empty space to place length, line for Angle/Distance, or point",
                        );
                    }
                    DimStage::PickedPoint(_) => {
                        ui.colored_label(
                            Color32::from_rgb(46, 204, 113),
                            "Dim: Click second point, line or circle, or Esc to cancel",
                        );
                    }
                    DimStage::PickedCircle { .. } => {
                        ui.colored_label(
                            Color32::from_rgb(46, 204, 113),
                            "Dim: Click empty space for diameter/radius, or click line/point for distance",
                        );
                    }
                    DimStage::Placing(_) => {
                        ui.colored_label(
                            Color32::from_rgb(46, 204, 113),
                            "Dim: Click to place the dimension (position sets horizontal/vertical/aligned), or Esc to cancel",
                        );
                    }
                    DimStage::Idle => {}
                }

                if session.unmet_mm > crate::sketch_session::UNMET_TOLERANCE_MM {
                    ui.colored_label(
                        Color32::from_rgb(231, 76, 60),
                        "Some dimensions or constraints contradict each other: the drawing does not match them. Undo (Ctrl+Z) or change one.",
                    );
                }

                let n_reg = session.sketch.regions.len();
                if n_reg > 0 {
                    ui.colored_label(
                        Color32::from_rgb(39, 174, 96),
                        format!("{n_reg} closed region(s): ready to extrude or revolve"),
                    );
                } else {
                    let ends = open_ends(&session.sketch);
                    if ends == 0 {
                        ui.weak("Draw a closed shape: a rectangle, a circle, or lines that end where they began.");
                    } else {
                        ui.colored_label(
                            Color32::from_rgb(241, 196, 15),
                            format!("Not closed yet: {ends} loose line end(s). Extrude needs an outline without gaps."),
                        );
                    }
                }

                match session.tool {
                    SketchTool::Line if session.drawing_tangent_arc() => {
                        ui.weak("Tangent arc. Go back to its start point for a line.");
                    }
                    SketchTool::Line if session.chain_last_idx.is_some() => {
                        ui.weak("Go back to the start point for a tangent arc.");
                    }
                    SketchTool::Spline if session.spline_pts.len() > 1 => {
                        ui.weak("Click the last point again (or Esc) to end it, the first one to close it. Shift: closes with a corner.");
                    }
                    SketchTool::TangentArc if session.chain_last_idx.is_none() => {
                        ui.weak("Click the end of a line or arc to start.");
                    }
                    _ => {}
                }
                if session.draws_free() {
                    ui.weak("Shift: no snaps or automatic constraints");
                }
                // Always there: a line that comes and goes would move the buttons under the pointer.
                ui.weak(format!("Snap: {}", session.active_snap.as_ref().map_or_else(|| "none".into(), |s| format_snap(s).to_string())));

                ui.horizontal(|ui| {
                    let mut grid_on = session.snap_grid_mm.is_some();
                    if ui.checkbox(&mut grid_on, "1mm Grid Snap").changed() {
                        session.snap_grid_mm = grid_on.then_some(1.0);
                        ui_state.sketch_grid_snap_mm = session.snap_grid_mm;
                    }
                    ui.checkbox(&mut session.snap_hv, "H/V Snap");
                    if ui.checkbox(&mut ui_state.show_all_sketch_constraints, "Show Constraints").changed() {
                        // The badges are part of the sketch overlay: rebuild it and draw a new
                        // frame now, not on the next pointer move.
                        session.show_all_constraints = ui_state.show_all_sketch_constraints;
                        ui_state.overlay_dirty = true;
                        ui.ctx().request_repaint();
                    }
                });

                if session.tool == SketchTool::Polygon {
                    ui.horizontal(|ui| {
                        ui.label("Sides:");
                        ui.add(egui::DragValue::new(&mut session.polygon_sides).speed(1.0).range(3..=64));
                        if ui.selectable_label(session.polygon_inscribed, "Inscribed").clicked() {
                            session.polygon_inscribed = true;
                        }
                        if ui.selectable_label(!session.polygon_inscribed, "Circumscribed").clicked() {
                            session.polygon_inscribed = false;
                        }
                    });
                }

                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Tools:");
                    if ui.selectable_label(session.tool == SketchTool::Offset, "[Offset]").clicked() {
                        session.set_tool(if session.tool == SketchTool::Offset { SketchTool::Select } else { SketchTool::Offset });
                    }
                    if ui.selectable_label(session.tool == SketchTool::LinearPattern, "[Lin Pat]").clicked() {
                        session.set_tool(if session.tool == SketchTool::LinearPattern { SketchTool::Select } else { SketchTool::LinearPattern });
                    }
                    if ui.selectable_label(session.tool == SketchTool::CircularPattern, "[Circ Pat]").clicked() {
                        session.set_tool(if session.tool == SketchTool::CircularPattern { SketchTool::Select } else { SketchTool::CircularPattern });
                    }
                });

                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Finish").clicked() { commit_now = true; }
                    if ui.small_button("Extrude...").on_hover_text("Finish the sketch and open an empty Extrude dialog: click a region to extrude it").clicked() {
                        extrude_now = true;
                    }
                    if ui.button("Cancel").clicked() { cancel_now = true; }
                });
            }
        });

    // Separate draggable windows for Offset, Linear Pattern, and Circular Pattern
    if let Some(session) = &mut ui_state.active_sketch {
        if session.tool == SketchTool::Offset {
            let mut is_open = true;
            egui::Window::new("Offset")
                .default_pos(egui::pos2(280.0, 100.0))
                .resizable(true)
                .min_size(crate::widgets::DIALOG_MIN_SIZE)
                .collapsible(false)
                .open(&mut is_open)
                .show_dialog(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Offset:");
                        ui.add(egui::DragValue::new(&mut session.offset_distance_mm).speed(0.5).range(0.1..=500.0).suffix(" mm"));
                    });
                    ui.checkbox(&mut session.offset_flipped, "Flip");
                    ui.checkbox(&mut session.offset_bidirectional, "Double (Bidirectional)");
                    ui_state.sketch_offset_distance_mm = session.offset_distance_mm;
                    ui_state.sketch_offset_flipped = session.offset_flipped;
                    ui.label(format!("Selected: {} curve(s)", session.selected_curves.len()));
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Apply Offset").clicked() {
                            match session.apply_offset_to_selection() {
                                Ok(c) => ui_state.status_banner = format!("Offset {c} curve(s) by {:.1} mm", session.offset_distance_mm),
                                Err(e) => ui_state.status_banner = format!("Offset: {e}"),
                            }
                            ui_state.geometry_dirty = true;
                            ui_state.overlay_dirty = true;
                        }
                        if ui.button("Cancel").clicked() {
                            session.selected_curves.clear();
                            session.set_tool(SketchTool::Select);
                        }
                    });
                });
            if !is_open {
                session.selected_curves.clear();
                session.set_tool(SketchTool::Select);
            }
        } else if session.tool == SketchTool::LinearPattern {
            let mut is_open = true;
            egui::Window::new("Linear Pattern")
                .default_pos(egui::pos2(280.0, 100.0))
                .resizable(true)
                .min_size(crate::widgets::DIALOG_MIN_SIZE)
                .collapsible(false)
                .open(&mut is_open)
                .show_dialog(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Count X:");
                        ui.add(egui::DragValue::new(&mut session.pattern_count_x).speed(1.0).range(1..=50));
                        ui.label("Spacing X:");
                        ui.add(egui::DragValue::new(&mut session.pattern_spacing_x_mm).speed(0.5).range(0.1..=1000.0).suffix(" mm"));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Count Y:");
                        ui.add(egui::DragValue::new(&mut session.pattern_count_y).speed(1.0).range(1..=50));
                        ui.label("Spacing Y:");
                        ui.add(egui::DragValue::new(&mut session.pattern_spacing_y_mm).speed(0.5).range(0.1..=1000.0).suffix(" mm"));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Angle:");
                        ui.add(egui::DragValue::new(&mut session.pattern_angle_deg).speed(1.0).range(-360.0..=360.0).suffix("°"));
                    });
                    ui.label(format!("Selected: {} curve(s)", session.selected_curves.len()));
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Apply Pattern").clicked() {
                            match session.apply_linear_pattern() {
                                Ok(c) => ui_state.status_banner = format!("Linear pattern created {c} curve(s)"),
                                Err(e) => ui_state.status_banner = format!("Pattern: {e}"),
                            }
                            ui_state.geometry_dirty = true;
                            ui_state.overlay_dirty = true;
                        }
                        if ui.button("Cancel").clicked() {
                            session.selected_curves.clear();
                            session.set_tool(SketchTool::Select);
                        }
                    });
                });
            if !is_open {
                session.selected_curves.clear();
                session.set_tool(SketchTool::Select);
            }
        } else if session.tool == SketchTool::CircularPattern {
            let mut is_open = true;
            egui::Window::new("Circular Pattern")
                .default_pos(egui::pos2(280.0, 100.0))
                .resizable(true)
                .min_size(crate::widgets::DIALOG_MIN_SIZE)
                .collapsible(false)
                .open(&mut is_open)
                .show_dialog(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Count:");
                        ui.add(egui::DragValue::new(&mut session.pattern_count_x).speed(1.0).range(2..=50));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Total Angle:");
                        ui.add(egui::DragValue::new(&mut session.pattern_angle_deg).speed(5.0).range(-360.0..=360.0).suffix("°"));
                    });
                    let center_str = if let Some(p) = session.pattern_center_pt {
                        format!("Center: pt #{p}")
                    } else {
                        "Center: (0,0) [Click vertex to pick]".to_string()
                    };
                    ui.label(center_str);
                    ui.label(format!("Selected: {} curve(s)", session.selected_curves.len()));
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Apply Pattern").clicked() {
                            match session.apply_circular_pattern() {
                                Ok(c) => ui_state.status_banner = format!("Circular pattern created {c} curve(s)"),
                                Err(e) => ui_state.status_banner = format!("Pattern: {e}"),
                            }
                            ui_state.geometry_dirty = true;
                            ui_state.overlay_dirty = true;
                        }
                        if ui.button("Cancel").clicked() {
                            session.selected_curves.clear();
                            session.set_tool(SketchTool::Select);
                        }
                    });
                });
            if !is_open {
                session.selected_curves.clear();
                session.set_tool(SketchTool::Select);
            }
        }

        if matches!(session.tool, SketchTool::Offset | SketchTool::LinearPattern | SketchTool::CircularPattern)
            && !session.selected_curves.is_empty()
            && let Some(pos) = ctx.input(|i| i.pointer.hover_pos())
        {
                egui::Area::new("tool_accept_cursor_badge".into())
                    .fixed_pos(pos + egui::vec2(16.0, 16.0))
                    .order(egui::Order::Tooltip)
                    .interactable(false)
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style())
                            .fill(egui::Color32::from_rgba_premultiplied(20, 24, 30, 230))
                            .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(46, 204, 113)))
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 16.0), egui::Sense::hover());
                                    let painter = ui.painter();
                                    painter.rect_stroke(rect, 3.0_f32, egui::Stroke::new(1.0_f32, egui::Color32::WHITE), egui::StrokeKind::Outside);
                                    let left_btn_rect = egui::Rect::from_min_max(
                                        rect.min,
                                        egui::pos2(rect.center().x, rect.min.y + rect.height() * 0.45),
                                    );
                                    painter.rect_filled(left_btn_rect, 2.0, egui::Color32::from_rgb(46, 204, 113));
                                    painter.line_segment(
                                        [egui::pos2(rect.min.x, rect.min.y + rect.height() * 0.45), egui::pos2(rect.max.x, rect.min.y + rect.height() * 0.45)],
                                        egui::Stroke::new(1.0_f32, egui::Color32::GRAY),
                                    );
                                    ui.label(
                                        egui::RichText::new("[LMB: Accept]")
                                            .color(egui::Color32::from_rgb(46, 204, 113))
                                            .strong()
                                            .size(11.0),
                                    );
                                });
                            });
                    });
        }
    }

    // One Finish: Extrude / Revolve start from the toolbar with a picked region.
    if commit_now {
        ui_state.commit_active_sketch(rpc);
    } else if extrude_now {
        ui_state.finish_sketch_and_open_extrude(rpc);
    } else if cancel_now {
        ui_state.cancel_active_sketch(rpc);
    }
}

fn set_dim_tol(session: &mut ActiveSketchSession, dim_id: u32, tol: Option<String>) {
    for c in &mut session.sketch.constraints {
        if let SketchConstraint::Dimension { id, tolerance, .. } = c
            && *id == dim_id {
                *tolerance = tol.clone();
            }
    }
}

fn set_dim_circle_anchor(session: &mut ActiveSketchSession, dim_id: u32, anchor_a: u8, anchor_b: u8) {
    for c in &mut session.sketch.constraints {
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
            }
    }
    inventia_math::solve_sketch_constraints(
        &mut session.sketch.points,
        &mut session.sketch.curves,
        &session.sketch.constraints,
        30,
    );
    session.refresh_loops();
}

fn draw_dimension_callouts(
    ctx: &egui::Context,
    session: &mut ActiveSketchSession,
    vars: &[inventia_math::StudioVariable],
    camera: &OrbitCamera,
    dirty: &mut bool,
) {
    let vp_size = Vec2::new(ctx.screen_rect().width(), ctx.screen_rect().height());
    let mat = camera.view_proj(vp_size);
    let frame = session.sketch.plane.frame();
    let to_screen = |uv: inventia_math::DVec2| -> Option<egui::Pos2> {
        let p4 = mat * frame.to_world(uv).as_vec3().extend(1.0);
        if p4.w <= 0.05 {
            return None;
        }
        let ndc = p4.truncate() / p4.w;
        (ndc.x.abs() <= 1.1 && ndc.y.abs() <= 1.1)
            .then(|| egui::pos2((ndc.x * 0.5 + 0.5) * vp_size.x, (1.0 - (ndc.y * 0.5 + 0.5)) * vp_size.y))
    };

    // Smart Dimension preview label: the kind and value the next click commits, at the cursor.
    if let Some(p) = session.dimension_preview()
        && let Some(pos) = to_screen(p.label_pos_uv)
    {
        let painter = crate::widgets::viewport_painter(ctx, Some(ctx.available_rect()), "sketch_dim_preview");
        let text = dimension_preview_text(p.kind, p.value_mm);
        let galley = painter.layout_no_wrap(text, egui::FontId::proportional(13.0), Color32::from_rgb(245, 200, 60));
        let rect = egui::Align2::CENTER_BOTTOM.anchor_size(pos - egui::vec2(0.0, 6.0), galley.size()).expand(3.0);
        painter.rect_filled(rect, 3.0, Color32::from_rgba_premultiplied(20, 24, 30, 220));
        painter.galley(rect.min + egui::vec2(3.0, 3.0), galley, Color32::WHITE);
    }

    // Size of the shape being drawn, at the cursor.
    if let Some((text, uv)) = drawn_size(session)
        && let Some(pos) = to_screen(uv)
    {
        let painter = crate::widgets::viewport_painter(ctx, Some(ctx.available_rect()), "sketch_drawn_size");
        let galley = painter.layout_no_wrap(text, egui::FontId::proportional(13.0), Color32::from_rgb(230, 235, 240));
        let rect = egui::Rect::from_min_size(pos + egui::vec2(16.0, 14.0), galley.size()).expand(3.0);
        painter.rect_filled(rect, 3.0, Color32::from_rgba_premultiplied(20, 24, 30, 220));
        painter.galley(rect.min + egui::vec2(3.0, 3.0), galley, Color32::WHITE);
    }

    // A dimension left for another one keeps what was typed.
    *dirty |= session.commit_typed_dimensions(vars, false);
    let view = ctx.available_rect();
    let mut select_constraint = None;
    let mut hover_constraint = None;
    let mut edit_dim = None;
    let mut toggle_driven = None;
    let mut delete_dim = None;
    let mut update_label_pos = None;
    let mut set_dim_tol_val = None;
    let mut set_dim_anchor_val = None;
    let mut finish_edit = false;
    // Labels take the pointer only in Select (no constraint tool) and Smart Dimension,
    // where a click opens the dimension for editing; otherwise clicks pass through
    // to the geometry under them.
    let pick_mode = session.constraint_pick_mode();
    let labels_interactable = matches!(
        pick_mode,
        crate::sketch_session::ConstraintPickMode::All | crate::sketch_session::ConstraintPickMode::DimensionLabels
    );
    let click_edits = pick_mode == crate::sketch_session::ConstraintPickMode::DimensionLabels;

    for (c_idx, c) in session.sketch.constraints.iter().enumerate() {
        if let SketchConstraint::Dimension { id, kind, value_mm, label_pos_uv, driven, tolerance, expression } = c.clone() {
            let num_str = match kind {
                DimensionKind::Diameter { .. } => format!("Ø{}", format_dim_value(value_mm)),
                DimensionKind::Radius { .. } => format!("R{}", format_dim_value(value_mm)),
                DimensionKind::Angle { .. } => format!("{}°", format_dim_value(value_mm)),
                _ => format_dim_value(value_mm),
            };
            let mut text = if expression.is_some() {
                format!("fx: {num_str}")
            } else {
                num_str
            };
            if let Some(ref tol) = tolerance
                && !tol.is_empty() {
                    text.push(' ');
                    text.push_str(tol);
                }
            if driven {
                text.push_str(" (ref)");
            }

            let p4 = mat * frame.to_world(label_pos_uv).as_vec3().extend(1.0);
            if p4.w > 0.05 {
                let ndc = p4.truncate() / p4.w;
                if ndc.x.abs() <= 1.1 && ndc.y.abs() <= 1.1 {
                    let sx = (ndc.x * 0.5 + 0.5) * vp_size.x;
                    let sy = (1.0 - (ndc.y * 0.5 + 0.5)) * vp_size.y;

                    let is_selected = session.selected_constraints.contains(&c_idx);
                    let is_hovered = session.hovered_constraint == Some(c_idx);
                    let is_editing = session.editing_dimension_id == Some(id);
                    // Never over the tree or the bars around the 3D view.
                    if !is_editing && !view.shrink(4.0).contains(egui::pos2(sx, sy)) {
                        continue;
                    }

                    let (border_color, stroke_w) = if is_selected {
                        (egui::Color32::from_rgb(243, 156, 18), 2.0_f32)
                    } else if is_hovered {
                        (egui::Color32::from_rgb(52, 152, 219), 1.5_f32)
                    } else if driven {
                        (egui::Color32::from_rgb(180, 185, 190), 1.0_f32)
                    } else {
                        (egui::Color32::from_rgb(41, 128, 185), 1.0_f32)
                    };

                    let area_id = if is_editing {
                        format!("dim_tag_edit_{id}")
                    } else {
                        format!("dim_tag_{id}")
                    };
                    let mut area = egui::Area::new(area_id.into())
                        .fixed_pos(if is_editing { egui::pos2(sx - 28.0, sy - 10.0) } else { egui::pos2(sx, sy) })
                        .pivot(if is_editing { egui::Align2::LEFT_TOP } else { egui::Align2::CENTER_CENTER })
                        .order(if is_editing { egui::Order::Foreground } else { egui::Order::Middle })
                        .constrain(false)
                        .interactable(is_editing || labels_interactable);
                    if is_editing {
                        area = area.default_width(260.0);
                    } else {
                        area = area.default_width(120.0);
                    }
                    let shown = area.show(ctx, |ui| {
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        if is_editing { ui.set_min_width(48.0); }
                        if is_editing {
                            let problem = session
                                .editing_dim_buffers
                                .get(&id)
                                .filter(|t| !t.trim().is_empty())
                                .and_then(|t| crate::sketch_session::check_dimension_text(t, vars).err());
                            let border_color = if problem.is_some() { crate::widgets::ERROR_RED } else { border_color };
                            egui::Frame::popup(ui.style())
                                .fill(egui::Color32::from_rgba_premultiplied(20, 24, 30, 230))
                                .stroke(egui::Stroke::new(stroke_w, border_color))
                                .show(ui, |ui| {
                                    ui.set_min_width(240.0);
                                    ui.horizontal(|ui| {
                                        let is_new = !session.editing_dim_buffers.contains_key(&id);
                                        let buf = session.editing_dim_buffers.entry(id).or_insert_with(|| {
                                            expression.clone().unwrap_or_else(|| format_dim_value(value_mm))
                                        });
                                        let field = egui::Id::new(("dim_edit", id));
                                        crate::widgets::select_on_focus(ui, field, buf);
                                        let edit_resp = ui.add(
                                            egui::TextEdit::singleline(buf)
                                                .id(field)
                                                .desired_width(110.0)
                                                .clip_text(false),
                                        );
                                        if is_new {
                                            edit_resp.request_focus();
                                        }

                                        let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        if enter_pressed {
                                            // A text that is no size keeps the field open, marked red.
                                            if problem.is_none() {
                                                finish_edit = true;
                                            } else {
                                                edit_resp.request_focus();
                                            }
                                        }

                                        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                                            session.editing_dim_buffers.remove(&id);
                                            finish_edit = true;
                                        }

                                        let current_tol = tolerance.as_deref().unwrap_or("Tolerance");
                                        egui::ComboBox::from_id_salt(format!("tol_{id}"))
                                            .selected_text(current_tol)
                                            .width(60.0)
                                            .show_ui(ui, |ui| {
                                                for tol in [
                                                    "None", "H7", "h7", "H6", "h6", "G7", "g6", "F7", "f7",
                                                    "JS7", "js6", "K7", "k6", "P7", "p6", "H8", "h8", "H11", "h11",
                                                    "±0.01", "±0.02", "±0.05", "±0.10", "±0.20", "±0.50"
                                                ] {
                                                    let is_sel = (tol == "None" && tolerance.is_none()) || tolerance.as_deref() == Some(tol);
                                                    if ui.selectable_label(is_sel, tol).clicked() {
                                                        let opt = if tol == "None" { None } else { Some(tol.to_string()) };
                                                        set_dim_tol_val = Some((id, opt));
                                                    }
                                                }
                                            });

                                        match kind {
                                            DimensionKind::CircleLineDistance { circle_anchor, .. }
                                            | DimensionKind::CirclePointDistance { circle_anchor, .. } => {
                                                for (a_val, a_lbl) in [(0u8, "Ctr"), (1u8, "Min"), (2u8, "Max")] {
                                                    if ui.selectable_label(circle_anchor == a_val, a_lbl).clicked() {
                                                        set_dim_anchor_val = Some((id, a_val, 0));
                                                    }
                                                }
                                            }
                                            DimensionKind::CircleCircleDistance { anchor_a, anchor_b, .. } => {
                                                ui.label("A:");
                                                for (a_val, a_lbl) in [(0u8, "Ctr"), (1u8, "Min"), (2u8, "Max")] {
                                                    if ui.selectable_label(anchor_a == a_val, a_lbl).clicked() {
                                                        set_dim_anchor_val = Some((id, a_val, anchor_b));
                                                    }
                                                }
                                                ui.label("B:");
                                                for (b_val, b_lbl) in [(0u8, "Ctr"), (1u8, "Min"), (2u8, "Max")] {
                                                    if ui.selectable_label(anchor_b == b_val, b_lbl).clicked() {
                                                        set_dim_anchor_val = Some((id, anchor_a, b_val));
                                                    }
                                                }
                                            }
                                            _ => {}
                                        }

                                        if ui.small_button("Delete").on_hover_text("Delete this dimension").clicked() {
                                            session.editing_dim_buffers.remove(&id);
                                            delete_dim = Some(id);
                                            finish_edit = true;
                                        }

                                    });
                                    if let Some(p) = &problem {
                                        ui.colored_label(crate::widgets::ERROR_RED, p);
                                    }
                                });
                        } else {
                            // Plain text over the gap the renderer leaves in the dimension line: no
                            // fill, no border (selection shows in the text colour).
                            egui::Frame::NONE
                                .inner_margin(egui::Margin::symmetric(2, 0))
                                .show(ui, |ui| {
                                    let text_color = if driven {
                                        egui::Color32::from_rgb(170, 175, 180)
                                    } else if is_selected {
                                        egui::Color32::from_rgb(243, 156, 18)
                                    } else if is_hovered {
                                        egui::Color32::from_rgb(100, 200, 255)
                                    } else {
                                        egui::Color32::WHITE
                                    };
                                    let lbl = egui::Label::new(
                                        egui::RichText::new(&text)
                                            .color(text_color)
                                            .font(egui::FontId::proportional(12.0))
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend);
                                    let resp = ui.add(lbl.sense(egui::Sense::click_and_drag()));
                                    if resp.dragged()
                                        && let Some(cursor_pos) = ctx.input(|i| i.pointer.interact_pos()) {
                                            let (ro, rd) = camera.screen_ray(Vec2::new(cursor_pos.x, cursor_pos.y), vp_size);
                                            if let Some((_, new_uv)) = frame.intersect_ray_uv(ro, rd) {
                                                update_label_pos = Some((id, new_uv));
                                            }
                                        }
                                    if resp.clicked() && click_edits {
                                        edit_dim = Some(id);
                                    } else if resp.clicked() {
                                        select_constraint = Some(c_idx);
                                    }
                                    if resp.double_clicked() {
                                        edit_dim = Some(id);
                                    }
                                    if resp.hovered() {
                                        hover_constraint = Some(c_idx);
                                    }
                                    resp.context_menu(|ui| {
                                        if ui.button(if driven { "Make Driving" } else { "Make Driven (Ref)" }).clicked() {
                                            toggle_driven = Some(id);
                                            ui.close_menu();
                                        }
                                        if ui.button("Delete Dimension").clicked() {
                                            delete_dim = Some(id);
                                            ui.close_menu();
                                        }
                                    });
                                });
                        }
                    });
                    // A click elsewhere is done with the field, like in any form.
                    if is_editing
                        && !ctx.memory(|m| m.any_popup_open())
                        && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !shown.response.rect.contains(p)))
                    {
                        finish_edit = true;
                    }
                }
            }
        }
    }

    if finish_edit {
        *dirty |= session.commit_typed_dimensions(vars, true);
    }
    if let Some((id, tol)) = set_dim_tol_val {
        set_dim_tol(session, id, tol);
        *dirty = true;
    }
    if let Some((id, a, b)) = set_dim_anchor_val {
        set_dim_circle_anchor(session, id, a, b);
        *dirty = true;
    }

    if let Some((id, new_uv)) = update_label_pos {
        for c in &mut session.sketch.constraints {
            if let SketchConstraint::Dimension { id: did, label_pos_uv, .. } = c
                && *did == id {
                    *label_pos_uv = new_uv;
                    *dirty = true;
                }
        }
    }
    if let Some(c_idx) = select_constraint {
        session.selected_constraints.clear();
        session.selected_constraints.push(c_idx);
        *dirty = true;
    }
    if let Some(c_idx) = hover_constraint {
        session.hovered_constraint = Some(c_idx);
    }
    if let Some(id) = edit_dim {
        session.editing_dimension_id = Some(id);
        *dirty = true;
    }
    if finish_edit {
        session.editing_dimension_id = None;
        *dirty = true;
    }
    if let Some(id) = toggle_driven {
        session.toggle_dimension_driven(id);
        *dirty = true;
    }
    if let Some(id) = delete_dim {
        session.editing_dim_buffers.remove(&id);
        session.delete_dimension_by_id(id);
        *dirty = true;
    }
}

fn draw_plane_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.plane_dialog.take() else { return; };
    let mut keep_open = true;

    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit Plane" } else { "New Construction Plane" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut changed = false;

            ui.horizontal(|ui| {
                for (idx, label) in [
                    (0, "Offset"),
                    (1, "Plane & Point"),
                    (2, "3 Points"),
                    (3, "Line & Angle"),
                ] {
                    if ui.selectable_label(dlg.mode_index == idx, label).clicked() {
                        dlg.mode_index = idx;
                        changed = true;
                    }
                }
            });
            ui.separator();

            match dlg.mode_index {
                0 => {
                    ui.horizontal(|ui| {
                        ui.label(format!("Base Plane: {}", ui_state.plane_ref_label(&dlg.base)));
                        let pick_label = if ui_state.plane_picking_base {
                            "[Click a Plane or Face in Viewport...]"
                        } else {
                            "[Select Base Plane / Face in Viewport]"
                        };
                        if ui.button(pick_label).clicked() {
                            ui_state.plane_picking_base = !ui_state.plane_picking_base;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Offset (mm):");
                        let mut text = dlg.offset_expr.clone();
                        if ui.text_edit_singleline(&mut text).changed() {
                            dlg.offset_expr = text.clone();
                            let var_pairs: Vec<(String, f64)> = ui_state.snapshot.variables.iter().map(|v| (v.name.clone(), v.value_mm)).collect();
                            if let Ok(v) = inventia_math::eval_cad_expression(&text, &var_pairs, false) {
                                dlg.offset_mm = v;
                                changed = true;
                            }
                        }
                    });
                    if ui.add(egui::Slider::new(&mut dlg.offset_mm, -200.0..=200.0).text("mm")).changed() {
                        dlg.offset_expr = format_dim_value(dlg.offset_mm);
                        changed = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label("Tilt U (°):");
                        if ui.add(egui::DragValue::new(&mut dlg.tilt_u_deg).speed(0.5).range(-90.0..=90.0)).changed() {
                            changed = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Tilt V (°):");
                        if ui.add(egui::DragValue::new(&mut dlg.tilt_v_deg).speed(0.5).range(-90.0..=90.0)).changed() {
                            changed = true;
                        }
                    });
                }
                1 => {
                    ui.horizontal(|ui| {
                        ui.label(format!("Base Plane: {}", ui_state.plane_ref_label(&dlg.base)));
                        let pick_label = if ui_state.plane_picking_base {
                            "[Click a Plane or Face in Viewport...]"
                        } else {
                            "[Select Base Plane / Face in Viewport]"
                        };
                        if ui.button(pick_label).clicked() {
                            ui_state.plane_picking_base = !ui_state.plane_picking_base;
                        }
                    });
                    let pt_str = if let Some(pt) = dlg.picked_points_mm.first() {
                        format!("[{:.2}, {:.2}, {:.2}] mm", pt[0], pt[1], pt[2])
                    } else {
                        "Click a 3D vertex/point in viewport".to_string()
                    };
                    ui.label(format!("Point: {pt_str}"));
                    if ui.button("Clear Point").clicked() {
                        dlg.picked_points_mm.clear();
                        changed = true;
                    }
                }
                2 => {
                    ui.label("Click 3 vertices/points in 3D viewport:");
                    for (i, p) in dlg.picked_points_mm.iter().enumerate() {
                        ui.label(format!("Pt #{}: [{:.2}, {:.2}, {:.2}] mm", i + 1, p[0], p[1], p[2]));
                    }
                    if dlg.picked_points_mm.len() < 3 {
                        ui.weak(format!("({}/3 points picked)", dlg.picked_points_mm.len()));
                    }
                    if ui.button("Clear Points").clicked() {
                        dlg.picked_points_mm.clear();
                        changed = true;
                    }
                }
                3 => {
                    ui.horizontal(|ui| {
                        ui.label(format!("Base Plane: {}", ui_state.plane_ref_label(&dlg.base)));
                        let pick_label = if ui_state.plane_picking_base {
                            "[Click a Plane or Face in Viewport...]"
                        } else {
                            "[Select Base Plane / Face in Viewport]"
                        };
                        if ui.button(pick_label).clicked() {
                            ui_state.plane_picking_base = !ui_state.plane_picking_base;
                        }
                    });
                    if let Some((p0, p1)) = dlg.picked_line_mm {
                        ui.label(format!("Edge: [{:.1}, {:.1}, {:.1}] -> [{:.1}, {:.1}, {:.1}]", p0[0], p0[1], p0[2], p1[0], p1[1], p1[2]));
                    } else {
                        ui.weak("Click a 3D edge in the viewport");
                    }
                    ui.horizontal(|ui| {
                        ui.label("Angle (°):");
                        if ui.add(egui::DragValue::new(&mut dlg.angle_deg).speed(1.0).range(-180.0..=180.0)).changed() {
                            changed = true;
                        }
                    });
                    if ui.add(egui::Slider::new(&mut dlg.angle_deg, -180.0..=180.0).text("°")).changed() {
                        changed = true;
                    }
                }
                _ => {}
            }

            if ui_state.plane_picking_base {
                ui.colored_label(
                    Color32::from_rgb(241, 196, 15),
                    "[*] Click any Datum, Custom Plane, or Planar Face in 3D viewport",
                );
            }

            let mode = match dlg.mode_index {
                1 => {
                    let point_mm = dlg.picked_points_mm.first().copied().unwrap_or([0.0, 0.0, 0.0]);
                    PlaneCreationMode::PlaneAndPoint { point_mm }
                }
                2 => {
                    let mut pts_mm = [[0.0, 0.0, 0.0]; 3];
                    for (i, p) in dlg.picked_points_mm.iter().take(3).enumerate() {
                        pts_mm[i] = *p;
                    }
                    PlaneCreationMode::ThreePoints { pts_mm }
                }
                3 => {
                    let (line_p0_mm, line_p1_mm) = dlg.picked_line_mm.unwrap_or(([0.0, 0.0, 0.0], [1.0, 0.0, 0.0]));
                    PlaneCreationMode::LineAndAngle { line_p0_mm, line_p1_mm, angle_deg: dlg.angle_deg }
                }
                _ => PlaneCreationMode::OffsetFromPlane,
            };

            let mut preview_plane = PlaneData {
                id: dlg.editing_feature_id.unwrap_or(0),
                name: dlg.name.clone(),
                mode: mode.clone(),
                base: dlg.base.clone(),
                offset_mm: dlg.offset_mm,
                offset_expr: Some(dlg.offset_expr.clone()),
                tilt_u_deg: dlg.tilt_u_deg,
                tilt_v_deg: dlg.tilt_v_deg,
                frame: PlaneFrame3::default(),
                visible: true,
                // Editing keeps the plane's displayed card size.
                display_size_mm: dlg.editing_feature_id.and_then(|id| {
                    ui_state.snapshot.features.iter().find_map(|f| match f {
                        FeatureNode::Plane(p) if p.id == id => p.display_size_mm,
                        _ => None,
                    })
                }),
            };
            preview_plane.recompute_frame();

            if changed {
                rpc.set_preview(Some(FeatureNode::Plane(preview_plane.clone())));
                ui_state.geometry_dirty = true;
                ui_state.overlay_dirty = true;
            }

            ui.separator();
            ui.horizontal(|ui| {
                let can_commit = match dlg.mode_index {
                    1 => !dlg.picked_points_mm.is_empty(),
                    2 => dlg.picked_points_mm.len() >= 3,
                    3 => dlg.picked_line_mm.is_some(),
                    _ => true,
                };

                let label = if dlg.editing_feature_id.is_some() { "Done" } else { "[+] Create Plane" };
                if ui.add_enabled(can_commit, egui::Button::new(label)).clicked() {
                    let id = dlg.editing_feature_id.unwrap_or_else(|| ui_state.next_feature_id());
                    preview_plane.id = id;
                    rpc.send(ClientRequest::UpsertPlane { plane: preview_plane });
                    rpc.set_preview(None);
                    ui_state.plane_picking_base = false;
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    ui_state.plane_picking_base = false;
                    keep_open = false;
                }
            });
        });

    if keep_open {
        ui_state.plane_dialog = Some(dlg);
    } else {
        ui_state.plane_picking_base = false;
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

fn draw_section_view_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, camera: &OrbitCamera) {
    if !ui_state.section_dialog_open {
        return;
    }
    let mut keep_open = true;

    egui::Window::new("Section View")
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut changed = false;
            if ui.checkbox(&mut ui_state.section_view.enabled, "Show the cut").changed() {
                changed = true;
            }

            ui.separator();
            ui.label(format!("Cut along: {}", ui_state.section_ref_label));
            ui.weak("Drag the arrow in the 3D view to move the cut, or click a flat or round face to cut along it. The part itself does not change.");

            let has_sel = !ui_state.selected_faces.is_empty() || ui_state.selected_plane_id.is_some();
            if ui.add_enabled(has_sel, egui::Button::new("Use Selected Face / Cylinder")).on_hover_text("Align section plane to currently selected face, plane, or cylinder").clicked() {
                crate::viewport_input::apply_selection_to_section_view(ui_state, camera);
                changed = true;
            }

            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Plane:");
                for (kind, normal) in [
                    (inventia_protocol::DatumKind::Top, Vec3::Z),
                    (inventia_protocol::DatumKind::Front, Vec3::Y),
                    (inventia_protocol::DatumKind::Right, Vec3::X),
                ] {
                    let lbl = ui_state.datum_name(kind);
                    let is_sel = (ui_state.section_view.normal - normal).length_squared() < 1e-4;
                    if ui.selectable_label(is_sel, &lbl).clicked() {
                        ui_state.section_view.normal = normal;
                        ui_state.section_ref_label = lbl;
                        changed = true;
                    }
                }
            });

            ui.horizontal(|ui| {
                if ui.small_button("Other side").clicked() {
                    ui_state.section_view.normal = -ui_state.section_view.normal;
                    changed = true;
                }
            });

            ui.horizontal(|ui| {
                ui.label("Position (mm):");
                if ui.add(egui::DragValue::new(&mut ui_state.section_view.offset_mm).speed(0.5).range(-500.0..=500.0)).changed() {
                    changed = true;
                }
            });
            if ui.add(egui::Slider::new(&mut ui_state.section_view.offset_mm, -200.0..=200.0).text("mm")).changed() {
                changed = true;
            }

            if changed {
                ui_state.geometry_dirty = true;
                ui_state.overlay_dirty = true;
            }

            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Close").on_hover_text("Shows the whole model again").clicked() {
                    keep_open = false;
                    ui_state.section_view.enabled = false;
                    ui_state.geometry_dirty = true;
                    ui_state.overlay_dirty = true;
                }
                if ui.button("Keep the cut").on_hover_text("Closes this window only; \"Section\" in the toolbar takes the cut away").clicked() {
                    keep_open = false;
                }
            });
        });

    ui_state.section_dialog_open = keep_open;
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;
    use inventia_math::{DVec2, DatumPlane};

    /// A sketch with one 20 mm line and its length dimension, currently being edited.
    fn session_editing_a_dimension() -> (ActiveSketchSession, u32) {
        let mut s = ActiveSketchSession::new(inventia_protocol::SketchData::new(1, "T".into(), SketchPlaneRef::Datum(DatumPlane::Top)));
        s.set_tool(SketchTool::Line);
        s.update_cursor(DVec2::ZERO, 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(20.0, 0.0), 1.0);
        s.on_left_click(1.0);
        s.set_tool(SketchTool::SmartDimension);
        s.update_cursor(DVec2::new(10.0, 0.0), 2.0);
        s.on_left_click(2.0);
        s.update_cursor(DVec2::new(10.0, 5.0), 2.0);
        s.on_left_click(2.0);
        let id = s
            .sketch
            .constraints
            .iter()
            .find_map(|c| match c {
                SketchConstraint::Dimension { id, .. } => Some(*id),
                _ => None,
            })
            .expect("dimension created");
        s.editing_dimension_id = Some(id);
        (s, id)
    }

    fn dim_value(s: &ActiveSketchSession, dim: u32) -> f64 {
        s.sketch
            .constraints
            .iter()
            .find_map(|c| match c {
                SketchConstraint::Dimension { id, value_mm, .. } if *id == dim => Some(*value_mm),
                _ => None,
            })
            .unwrap()
    }

    #[test]
    fn dimension_edit_popup_has_no_apply_button_and_enter_commits() {
        let (mut session, id) = session_editing_a_dimension();
        let cam = OrbitCamera::default();
        let mut h = UiHarness::new();
        let mut dirty = false;
        let mut draw = |ctx: &egui::Context| draw_dimension_callouts(ctx, &mut session, &[], &cam, &mut dirty);
        h.settle(&mut draw);
        assert!(h.has_text("Tolerance"), "the edit popup is drawn");
        assert!(!h.has_text("[V]"), "the [V] apply button is gone");
        session.editing_dim_buffers.insert(id, "30".into());
        let mut draw = |ctx: &egui::Context| draw_dimension_callouts(ctx, &mut session, &[], &cam, &mut dirty);
        h.press_key(egui::Key::Enter, &mut draw);
        assert_eq!(session.editing_dimension_id, None, "Enter closes the popup");
        assert!((dim_value(&session, id) - 30.0).abs() < 1e-6, "Enter commits the typed value");
    }

    /// An emptied field keeps the size, a text that is no size keeps the field open, and a typed
    /// size survives a click elsewhere and the end of the sketch.
    #[test]
    fn a_typed_dimension_is_neither_lost_nor_zero() {
        let cam = OrbitCamera::default();
        let (mut session, id) = session_editing_a_dimension();
        let before = dim_value(&session, id);
        let mut h = UiHarness::new();
        let mut dirty = false;
        let mut run = |session: &mut ActiveSketchSession, h: &mut UiHarness, text: &str, act: &dyn Fn(&mut UiHarness, &mut dyn FnMut(&egui::Context))| {
            session.editing_dimension_id = Some(id);
            {
                let mut draw = |ctx: &egui::Context| draw_dimension_callouts(ctx, session, &[], &cam, &mut dirty);
                h.settle(&mut draw);
            }
            session.editing_dim_buffers.insert(id, text.into());
            let mut draw = |ctx: &egui::Context| draw_dimension_callouts(ctx, session, &[], &cam, &mut dirty);
            act(h, &mut draw);
        };
        let enter: &dyn Fn(&mut UiHarness, &mut dyn FnMut(&egui::Context)) = &|h, d| h.press_key(egui::Key::Enter, d);
        run(&mut session, &mut h, "", enter);
        assert_eq!((session.editing_dimension_id, dim_value(&session, id)), (None, before), "empty = unchanged");
        run(&mut session, &mut h, "abc", enter);
        assert_eq!((session.editing_dimension_id, dim_value(&session, id)), (Some(id), before), "stays open");
        run(&mut session, &mut h, "42", &|h, d| h.click_at(egui::pos2(5.0, 5.0), d));
        assert_eq!(session.editing_dimension_id, None, "a click elsewhere closes the field");
        assert!((dim_value(&session, id) - 42.0).abs() < 1e-6, "and keeps what was typed");
        session.editing_dimension_id = Some(id);
        session.editing_dim_buffers.insert(id, "17".into());
        assert!(session.commit_typed_dimensions(&[], true));
        assert!((dim_value(&session, id) - 17.0).abs() < 1e-6, "finishing the sketch keeps it too");
    }

    #[test]
    fn unchecking_grid_snap_disables_it_for_later_sketches() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        assert_eq!(ui.active_sketch.as_ref().unwrap().snap_grid_mm, Some(1.0));
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        h.click_text("1mm Grid Snap", |ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        assert_eq!(ui.active_sketch.as_ref().unwrap().snap_grid_mm, None);
        assert_eq!(ui.sketch_grid_snap_mm, None);
        ui.commit_active_sketch(&rpc);
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        assert_eq!(ui.active_sketch.as_ref().unwrap().snap_grid_mm, None, "the next sketch starts with the grid off");
    }

    #[test]
    fn smart_dimension_preview_label_shows_kind_and_value() {
        let mut s = ActiveSketchSession::new(inventia_protocol::SketchData::new(1, "T".into(), SketchPlaneRef::Datum(DatumPlane::Top)));
        s.sketch.points = vec![DVec2::ZERO];
        s.sketch.curves = vec![inventia_math::SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 5.0 }];
        s.set_tool(SketchTool::SmartDimension);
        s.update_cursor(DVec2::new(5.0, 0.0), 1.0);
        s.on_left_click(1.0);
        s.update_cursor(DVec2::new(0.0, 5.0), 1.0);
        s.on_left_click(1.0);
        assert!(matches!(s.dim_stage, DimStage::Placing(_)), "second click on the circle waits for placement");
        s.update_cursor(DVec2::new(12.0, 8.0), 1.0);
        let cam = OrbitCamera::default();
        let mut h = UiHarness::new();
        let mut dirty = false;
        h.settle(|ctx| draw_dimension_callouts(ctx, &mut s, &[], &cam, &mut dirty));
        assert!(h.has_text("Diameter Ø10"), "preview label names the kind and value");
    }

    #[test]
    fn show_constraints_toggle_refreshes_the_overlay_in_the_same_frame() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        ui.overlay_dirty = false;
        let pos = h.find("Show Constraints").expect("checkbox drawn").center();
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        h.frame(vec![egui::Event::PointerMoved(pos)], |ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        h.frame(vec![button(true)], |ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        assert!(!ui.show_all_sketch_constraints);
        // The release frame toggles the box; no pointer motion follows.
        h.frame(vec![button(false)], |ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        assert!(ui.show_all_sketch_constraints, "the click toggles Show Constraints");
        assert!(ui.overlay_dirty, "the overlay is rebuilt for the next frame");
        assert!(ui.active_sketch.as_ref().unwrap().show_all_constraints, "badge picking follows at once");
    }

    /// One "Finish" button; finishing leaves no feature preview behind.
    #[test]
    fn sketch_dialog_has_one_finish_button_and_finishing_clears_the_preview() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        // A stale preview (e.g. from an earlier Finish & Extrude) must not survive Finish.
        ui.snapshot.preview_mesh = Some(Default::default());
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        assert!(!h.has_text("Finish & Extrude") && !h.has_text("Finish & Revolve"), "combined finish buttons are gone");
        assert!(h.find_exact("Finish").is_some(), "a single Finish button");
        rpc.take_queued();
        h.click_exact_text("Finish", |ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        assert!(ui.active_sketch.is_none(), "Finish exits the sketch");
        let (sent, preview) = rpc.take_queued();
        assert!(sent.iter().any(|r| matches!(r, ClientRequest::UpsertSketch { .. })), "the sketch is committed");
        assert!(matches!(preview, Some(None)), "the node preview is cleared");
        assert!(ui.snapshot.preview_mesh.is_none(), "no preview mesh in the viewport");
        assert!(!ui.has_active_feature_preview_dialog(), "no feature dialog was opened");
    }

    /// "Extrude..." next to Finish finishes the sketch and opens an empty New
    /// Extrude dialog for it, with nothing previewed until a region is clicked.
    #[test]
    fn extrude_button_finishes_the_sketch_and_opens_an_empty_extrude_dialog() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.start_sketch_on_plane(SketchPlaneRef::Datum(DatumPlane::Front), &mut cam);
        let sketch_id = ui.active_sketch.as_ref().unwrap().sketch.id;
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        assert!(h.find_exact("Finish").is_some() && h.find_exact("Extrude...").is_some());
        rpc.take_queued();
        h.click_exact_text("Extrude...", |ctx| draw_active_sketch_dialog(ctx, &mut ui, &rpc, &cam));
        assert!(ui.active_sketch.is_none(), "the sketch is finished");
        let (sent, preview) = rpc.take_queued();
        assert!(sent.iter().any(|r| matches!(r, ClientRequest::UpsertSketch { sketch } if sketch.id == sketch_id)), "the sketch is committed");
        assert!(matches!(preview, Some(None)), "nothing is previewed: {preview:?}");
        let dlg = ui.extrude_dialog.as_ref().expect("the Extrude dialog is open");
        assert_eq!(dlg.sketch_id, sketch_id);
        assert!(dlg.selected_regions.is_empty() && dlg.selected_faces.is_empty(), "no region is pre-selected");
        assert!(dlg.editing_feature_id.is_none());
    }

    /// The popup opens with the value selected: typing replaces it, and the edge follows.
    #[test]
    fn typing_in_the_dimension_popup_replaces_the_value() {
        let (mut session, id) = session_editing_a_dimension();
        let cam = OrbitCamera::default();
        let mut h = UiHarness::new();
        let mut dirty = false;
        for wanted in ["4440", "40"] {
            session.editing_dimension_id = Some(id);
            let mut draw = |ctx: &egui::Context| draw_dimension_callouts(ctx, &mut session, &[], &cam, &mut dirty);
            h.settle(&mut draw);
            h.frame(vec![egui::Event::Text(wanted.into())], &mut draw);
            h.press_key(egui::Key::Enter, &mut draw);
            assert_eq!(dim_value(&session, id), wanted.parse::<f64>().unwrap());
            assert!(session.unmet_mm < crate::sketch_session::UNMET_TOLERANCE_MM, "{wanted}: off by {}", session.unmet_mm);
        }
    }
}
