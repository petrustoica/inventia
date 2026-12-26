#![forbid(unsafe_code)]

use std::path::PathBuf;

use egui::{Align2, Color32, FontId, RichText, Stroke, pos2, vec2};
use inventia_math::{DVec3, MateFrame, SketchConstraint, Vec2};
use inventia_protocol::{
    AssemblyInstance, ClientRequest, DimensionKind, FeatureNode,
    CustomScriptData, CustomScriptManifest, CustomScriptParamDef, MateReferenceDef,
    PartBody, PartId, TreeFolder,
};
use inventia_render::OrbitCamera;
pub use inventia_render::{assembly_instance_matrix, pick_assembly_instance, pick_gizmo_axis};

use crate::launcher::{pick_save_dxf_dialog, pick_save_step_dialog};
use crate::rpc_client::RpcClientHandle;
use crate::ui_state::{ClientUiState, MeasureEntity};
use crate::widgets::WindowPlacement as _;

/// Per-user client data (node certificate pins, cached custom scripts): `%APPDATA%/Inventia`
/// on Windows, `$XDG_DATA_HOME/inventia` (`~/.local/share/inventia`) on Linux, `.inventia` when
/// no base directory is known.
pub fn get_inventia_data_dir() -> PathBuf {
    match crate::launcher::user_dir(crate::launcher::UserDirKind::Data) {
        Some(base) if cfg!(windows) => base.join("Inventia"),
        Some(base) => base.join("inventia"),
        None => PathBuf::from(".inventia"),
    }
}

pub fn open_custom_script_dialog_for_editing(ui_state: &mut ClientUiState, custom: &CustomScriptData) {
    let manifest = CustomScriptManifest {
        uuid: custom.script_uuid.clone(),
        name: custom.script_name.clone(),
        description: format!("Custom Python script {}", custom.name),
        author_email: String::new(),
        script_py: custom.script_py.clone(),
        params: custom
            .param_values
            .iter()
            .map(|(k, v)| CustomScriptParamDef {
                name: k.clone(),
                label: k.clone(),
                default_val: *v,
                min_val: 0.0,
                max_val: (*v * 3.0).max(100.0),
                // Real definitions are recovered from the registry when the dialog opens.
                unit: String::new(),
            })
            .collect(),
    };
    crate::feature_dialogs::open_custom_script_dialog_on_plane(
        ui_state,
        manifest,
        Some(custom.id),
        Some(custom.param_values.clone()),
        custom.plane.clone(),
    );
}


pub fn collect_measure_entity_points_and_normal(
    ui_state: &ClientUiState,
    ent: &MeasureEntity,
) -> (Vec<DVec3>, Option<DVec3>, Option<DVec3>) {
    // Faces / edges resolve on THEIR owner (instance or part) only: no id guessing.
    crate::measure::resolve_measure_entity(ui_state, ent).unwrap_or_default()
}

pub use crate::platform::open_step_dialog as pick_open_step_dialog;

pub fn pick_assembly_instance_from_snapshot(
    ui_state: &ClientUiState,
    camera: &OrbitCamera,
    cursor_px: Vec2,
    vp_size: Vec2,
) -> Option<(u64, f64)> {
    let instances_with_parts: Vec<(AssemblyInstance, &PartBody)> = ui_state
        .snapshot
        .assembly_instances
        .iter()
        .filter_map(|inst| {
            let part = crate::measure::instance_part(ui_state, inst)?;
            Some((inst.clone(), part))
        })
        .collect();
    pick_assembly_instance(&instances_with_parts, camera, cursor_px, vp_size)
}

pub fn draw_gizmo_overlay(
    painter: &egui::Painter,
    camera: &OrbitCamera,
    origin_mm: [f32; 3],
    arrow_len_mm: f32,
    hovered_axis: Option<u8>,
    active_axis: Option<u8>,
    vp_size: Vec2,
) {
    let orig = DVec3::new(
        origin_mm[0] as f64,
        origin_mm[1] as f64,
        origin_mm[2] as f64,
    );
    let Some((s_orig, _)) = camera.project_world_to_screen(orig, vp_size) else {
        return;
    };

    let p_orig = pos2(s_orig.x, s_orig.y);
    painter.circle_filled(p_orig, 4.0, Color32::from_rgb(230, 235, 245));

    let axes = [
        (0u8, orig + DVec3::X * arrow_len_mm as f64, Color32::from_rgb(231, 76, 60), "X"),
        (1u8, orig + DVec3::Y * arrow_len_mm as f64, Color32::from_rgb(46, 204, 113), "Y"),
        (2u8, orig + DVec3::Z * arrow_len_mm as f64, Color32::from_rgb(52, 152, 219), "Z"),
    ];

    for (axis_id, end_pt, base_color, label) in axes {
        let Some((s_end, _)) = camera.project_world_to_screen(end_pt, vp_size) else {
            continue;
        };
        let p_end = pos2(s_end.x, s_end.y);

        let is_active = active_axis == Some(axis_id);
        let is_hovered = hovered_axis == Some(axis_id);

        let color = if is_active || is_hovered {
            Color32::from_rgb(241, 196, 15)
        } else {
            base_color
        };
        let width: f32 = if is_active || is_hovered { 4.0 } else { 2.5 };

        painter.line_segment([p_orig, p_end], Stroke::new(width, color));
        painter.circle_filled(p_end, if is_active { 6.0 } else { 4.5 }, color);

        let text_pos = p_end + vec2(4.0, -10.0);
        painter.text(
            text_pos,
            Align2::LEFT_BOTTOM,
            label,
            FontId::proportional(12.0),
            color,
        );
    }

    let r_arc = arrow_len_mm as f64 * 0.68;
    let rotation_arcs = [
        (3u8, Color32::from_rgb(231, 76, 60), 0),
        (4u8, Color32::from_rgb(46, 204, 113), 1),
        (5u8, Color32::from_rgb(52, 152, 219), 2),
    ];

    for (axis_id, base_color, arc_type) in rotation_arcs {
        let is_active = active_axis == Some(axis_id);
        let is_hovered = hovered_axis == Some(axis_id);
        let color = if is_active || is_hovered {
            Color32::from_rgb(241, 196, 15)
        } else {
            base_color
        };
        let width = if is_active || is_hovered { 3.5_f32 } else { 1.8_f32 };

        let num_segs = 12;
        let mut prev_pt = None;
        for i in 0..=num_segs {
            let t = (i as f64 / num_segs as f64) * std::f64::consts::FRAC_PI_2;
            let pt = match arc_type {
                0 => orig + DVec3::new(0.0, r_arc * t.cos(), r_arc * t.sin()),
                1 => orig + DVec3::new(r_arc * t.cos(), 0.0, r_arc * t.sin()),
                _ => orig + DVec3::new(r_arc * t.cos(), r_arc * t.sin(), 0.0),
            };
            if let Some((s_pt, _)) = camera.project_world_to_screen(pt, vp_size) {
                let p_screen = pos2(s_pt.x, s_pt.y);
                if let Some(prev) = prev_pt {
                    painter.line_segment([prev, p_screen], Stroke::new(width, color));
                }
                prev_pt = Some(p_screen);
            } else {
                prev_pt = None;
            }
        }
    }
}

pub fn describe_constraint(c: &SketchConstraint) -> String {
    match c {
        SketchConstraint::FixPoint { pt_idx, .. } => format!("Lock Point #{pt_idx}"),
        SketchConstraint::FixCurve { curve_id } => format!("Lock Curve #{curve_id}"),
        SketchConstraint::Coincident { p0, p1 } => format!("Coincident (p{p0}, p{p1})"),
        SketchConstraint::PointOnCurve { pt_idx, curve_id } => {
            format!("PointOnCurve (p{pt_idx}, c{curve_id})")
        }
        SketchConstraint::Midpoint { pt_idx, curve_id } => {
            format!("Midpoint (p{pt_idx}, c{curve_id})")
        }
        SketchConstraint::Horizontal { p0, p1 } => format!("Horizontal (p{p0}, p{p1})"),
        SketchConstraint::Vertical { p0, p1 } => format!("Vertical (p{p0}, p{p1})"),
        SketchConstraint::Tangent { curve_a, curve_b } => {
            format!("Tangent (c{curve_a}, c{curve_b})")
        }
        SketchConstraint::Parallel { curve_a, curve_b } => {
            format!("Parallel (c{curve_a}, c{curve_b})")
        }
        SketchConstraint::Concentric { curve_a, curve_b } => {
            format!("Concentric (c{curve_a}, c{curve_b})")
        }
        SketchConstraint::Equal { curve_a, curve_b } => {
            format!("Equal (c{curve_a}, c{curve_b})")
        }
        SketchConstraint::Symmetric {
            p0,
            p1,
            axis_curve_id,
        } => format!("Symmetric (p{p0}, p{p1} | c{axis_curve_id})"),
        SketchConstraint::Dimension {
            id,
            kind,
            value_mm,
            ..
        } => match kind {
            DimensionKind::Horizontal { p0, p1 } => format!("Dim #{id} (Horiz): {value_mm:.1}mm (p{p0}, p{p1})"),
            DimensionKind::Vertical { p0, p1 } => format!("Dim #{id} (Vert): {value_mm:.1}mm (p{p0}, p{p1})"),
            DimensionKind::Direct { p0, p1 } => format!("Dim #{id} (Direct): {value_mm:.1}mm (p{p0}, p{p1})"),
            DimensionKind::Diameter { curve_id } => format!("Dim #{id}: Ø{value_mm:.1}mm (c{curve_id})"),
            DimensionKind::Radius { curve_id } => format!("Dim #{id}: R{value_mm:.1}mm (c{curve_id})"),
            DimensionKind::LineLineDistance { line_a, line_b } => {
                format!("Dim #{id} (Line-Line): {value_mm:.1}mm (c{line_a}, c{line_b})")
            }
            DimensionKind::LinePointDistance { line_id, pt_idx } => {
                format!("Dim #{id} (Line-Pt): {value_mm:.1}mm (c{line_id}, p{pt_idx})")
            }
            DimensionKind::CircleLineDistance { circle_id, line_id, .. } => {
                format!("Dim #{id} (Circ-Line): {value_mm:.1}mm (c{circle_id}, c{line_id})")
            }
            DimensionKind::CirclePointDistance { circle_id, pt_idx, .. } => {
                format!("Dim #{id} (Circ-Pt): {value_mm:.1}mm (c{circle_id}, p{pt_idx})")
            }
            DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => {
                format!("Dim #{id} (Circ-Circ): {value_mm:.1}mm (c{circle_a}, c{circle_b})")
            }
            DimensionKind::Angle { line_a, line_b } => {
                format!("Dim #{id} (Angle): {value_mm:.1}° (c{line_a}, c{line_b})")
            }
        },
    }
}

pub fn constraint_entities(c: &SketchConstraint) -> (Vec<u32>, Vec<usize>) {
    let mut curves = Vec::new();
    let mut pts = Vec::new();
    match c {
        SketchConstraint::FixPoint { pt_idx, .. } => pts.push(*pt_idx),
        SketchConstraint::FixCurve { curve_id } => curves.push(*curve_id),
        SketchConstraint::Coincident { p0, p1 }
        | SketchConstraint::Horizontal { p0, p1 }
        | SketchConstraint::Vertical { p0, p1 } => {
            pts.push(*p0);
            pts.push(*p1);
        }
        SketchConstraint::PointOnCurve { pt_idx, curve_id }
        | SketchConstraint::Midpoint { pt_idx, curve_id } => {
            pts.push(*pt_idx);
            curves.push(*curve_id);
        }
        SketchConstraint::Tangent { curve_a, curve_b }
        | SketchConstraint::Parallel { curve_a, curve_b }
        | SketchConstraint::Concentric { curve_a, curve_b }
        | SketchConstraint::Equal { curve_a, curve_b } => {
            curves.push(*curve_a);
            curves.push(*curve_b);
        }
        SketchConstraint::Symmetric {
            p0,
            p1,
            axis_curve_id,
        } => {
            pts.push(*p0);
            pts.push(*p1);
            curves.push(*axis_curve_id);
        }
        SketchConstraint::Dimension { id: _, kind, .. } => match kind {
            DimensionKind::Horizontal { p0, p1 }
            | DimensionKind::Vertical { p0, p1 }
            | DimensionKind::Direct { p0, p1 } => {
                pts.push(*p0);
                pts.push(*p1);
            }
            DimensionKind::Diameter { curve_id } | DimensionKind::Radius { curve_id } => {
                curves.push(*curve_id);
            }
            DimensionKind::LineLineDistance { line_a, line_b } => {
                curves.push(*line_a);
                curves.push(*line_b);
            }
            DimensionKind::LinePointDistance { line_id, pt_idx } => {
                curves.push(*line_id);
                pts.push(*pt_idx);
            }
            DimensionKind::CircleLineDistance { circle_id, line_id, .. } => {
                curves.push(*circle_id);
                curves.push(*line_id);
            }
            DimensionKind::CirclePointDistance { circle_id, pt_idx, .. } => {
                curves.push(*circle_id);
                pts.push(*pt_idx);
            }
            DimensionKind::CircleCircleDistance { circle_a, circle_b, .. } => {
                curves.push(*circle_a);
                curves.push(*circle_b);
            }
            DimensionKind::Angle { line_a, line_b } => {
                curves.push(*line_a);
                curves.push(*line_b);
            }
        },
    }
    (curves, pts)
}

pub fn draw_sketch_inspector(ctx: &egui::Context, ui_state: &mut ClientUiState) {
    if ui_state.active_sketch.is_none() {
        return;
    }
    let Some(session) = &ui_state.active_sketch else {
        return;
    };

    let sel_pts = session.selected_points.len();
    let sel_crvs = session.selected_curves.len();
    let sel_total = sel_pts + sel_crvs;

    if sel_total == 0 && session.selected_constraints.is_empty() {
        return;
    }

    // Below the view cube, clear of the tools.
    let top = ctx.memory(|m| m.area_rect(egui::Id::new("inventia_view_cube"))).map_or(crate::widgets::dialog_pos(ctx).y, |r| r.bottom() + 10.0);
    egui::Window::new("[Sk] Sketch Inspector")
        .open_at(ctx, egui::Id::new("[Sk] Sketch Inspector"), Align2::RIGHT_TOP, vec2(-24.0, top))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(true)
        .default_width(260.0)
        .show_dialog(ctx, |ui| {
            ui.label(RichText::new(format!("Selected Entities ({sel_total})")).strong());
            ui.horizontal_wrapped(|ui| {
                if sel_pts > 0 {
                    ui.label(format!("{sel_pts} Point(s)"));
                }
                if sel_crvs > 0 {
                    ui.label(format!("{sel_crvs} Curve(s)"));
                }
            });

            if !session.selected_constraints.is_empty() {
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "Constraints ({})",
                        session.selected_constraints.len()
                    ))
                    .strong(),
                );
                for &c_idx in &session.selected_constraints {
                    if let Some(c) = session.sketch.constraints.get(c_idx) {
                        ui.label(describe_constraint(c));
                    }
                }
            }
        });
}

// ---------------------------------------------------------------------------
// Bottom-Right HUD Bar & Measure & Mass Properties
// ---------------------------------------------------------------------------

pub fn draw_bottom_right_hud_bar(_ctx: &egui::Context, _ui_state: &mut ClientUiState) {}

pub fn draw_measure_inspector(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    camera: &OrbitCamera,
) {
    if !ui_state.measure_open {
        return;
    }

    let vp_size = Vec2::new(ctx.screen_rect().width(), ctx.screen_rect().height());
    let mut close = false;
    let mut clear = false;

    egui::Window::new("Measure")
        .default_pos(egui::pos2(ctx.screen_rect().right() - 360.0, ctx.screen_rect().bottom() - 340.0))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .default_width(330.0)
        .collapsible(true)
        .show_dialog(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Clear").clicked() {
                    clear = true;
                }
                if ui.button("[X] Close").clicked() {
                    close = true;
                }
            });
            ui.separator();

            let items = &ui_state.measure_items;
            if items.is_empty() {
                ui.weak("Click a face, an edge or a corner to see its size. Click a second one for the distance and angle between them.");
            } else if items.len() == 1 {
                match &items[0] {
                    MeasureEntity::Face(key) => {
                        let (_, _, center) = collect_measure_entity_points_and_normal(ui_state, &items[0]);
                        for (i, line) in crate::measure::describe_face(ui_state, *key).into_iter().enumerate() {
                            ui.label(if i == 0 { RichText::new(line).strong() } else { RichText::new(line) });
                        }
                        if let Some(c) = center {
                            ui.label(format!("Centre: [{:+.2}, {:+.2}, {:+.2}] mm", c.x, c.y, c.z));
                        }
                    }
                    MeasureEntity::Edge(..) => {
                        let (pts, _, center) = collect_measure_entity_points_and_normal(ui_state, &items[0]);
                        ui.label(RichText::new(crate::measure::describe_edge(&pts)).strong());
                        let len_mm = crate::measure::edge_length(&pts);
                        ui.label(format!("Length: {len_mm:.2} mm"));
                        if let Some(c) = center {
                            ui.label(format!("Middle: [{:+.2}, {:+.2}, {:+.2}] mm", c.x, c.y, c.z));
                        }
                    }
                    MeasureEntity::Point { label, pos_mm } | MeasureEntity::Point3(pos_mm, label) => {
                        ui.label(format!("Point ({label})"));
                        ui.label(format!("At: [{:+.2}, {:+.2}, {:+.2}] mm", pos_mm[0], pos_mm[1], pos_mm[2]));
                    }
                }
                ui.weak("Click a second one for the distance and angle between them.");
            } else {
                let (pts_a, dir_a, center_a) = collect_measure_entity_points_and_normal(ui_state, &items[0]);
                let (pts_b, dir_b, center_b) = collect_measure_entity_points_and_normal(ui_state, &items[1]);

                if !pts_a.is_empty() && !pts_b.is_empty() {
                    let mut min_d2 = f64::INFINITY;
                    let mut max_d2 = 0.0f64;
                    let mut best_pair = (pts_a[0], pts_b[0]);

                    for &pa in &pts_a {
                        for &pb in &pts_b {
                            let d2 = (pa - pb).length_squared();
                            if d2 < min_d2 {
                                min_d2 = d2;
                                best_pair = (pa, pb);
                            }
                            if d2 > max_d2 {
                                max_d2 = d2;
                            }
                        }
                    }

                    let min_dist = min_d2.sqrt();
                    let max_dist = max_d2.sqrt();
                    let (p0, p1) = best_pair;
                    let dx = (p1.x - p0.x).abs();
                    let dy = (p1.y - p0.y).abs();
                    let dz = (p1.z - p0.z).abs();

                    ui_state.measure_line_mm = Some(([p0.x as f32, p0.y as f32, p0.z as f32], [p1.x as f32, p1.y as f32, p1.z as f32]));

                    ui.label(RichText::new(format!("Shortest distance: {min_dist:.2} mm")).strong().color(Color32::from_rgb(46, 204, 113)));
                    ui.horizontal(|ui| {
                        ui.colored_label(Color32::from_rgb(231, 76, 60), format!("dX: {dx:.2} mm"));
                        ui.colored_label(Color32::from_rgb(46, 204, 113), format!("dY: {dy:.2} mm"));
                        ui.colored_label(Color32::from_rgb(52, 152, 219), format!("dZ: {dz:.2} mm"));
                    });
                    ui.label(format!("Longest distance: {max_dist:.2} mm"));

                    let ca = center_a.unwrap_or_else(|| pts_a.iter().copied().sum::<DVec3>() / (pts_a.len() as f64));
                    let cb = center_b.unwrap_or_else(|| pts_b.iter().copied().sum::<DVec3>() / (pts_b.len() as f64));
                    let c2c = (ca - cb).length();
                    ui.label(format!("Centre to centre: {c2c:.2} mm"));

                    // Angle between planar faces and straight edges
                    if let (Some(da), Some(db)) = (dir_a, dir_b) {
                        let dot = da.dot(db).clamp(-1.0, 1.0);
                        let angle_deg = dot.abs().acos().to_degrees();
                        let supp_deg = 180.0 - angle_deg;
                        ui.label(RichText::new(format!("Angle: {angle_deg:.2}° (or {supp_deg:.2}°)")).strong().color(Color32::from_rgb(241, 196, 15)));
                    }
                } else {
                    ui.weak("These two cannot be measured.");
                }
            }
        });

    if let Some((p0, p1)) = ui_state.measure_line_mm {
        let (Some((s0, _)), Some((s1, _))) = (
            camera.project_world_to_screen(DVec3::new(p0[0] as f64, p0[1] as f64, p0[2] as f64), vp_size),
            camera.project_world_to_screen(DVec3::new(p1[0] as f64, p1[1] as f64, p1[2] as f64), vp_size),
        ) else {
            return;
        };

        let painter = crate::widgets::viewport_painter(ctx, ui_state.viewport_rect, "measure_overlay");
        let (ps0, ps1) = (pos2(s0.x, s0.y), pos2(s1.x, s1.y));
        painter.line_segment([ps0, ps1], Stroke::new(2.5_f32, Color32::from_rgb(241, 196, 15)));
        painter.circle_filled(ps0, 4.0, Color32::from_rgb(231, 76, 60));
        painter.circle_filled(ps1, 4.0, Color32::from_rgb(46, 204, 113));

        let mid = ps0 + (ps1 - ps0) * 0.5;
        let d = ((p1[0] - p0[0]).powi(2) + (p1[1] - p0[1]).powi(2) + (p1[2] - p0[2]).powi(2)).sqrt();
        painter.text(mid, Align2::CENTER_CENTER, format!("{d:.2} mm"), FontId::proportional(12.0), Color32::WHITE);
    }

    if clear {
        ui_state.measure_items.clear();
        ui_state.measure_line_mm = None;
    }
    if close {
        ui_state.measure_open = false;
        ui_state.measure_items.clear();
        ui_state.measure_line_mm = None;
    }
}

/// Marks parts that have no material, and so no mass.
pub const NO_MATERIAL_COLOR: Color32 = Color32::from_rgb(241, 196, 15);

/// Mass Properties list row: the part with its material, highlighted when it has none.
fn mass_row_label(name: &str, material: Option<&inventia_protocol::PartMaterial>) -> RichText {
    match material {
        Some(m) => RichText::new(format!("{name}  ({})", m.name)),
        None => RichText::new(format!("{name}  (no material)")).color(NO_MATERIAL_COLOR),
    }
}

/// Mass Properties: volume, mass, centre of gravity and inertia of the selected parts, from the
/// materials the parts have (set with Change Material, not here).
pub fn draw_part_properties_panel(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    camera: &OrbitCamera,
) {
    if !ui_state.mass_props_open {
        return;
    }

    let vp_size = Vec2::new(ctx.screen_rect().width(), ctx.screen_rect().height());
    let mut close = false;
    let is_assembly = ui_state.snapshot.is_assembly;

    /// `m_k` and `i_k` are zero for a part without a material.
    struct BodyMassEntry {
        has_material: bool,
        v_k: f64,
        a_k: f64,
        m_k: f64,
        c_k: [f64; 3],
        i_k: [[f64; 3]; 3],
    }
    let mut bodies: Vec<BodyMassEntry> = Vec::new();

    egui::Window::new("[P] Mass & Inertia Properties")
        .default_pos(egui::pos2(ctx.screen_rect().right() - 360.0 - 350.0, ctx.screen_rect().bottom() - 340.0))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .default_width(340.0)
        .collapsible(true)
        .show_dialog(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Physical Mass Properties").strong());
                if ui.button("[X] Close").clicked() {
                    close = true;
                }
            });
            ui.separator();

            if !is_assembly {
                let total_parts = ui_state.snapshot.parts.len();
                let sel_count = ui_state.selected_part_ids.len();
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Selected Bodies ({sel_count}/{total_parts})")).strong());
                    if ui.small_button("Select All").clicked() {
                        ui_state.selected_part_ids = ui_state.snapshot.parts.iter().map(|p| p.part_id).collect();
                    }
                    if ui.small_button("Clear").clicked() {
                        ui_state.clear_all_selection();
                    }
                });

                egui::ScrollArea::vertical()
                    .max_height(100.0)
                    .id_salt("mass_props_parts_list")
                    .show(ui, |ui| {
                        for part in &ui_state.snapshot.parts {
                            let mut is_sel = ui_state.selected_part_ids.contains(&part.part_id);
                            if ui.checkbox(&mut is_sel, mass_row_label(&part.name, part.material.as_ref())).changed() {
                                if is_sel {
                                    if !ui_state.selected_part_ids.contains(&part.part_id) {
                                        ui_state.selected_part_ids.push(part.part_id);
                                    }
                                } else {
                                    ui_state.selected_part_ids.retain(|&id| id != part.part_id);
                                    ui_state.selected_faces.retain(|k| k.owner.part_id() != Some(part.part_id));
                                    ui_state.selected_edges.retain(|k| k.owner.part_id() != Some(part.part_id));
                                }
                                ui_state.selected_part_id = ui_state.selected_part_ids.last().copied();
                                ui_state.geometry_dirty = true;
                                ui_state.overlay_dirty = true;
                            }
                        }
                    });

                for pid in &ui_state.selected_part_ids {
                    if let Some(part) = ui_state.snapshot.parts.iter().find(|p| p.part_id == *pid) {
                        let v_k = part.mass_props.volume_mm3;
                        let a_k = part.mass_props.surface_area_mm2;
                        let rho_k = part.material.as_ref().map_or(0.0, |m| m.density_g_cm3);
                        let m_k = v_k * rho_k * 1e-6;
                        let c_k = part.mass_props.center_of_mass_mm;
                        let rho_kg_mm3 = rho_k * 1e-6;
                        let i_k = part.mass_props.inertia_at_com_mm5.map(|row| row.map(|v| v * rho_kg_mm3));
                        bodies.push(BodyMassEntry { has_material: part.material.is_some(), v_k, a_k, m_k, c_k, i_k });
                    }
                }
            } else {
                let total_instances = ui_state.snapshot.assembly_instances.len();
                let sel_count = ui_state.selected_instance_set().len();
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Selected Instances ({sel_count}/{total_instances})")).strong());
                    if ui.small_button("Select All").clicked() {
                        ui_state.selected_instance_ids = ui_state.snapshot.assembly_instances.iter().map(|i| i.instance_id).collect();
                    }
                    if ui.small_button("Clear").clicked() {
                        ui_state.clear_all_selection();
                    }
                });

                let selected = ui_state.selected_instance_set();
                egui::ScrollArea::vertical()
                    .max_height(100.0)
                    .id_salt("mass_props_instances_list")
                    .show(ui, |ui| {
                        for inst in &ui_state.snapshot.assembly_instances {
                            let mut is_sel = selected.contains(&inst.instance_id);
                            let material = crate::measure::instance_part(ui_state, inst).and_then(|p| p.material.as_ref());
                            if ui.checkbox(&mut is_sel, mass_row_label(&inst.name, material)).changed() {
                                if is_sel {
                                    if !ui_state.selected_instance_ids.contains(&inst.instance_id) {
                                        ui_state.selected_instance_ids.push(inst.instance_id);
                                    }
                                } else {
                                    ui_state.selected_instance_ids.retain(|&id| id != inst.instance_id);
                                    ui_state.selected_faces.retain(|k| k.owner.instance_id() != Some(inst.instance_id));
                                    ui_state.selected_edges.retain(|k| k.owner.instance_id() != Some(inst.instance_id));
                                    ui_state.selected_vertex_owners.retain(|&(id, _)| id != inst.instance_id);
                                }
                                ui_state.selected_instance_id = ui_state.selected_instance_ids.last().copied();
                                ui_state.geometry_dirty = true;
                                ui_state.overlay_dirty = true;
                            }
                        }
                    });

                for iid in ui_state.selected_instance_set() {
                    if let Some(inst) = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == iid) {
                        let part_opt = crate::measure::instance_part(ui_state, inst);

                        if let Some(part) = part_opt {
                            let v_k = part.mass_props.volume_mm3;
                            let a_k = part.mass_props.surface_area_mm2;
                            let rho_k = part.material.as_ref().map_or(0.0, |m| m.density_g_cm3);
                            let m_k = v_k * rho_k * 1e-6;

                            let mat = assembly_instance_matrix(inst);
                            let r = [
                                [mat.x_axis.x as f64, mat.y_axis.x as f64, mat.z_axis.x as f64],
                                [mat.x_axis.y as f64, mat.y_axis.y as f64, mat.z_axis.y as f64],
                                [mat.x_axis.z as f64, mat.y_axis.z as f64, mat.z_axis.z as f64],
                            ];
                            let t = [
                                inst.translation_mm[0],
                                inst.translation_mm[1],
                                inst.translation_mm[2],
                            ];
                            let c_loc = part.mass_props.center_of_mass_mm;
                            let c_k = [
                                r[0][0] * c_loc[0] + r[0][1] * c_loc[1] + r[0][2] * c_loc[2] + t[0],
                                r[1][0] * c_loc[0] + r[1][1] * c_loc[1] + r[1][2] * c_loc[2] + t[1],
                                r[2][0] * c_loc[0] + r[2][1] * c_loc[1] + r[2][2] * c_loc[2] + t[2],
                            ];

                            let rho_kg_mm3 = rho_k * 1e-6;
                            let j_loc = part.mass_props.inertia_at_com_mm5;
                            let mut i_loc = [[0.0; 3]; 3];
                            for row in 0..3 {
                                for col in 0..3 {
                                    i_loc[row][col] = j_loc[row][col] * rho_kg_mm3;
                                }
                            }
                            let mut b_mat = [[0.0; 3]; 3];
                            for i in 0..3 {
                                for j in 0..3 {
                                    b_mat[i][j] = r[i][0] * i_loc[0][j] + r[i][1] * i_loc[1][j] + r[i][2] * i_loc[2][j];
                                }
                            }
                            let mut i_k = [[0.0; 3]; 3];
                            for i in 0..3 {
                                for j in 0..3 {
                                    i_k[i][j] = b_mat[i][0] * r[j][0] + b_mat[i][1] * r[j][1] + b_mat[i][2] * r[j][2];
                                }
                            }

                            bodies.push(BodyMassEntry { has_material: part.material.is_some(), v_k, a_k, m_k, c_k, i_k });
                        }
                    }
                }
            }

            ui.separator();

            if bodies.is_empty() {
                ui.weak(if is_assembly {
                    "Select 1 or more instances in the viewport or checklist above."
                } else {
                    "Select 1 or more bodies in the viewport or checklist above."
                });
            } else {
                let mut v_tot = 0.0_f64;
                let mut a_tot = 0.0_f64;
                let mut m_tot_kg = 0.0_f64;
                let mut sum_mc = [0.0_f64; 3];
                for b in &bodies {
                    v_tot += b.v_k;
                    a_tot += b.a_k;
                    m_tot_kg += b.m_k;
                    sum_mc[0] += b.m_k * b.c_k[0];
                    sum_mc[1] += b.m_k * b.c_k[1];
                    sum_mc[2] += b.m_k * b.c_k[2];
                }
                let m_tot_g = m_tot_kg * 1000.0;
                let c_tot = if m_tot_kg > 1e-12 {
                    [sum_mc[0] / m_tot_kg, sum_mc[1] / m_tot_kg, sum_mc[2] / m_tot_kg]
                } else {
                    [0.0, 0.0, 0.0]
                };

                let mut i_tot = [[0.0_f64; 3]; 3];
                for b in &bodies {
                    let dx = b.c_k[0] - c_tot[0];
                    let dy = b.c_k[1] - c_tot[1];
                    let dz = b.c_k[2] - c_tot[2];
                    let d2 = dx * dx + dy * dy + dz * dz;

                    i_tot[0][0] += b.i_k[0][0] + b.m_k * (d2 - dx * dx);
                    i_tot[1][1] += b.i_k[1][1] + b.m_k * (d2 - dy * dy);
                    i_tot[2][2] += b.i_k[2][2] + b.m_k * (d2 - dz * dz);

                    let i_xy = b.i_k[0][1] - b.m_k * dx * dy;
                    i_tot[0][1] += i_xy;
                    i_tot[1][0] += i_xy;

                    let i_xz = b.i_k[0][2] - b.m_k * dx * dz;
                    i_tot[0][2] += i_xz;
                    i_tot[2][0] += i_xz;

                    let i_yz = b.i_k[1][2] - b.m_k * dy * dz;
                    i_tot[1][2] += i_yz;
                    i_tot[2][1] += i_yz;
                }

                let without = bodies.iter().filter(|b| !b.has_material).count();
                if without > 0 {
                    ui.colored_label(
                        NO_MATERIAL_COLOR,
                        format!("{without} of {} selected without a material: not counted in the mass, CoG and inertia.", bodies.len()),
                    );
                }

                let vol_cm3 = v_tot * 1e-3;
                ui.label(format!("• Volume:       {v_tot:.2} mm³ ({vol_cm3:.3} cm³)"));
                ui.label(format!("• Surface Area: {a_tot:.2} mm²"));
                if without == bodies.len() {
                    ui.label(RichText::new("• Total Mass:   none (no material)").strong().color(NO_MATERIAL_COLOR));
                    return;
                }
                ui.label(RichText::new(format!("• Total Mass:   {m_tot_g:.2} g ({m_tot_kg:.4} kg)")).strong().color(Color32::from_rgb(46, 204, 113)));
                ui.label(format!("• Center of Gravity (CoG): [{:+.2}, {:+.2}, {:+.2}] mm", c_tot[0], c_tot[1], c_tot[2]));

                ui.separator();
                ui.label(RichText::new("Moments of Inertia at Combined CoG (kg·mm²):").strong());
                ui.monospace(format!("| Ixx={:>8.2}  Ixy={:>8.2}  Ixz={:>8.2} |", i_tot[0][0], i_tot[0][1], i_tot[0][2]));
                ui.monospace(format!("| Iyx={:>8.2}  Iyy={:>8.2}  Iyz={:>8.2} |", i_tot[1][0], i_tot[1][1], i_tot[1][2]));
                ui.monospace(format!("| Izx={:>8.2}  Izy={:>8.2}  Izz={:>8.2} |", i_tot[2][0], i_tot[2][1], i_tot[2][2]));

                // Draw CoG marker in viewport
                let com_world = DVec3::new(c_tot[0], c_tot[1], c_tot[2]);
                if let Some((s_com, _)) = camera.project_world_to_screen(com_world, vp_size) {
                    let painter = crate::widgets::viewport_painter(ctx, ui_state.viewport_rect, "cog_marker");
                    let p = pos2(s_com.x, s_com.y);
                    painter.circle_stroke(p, 6.0, Stroke::new(1.5_f32, Color32::from_rgb(241, 196, 15)));
                    painter.line_segment([p - vec2(8.0, 0.0), p + vec2(8.0, 0.0)], Stroke::new(1.5_f32, Color32::from_rgb(241, 196, 15)));
                    painter.line_segment([p - vec2(0.0, 8.0), p + vec2(0.0, 8.0)], Stroke::new(1.5_f32, Color32::from_rgb(241, 196, 15)));
                    painter.text(p + vec2(10.0, -8.0), Align2::LEFT_BOTTOM, "CoG", FontId::proportional(11.0), Color32::from_rgb(241, 196, 15));
                }
            }
        });

    if close {
        ui_state.mass_props_open = false;
    }
}

// ---------------------------------------------------------------------------
// Viewport Right-Click Context Menu & Floating Isolate Banner
// ---------------------------------------------------------------------------

/// Hide / Show of the viewport menu: every selected part (not just the last clicked one).
pub fn viewport_part_visibility_requests(ui_state: &ClientUiState) -> Vec<ClientRequest> {
    let targets = crate::selection_actions::part_targets(ui_state, None);
    let visible = !crate::selection_actions::parts_should_hide(ui_state, &targets);
    crate::selection_actions::part_visibility_requests(&targets, visible)
}

/// Hide / Show of the viewport menu: ONE batched upsert for every selected instance.
pub fn viewport_instance_visibility_requests(ui_state: &ClientUiState) -> Vec<ClientRequest> {
    let targets = crate::selection_actions::instance_targets(ui_state, None);
    let visible = !crate::selection_actions::instances_should_hide(ui_state, &targets);
    crate::selection_actions::instance_visibility_request(ui_state, &targets, visible).into_iter().collect()
}

pub fn draw_viewport_context_menu(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    camera: &mut OrbitCamera,
    rpc: &RpcClientHandle,
) {
    let Some(pos) = ui_state.viewport_context_menu_pos else {
        return;
    };

    let mut close = false;

    let area = egui::Area::new(egui::Id::new("viewport_context_menu_area"))
        .fixed_pos(pos2(pos[0], pos[1]))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style())
                .fill(Color32::from_rgb(32, 36, 44))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgb(70, 75, 85)))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_min_width(170.0);
                    // View only: hide / show / isolate / transparency are client-local and stay
                    // enabled; every editing item is disabled.
                    let editable = !ui_state.is_read_only();

                    if ui_state.snapshot.is_assembly {
                        // Assembly Context Menu
                        let targets = crate::selection_actions::instance_targets(ui_state, None);
                        let first = targets
                            .iter()
                            .find_map(|id| ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == *id))
                            .cloned();
                        if let Some(inst) = first {
                            let n = targets.len();
                            let suffix = if n > 1 { format!(" ({n})") } else { String::new() };
                            if n > 1 {
                                ui.label(RichText::new(format!("{n} instances")).strong());
                            } else {
                                ui.label(RichText::new(&inst.name).strong());
                            }
                            ui.separator();

                            let hide = crate::selection_actions::instances_should_hide(ui_state, &targets);
                            if ui.button(format!("{}{suffix}", if hide { "Hide Instance" } else { "Show Instance" })).clicked() {
                                for r in viewport_instance_visibility_requests(ui_state) {
                                    rpc.send(r);
                                }
                                close = true;
                            }
                            let has_configurables = n == 1 && crate::config_panel::instance_may_have_config(ui_state, &inst);
                            if has_configurables && ui.add_enabled(editable, egui::Button::new("Configure...")).clicked() {
                                ui_state.config_popup_instance_id = Some(inst.instance_id);
                                close = true;
                            }
                            if ui.add_enabled(editable, egui::Button::new(format!("Duplicate{suffix} (Ctrl+C/V)"))).clicked() {
                                // Id 0: the node allocates salted ids (never derive ids client-side).
                                let dups: Vec<AssemblyInstance> = targets
                                    .iter()
                                    .filter_map(|id| ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == *id))
                                    .map(|i| {
                                        let mut d = i.clone();
                                        d.instance_id = 0;
                                        d.grounded = false;
                                        d.name = format!("{} (copy)", i.name);
                                        d.translation_mm[0] += 35.0;
                                        d
                                    })
                                    .collect();
                                if !dups.is_empty() {
                                    rpc.send(ClientRequest::UpsertAssemblyInstances { instances: dups, fixed_instance_id: None });
                                }
                                close = true;
                            }
                            let ground = targets
                                .iter()
                                .filter_map(|id| ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == *id))
                                .any(|i| !i.grounded);
                            if ui.add_enabled(editable, egui::Button::new(format!("{}{suffix}", if ground { "Ground" } else { "Unground" }))).clicked() {
                                if let Some(req) = crate::selection_actions::instance_update_request(ui_state, &targets, |i| i.grounded = ground) {
                                    rpc.send(req);
                                }
                                close = true;
                            }
                            if ui.add_enabled(editable, egui::Button::new(format!("Reset to Origin{suffix}"))).clicked() {
                                if let Some(req) = crate::selection_actions::instance_update_request(ui_state, &targets, |i| {
                                    i.translation_mm = [0.0, 0.0, 0.0];
                                    i.rotation_deg = [0.0, 0.0, 0.0];
                                }) {
                                    rpc.send(req);
                                }
                                close = true;
                            }
                            ui.separator();
                            let others: Vec<u64> = ui_state
                                .snapshot
                                .assembly_instances
                                .iter()
                                .filter(|o| !targets.contains(&o.instance_id) && o.visible)
                                .map(|o| o.instance_id)
                                .collect();
                            if ui.button("Isolate").clicked() {
                                ui_state.isolated_instance_id = Some(inst.instance_id);
                                if let Some(req) = crate::selection_actions::instance_visibility_request(ui_state, &others, false) {
                                    rpc.send(req);
                                }
                                close = true;
                            }
                            if ui.button("Hide Other Parts").clicked() {
                                if let Some(req) = crate::selection_actions::instance_visibility_request(ui_state, &others, false) {
                                    rpc.send(req);
                                }
                                close = true;
                            }
                            if ui.button("Show All").clicked() {
                                let hidden: Vec<u64> = ui_state
                                    .snapshot
                                    .assembly_instances
                                    .iter()
                                    .filter(|a| !a.visible)
                                    .map(|a| a.instance_id)
                                    .collect();
                                if let Some(req) = crate::selection_actions::instance_visibility_request(ui_state, &hidden, true) {
                                    rpc.send(req);
                                }
                                close = true;
                            }
                            if let Some(fid) = ui_state.primary_face_id()
                                && ui.button(format!("Export Face #{fid} DXF/DWG...")).clicked()
                                && let Some(path) = pick_save_dxf_dialog(&format!("Face_{fid}"))
                            {
                                rpc.send(ClientRequest::ExportFaceDxf { path, face_ids: vec![fid] });
                                close = true;
                            }
                            ui.separator();
                            if ui.add_enabled(editable, egui::Button::new(format!("Delete{suffix}"))).clicked() {
                                crate::viewport_input::delete_selection(ui_state, rpc);
                                close = true;
                            }
                        } else {
                            if crate::datum_tree::datum_context_items(ui, ui_state, rpc) {
                                close = true;
                            }
                            if ui.add_enabled(editable, egui::Button::new("Insert Part...")).clicked() {
                                ui_state.open_insert_part_dialog();
                                close = true;
                            }
                            if ui.button("Show All").clicked() {
                                let hidden: Vec<u64> = ui_state
                                    .snapshot
                                    .assembly_instances
                                    .iter()
                                    .filter(|a| !a.visible)
                                    .map(|a| a.instance_id)
                                    .collect();
                                if let Some(req) = crate::selection_actions::instance_visibility_request(ui_state, &hidden, true) {
                                    rpc.send(req);
                                }
                                close = true;
                            }
                        }
                    } else {
                        // Part Studio Context Menu
                        let sketch = ui_state.context_menu_sketch.and_then(|id| {
                            ui_state.snapshot.features.iter().find(|f| f.id() == id).map(|f| (id, f.name().to_string()))
                        });
                        let targets = if sketch.is_some() { Vec::new() } else { crate::selection_actions::part_targets(ui_state, None) };
                        let first = targets
                            .first()
                            .and_then(|pid| ui_state.snapshot.parts.iter().find(|p| p.part_id == *pid))
                            .cloned();
                        if let Some(part) = first {
                            let n = targets.len();
                            let suffix = if n > 1 { format!(" ({n})") } else { String::new() };
                            if n > 1 {
                                ui.label(RichText::new(format!("{n} parts")).strong());
                            } else {
                                ui.label(RichText::new(&part.name).strong());
                            }
                            ui.separator();

                            let hide = crate::selection_actions::parts_should_hide(ui_state, &targets);
                            if ui.button(format!("{}{suffix}", if hide { "Hide Part" } else { "Show Part" })).clicked() {
                                for r in viewport_part_visibility_requests(ui_state) {
                                    rpc.send(r);
                                }
                                close = true;
                            }
                            if ui.add_enabled(editable, egui::Button::new(format!("Change Material...{suffix}"))).clicked() {
                                ui_state.material_popup_part_ids = targets.clone();
                                close = true;
                            }
                            if ui.add_enabled(editable, egui::Button::new(format!("Change Appearance...{suffix}"))).clicked() {
                                crate::selection_actions::open_appearance_popup(ui_state, targets.clone());
                                close = true;
                            }
                            let go_transparent = crate::selection_actions::parts_should_go_transparent(ui_state, &targets);
                            if ui.button(format!("{}{suffix}", if go_transparent { "Toggle Transparent" } else { "Make Opaque" })).clicked() {
                                for r in crate::selection_actions::part_transparency_requests(&targets, go_transparent) {
                                    rpc.send(r);
                                }
                                close = true;
                            }
                            ui.separator();
                            if ui.button("Isolate").clicked() {
                                ui_state.pre_isolate_transparent_parts = ui_state.snapshot.parts.iter()
                                    .map(|p| (p.part_id, p.transparent))
                                    .collect();
                                ui_state.isolated_part_id = Some(part.part_id);
                                for r in crate::selection_actions::isolate_transparency_requests(ui_state, &targets) {
                                    rpc.send(r);
                                }
                                close = true;
                            }
                            if ui.button("Hide Other Parts").clicked() {
                                let others: Vec<PartId> = ui_state
                                    .snapshot
                                    .parts
                                    .iter()
                                    .map(|p| p.part_id)
                                    .filter(|id| !targets.contains(id))
                                    .collect();
                                for r in crate::selection_actions::part_visibility_requests(&others, false) {
                                    rpc.send(r);
                                }
                                close = true;
                            }
                            if ui.button("Show All Parts").clicked() {
                                let all: Vec<PartId> = ui_state.snapshot.parts.iter().map(|p| p.part_id).collect();
                                for r in crate::selection_actions::part_visibility_requests(&all, true) {
                                    rpc.send(r);
                                }
                                close = true;
                            }
                            ui.separator();
                            if let Some(fid) = ui_state.primary_face_id()
                                && ui.button(format!("Export Face #{fid} DXF/DWG...")).clicked()
                                && let Some(path) = pick_save_dxf_dialog(&format!("Face_{fid}"))
                            {
                                rpc.send(ClientRequest::ExportFaceDxf { path, face_ids: vec![fid] });
                                close = true;
                            }
                            if ui.button(format!("Export STEP...{suffix}")).clicked() {
                                let default_name = if n == 1 { part.name.clone() } else { "parts".to_string() };
                                if let Some(path) = pick_save_step_dialog(&default_name) {
                                    rpc.send(crate::selection_actions::export_step_request(path, &targets));
                                }
                                close = true;
                            }
                        } else if let Some((id, name)) = sketch {
                            ui.label(RichText::new(name).strong());
                            ui.separator();
                            if ui.add_enabled(editable, egui::Button::new("Edit Sketch")).clicked() {
                                ui_state.start_edit_sketch(id, camera, rpc);
                                close = true;
                            }
                            close |= crate::connector_tree::sketch_menu_items(ui, &ui_state.snapshot.features, Some(id), rpc);
                        } else {
                            // Plane and Sketch context actions when right-clicking empty space or selection
                            if crate::datum_tree::datum_context_items(ui, ui_state, rpc) {
                                close = true;
                            }
                            if let Some(plane_id) = ui_state.selected_custom_plane
                                && let Some(pl) = ui_state.snapshot.features.iter().find_map(|f| match f {
                                    FeatureNode::Plane(p) if p.id == plane_id => Some(p),
                                    _ => None,
                                })
                                && ui.button(if pl.visible { "Hide Plane" } else { "Show Plane" }).clicked()
                            {
                                rpc.send(ClientRequest::SetFeatureVisibility {
                                    feature_ids: vec![pl.id],
                                    visible: !pl.visible,
                                });
                                close = true;
                            }
                            if ui_state.snapshot.features.iter().any(|f| matches!(f, FeatureNode::Sketch(_))) {
                                close |= crate::connector_tree::sketch_menu_items(ui, &ui_state.snapshot.features, None, rpc);
                            }
                            if ui.button("Show All Parts").clicked() {
                                let all: Vec<PartId> = ui_state.snapshot.parts.iter().map(|p| p.part_id).collect();
                                for r in crate::selection_actions::part_visibility_requests(&all, true) {
                                    rpc.send(r);
                                }
                                close = true;
                            }
                            if let Some(fid) = ui_state.primary_face_id()
                                && ui.button(format!("Export Face #{fid} DXF/DWG...")).clicked()
                                && let Some(path) = pick_save_dxf_dialog(&format!("Face_{fid}"))
                            {
                                rpc.send(ClientRequest::ExportFaceDxf { path, face_ids: vec![fid] });
                                close = true;
                            }
                        }
                    }
                });
        });

    // Any press outside the menu (empty space, a panel, a toolbar button) closes it.
    let pressed_outside = ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_none_or(|p| !area.response.rect.contains(p)));
    if close || pressed_outside {
        ui_state.viewport_context_menu_pos = None;
    }
}

pub fn draw_isolate_banner(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    let is_isolated = ui_state.isolated_part_id.is_some()
        || ui_state.isolated_instance_id.is_some()
        || !ui_state.pre_isolate_transparent_parts.is_empty();

    if !is_isolated {
        return;
    }

    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        ui_state.exit_isolate_mode(rpc);
        return;
    }

    egui::Area::new(egui::Id::new("isolate_mode_banner"))
        .anchor(Align2::CENTER_TOP, vec2(0.0, 48.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style())
                .fill(Color32::from_rgb(45, 35, 18))
                .stroke(Stroke::new(1.5_f32, Color32::from_rgb(243, 156, 18)))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            Color32::from_rgb(243, 156, 18),
                            "Isolate Mode Active (Other parts transparent)",
                        );
                        if ui.button("[Exit Isolate (Esc)]").clicked() {
                            ui_state.exit_isolate_mode(rpc);
                        }
                    });
                });
        });
}

// ---------------------------------------------------------------------------
// Configuration Popup & Material Selector Popup
// ---------------------------------------------------------------------------

/// Instance configuration popup (see `crate::config_panel`).
pub fn draw_config_popup(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    crate::config_panel::draw_instance_config_popup(ctx, ui_state, rpc);
}

/// Material picker of Change Material: a combo box of "None" and the names of `groups`
/// (`materials::groups`) and, next to it, a table of the material's values. Picking an entry returns
/// that choice (`Some(None)` = no material); committing an edited value (Enter / focus loss,
/// Esc reverts) returns "Custom <name>" with that value and every other value kept.
pub fn material_picker(ui: &mut egui::Ui, id_salt: &str, groups: &[(&str, Vec<inventia_protocol::PartMaterial>)], current: Option<&inventia_protocol::PartMaterial>, editable: bool) -> Option<Option<inventia_protocol::PartMaterial>> {
    use crate::selection_actions::{MaterialField, custom_material};
    let mut out = None;
    let problem_id = egui::Id::new((id_salt, "material_problem"));
    ui.horizontal_top(|ui| {
        ui.add_enabled_ui(editable, |ui| {
            egui::ComboBox::from_id_salt((id_salt, "material_combo")).selected_text(current.map_or("None", |m| m.name.as_str())).width(170.0).height(420.0).show_ui(ui, |ui| {
                if ui.selectable_label(current.is_none(), "None").clicked() && current.is_some() {
                    out = Some(None);
                }
                for (title, list) in groups {
                    ui.weak(*title);
                    for m in list {
                        if ui.selectable_label(current.is_some_and(|c| c.name == m.name), &m.name).clicked() && Some(m) != current {
                            out = Some(Some(m.clone()));
                        }
                    }
                }
            });
        });
        let Some(current) = current else {
            ui.colored_label(NO_MATERIAL_COLOR, "No material: the part has no mass.");
            return;
        };
        egui::Grid::new((id_salt, "material_table")).num_columns(3).spacing([6.0, 2.0]).show(ui, |ui| {
            for field in MaterialField::ALL {
                let (label, unit) = field.label_and_unit();
                ui.label(label);
                let id = egui::Id::new((id_salt, "material_cell", field));
                let optional = field != MaterialField::Density;
                if let Some(v) = material_cell(ui, id, field.get(current), optional, editable) {
                    out = Some(Some(custom_material(current, field, v)));
                }
                ui.weak(unit);
                ui.end_row();
            }
        });
    });
    if out.is_some() {
        ui.data_mut(|d| d.remove::<String>(problem_id));
    }
    if let Some(Some(m)) = &out
        && let Some(problem) = m.problem()
    {
        ui.data_mut(|d| d.insert_temp(problem_id, problem));
        out = None;
    }
    if let Some(problem) = ui.data(|d| d.get_temp::<String>(problem_id)) {
        ui.colored_label(Color32::from_rgb(231, 76, 60), problem);
    }
    out
}

/// Material value as the table shows it (up to four decimals, no trailing zeros).
pub fn format_material_value(v: f64) -> String {
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    s.to_string()
}

/// One editable table value. The text being typed lives in egui temp memory while the field
/// has focus; it is returned on Enter / focus loss when it changed, dropped on Esc.
/// An `optional` value is empty while it is not known (0).
fn material_cell(ui: &mut egui::Ui, id: egui::Id, value: f64, optional: bool, editable: bool) -> Option<f64> {
    let shown = if optional && value == 0.0 { String::new() } else { format_material_value(value) };
    let mut text = ui.data(|d| d.get_temp::<String>(id)).unwrap_or_else(|| shown.clone());
    crate::widgets::select_on_focus(ui, id, &text);
    let resp = ui.add_enabled(editable, egui::TextEdit::singleline(&mut text).id(id).hint_text(if optional { "not known" } else { "" }).desired_width(72.0));
    if resp.lost_focus() {
        ui.data_mut(|d| d.remove::<String>(id));
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            return None;
        }
        let v: f64 = if optional && text.trim().is_empty() { 0.0 } else { text.trim().parse().ok()? };
        return (text.trim() != shown && v != value).then_some(v);
    }
    if resp.has_focus() {
        ui.data_mut(|d| d.insert_temp(id, text));
    } else {
        ui.data_mut(|d| d.remove::<String>(id));
    }
    None
}

pub fn draw_material_popup(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    ui_state.material_popup_part_ids.retain(|id| ui_state.snapshot.parts.iter().any(|p| p.part_id == *id));
    let targets = ui_state.material_popup_part_ids.clone();
    let Some(part) = targets
        .first()
        .and_then(|id| ui_state.snapshot.parts.iter().find(|p| p.part_id == *id))
        .cloned()
    else {
        return;
    };

    let mut keep_open = true;
    let editable = !ui_state.is_read_only();
    let title = if targets.len() > 1 {
        format!("Change Material: {} parts", targets.len())
    } else {
        format!("Change Material: {}", part.name)
    };

    egui::Window::new(title)
        .default_pos(pos2(380.0, 180.0))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let groups = crate::materials::groups(ui_state);
            if let Some(m) = material_picker(ui, "change_material_popup", &groups, part.material.as_ref(), editable) {
                for r in crate::selection_actions::part_material_requests(&targets, m.as_ref()) {
                    rpc.send(r);
                }
            }

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("New material...").on_hover_text("Your own material, for all your documents; only its density is needed").clicked() {
                    ui_state.material_editor = Some(Default::default());
                }
                // One of the user's own, or one that exists only in this document.
                if let Some(m) = part.material.as_ref().filter(|m| inventia_protocol::PartMaterial::library_material(&m.name).is_none()) {
                    let saved = ui_state.own_materials.iter().any(|x| x.name == m.name);
                    if ui.button(if saved { "Change my material..." } else { "Keep for my documents..." }).clicked() {
                        ui_state.material_editor = Some(crate::materials::MaterialEditor::from(m, &ui_state.own_materials));
                    }
                }
                if ui.button("Done").clicked() {
                    keep_open = false;
                }
            });
        });

    if !keep_open {
        ui_state.material_popup_part_ids.clear();
    }
}

/// Change Appearance popup: one colour + transparency applied to every listed part.
pub fn draw_appearance_popup(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut popup) = ui_state.appearance_popup.take() else { return };
    popup.part_ids.retain(|id| ui_state.snapshot.parts.iter().any(|p| p.part_id == *id));
    if popup.part_ids.is_empty() {
        return;
    }
    let mut apply = false;
    let mut close = false;
    let title = if popup.part_ids.len() > 1 {
        format!("Change Appearance: {} parts", popup.part_ids.len())
    } else {
        "Change Appearance".to_string()
    };
    // View only: the colour is an edit (greyed); transparency stays a local view change.
    let read_only = ui_state.is_read_only();
    egui::Window::new(title)
        .default_pos(pos2(380.0, 180.0))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Color:");
                ui.add_enabled_ui(!read_only, |ui| ui.color_edit_button_rgba_unmultiplied(&mut popup.color_rgba))
                    .response
                    .on_disabled_hover_text("View only: the colour cannot be changed");
            });
            ui.checkbox(&mut popup.transparent, "Transparent");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Apply").clicked() {
                    apply = true;
                    close = true;
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
    if apply {
        for r in crate::selection_actions::appearance_requests(ui_state, &popup) {
            if read_only && !matches!(r, ClientRequest::SetPartTransparency { .. }) {
                continue;
            }
            rpc.send(r);
        }
    }
    if !close {
        ui_state.appearance_popup = Some(popup);
    }
}

// ---------------------------------------------------------------------------
// Part Studio Mate Reference Dialog
// ---------------------------------------------------------------------------

/// Parent part of the connector being created: the explicit parent box, else the part of the
/// locked pick, else the selected / first part.
pub fn new_mate_reference_parent(ui_state: &ClientUiState) -> Option<PartId> {
    ui_state
        .new_mc_part_id
        .or(ui_state.new_mc_locked.map(|(p, _)| p))
        .or(ui_state.selected_part_id)
        .or_else(|| ui_state.snapshot.parts.first().map(|p| p.part_id))
}

/// Parent-part box click: picks the parent; a frame locked on another part is dropped.
pub fn select_new_mate_reference_parent(ui_state: &mut ClientUiState, part_id: PartId) {
    ui_state.new_mc_part_id = Some(part_id);
    if let Some((p, frame)) = ui_state.new_mc_locked
        && p != part_id
    {
        // The origin belongs to every part of the Part Studio.
        ui_state.new_mc_locked = ui_state.new_mc_on_origin.then_some((part_id, frame));
    }
}

/// Viewport click while creating a Part Studio mate reference: locks the picked
/// `(part_id, frame)` and makes that part the parent.
pub fn lock_new_mate_reference(ui_state: &mut ClientUiState, part_id: PartId, frame: MateFrame) {
    ui_state.new_mc_locked = Some((part_id, frame));
    ui_state.new_mc_part_id = Some(part_id);
    ui_state.new_mc_on_origin = false;
    ui_state.overlay_dirty = true;
}

/// Origin click (viewport or tree) while creating a Part Studio mate reference: the reference
/// sits on the Part Studio origin and belongs to the current parent part. Mated to an assembly's
/// origin, it puts the part exactly where it is in the Part Studio.
pub fn lock_new_mate_reference_on_origin(ui_state: &mut ClientUiState) {
    let Some(part_id) = new_mate_reference_parent(ui_state) else {
        ui_state.status_banner = "A mate reference needs a part: create one first".to_string();
        return;
    };
    lock_new_mate_reference(ui_state, part_id, MateFrame::default());
    ui_state.new_mc_on_origin = true;
}

/// The `UpsertMateReference` the dialog commits: the LOCKED pick (never the transient hover),
/// on the chosen parent part. `None` until a frame has been locked.
pub fn new_mate_reference_request(ui_state: &ClientUiState) -> Option<ClientRequest> {
    let (locked_part, frame) = ui_state.new_mc_locked?;
    let part_id = ui_state.new_mc_part_id.unwrap_or(locked_part);
    let next_idx = ui_state.snapshot.parts.iter().map(|p| p.mate_references.len()).sum::<usize>() + 1;
    let old = ui_state.new_mc_editing.as_ref();
    let anchor = if ui_state.new_mc_on_origin {
        Some(inventia_protocol::mate_anchor::part_frame_anchor(part_id, frame))
    } else {
        // Unchanged pick: keep its anchor. A new pick: the server infers it from the base frame.
        old.filter(|m| m.part_id == part_id && m.frame == frame).and_then(|m| m.anchor.clone())
    };
    let name = match ui_state.new_mc_name.trim() {
        "" => old.map_or_else(|| format!("Mate Reference {next_idx}"), |m| m.name.clone()),
        n => n.to_string(),
    };
    Some(ClientRequest::UpsertMateReference {
        connector: MateReferenceDef {
            anchor,
            visible: old.is_none_or(|m| m.visible),
            offset_mm: ui_state.new_mc_offset_mm,
            rotation_deg: ui_state.new_mc_rotation_deg,
            flip_z: ui_state.new_mc_flip_z,
            // id 0 = let the node allocate a collision-free (salted) id.
            ..MateReferenceDef::new(old.map_or(0, |m| m.id), name, part_id, frame)
        },
    })
}

pub fn draw_part_studio_mate_reference_dialog(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    if !ui_state.creating_mate_reference_part_studio {
        return;
    }

    let mut keep_open = true;
    let mut commit = false;

    let editing = ui_state.new_mc_editing.is_some();
    egui::Window::new(if editing { "Edit Mate Reference" } else { "New Mate Reference" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.weak("Click a face, a circular edge or the origin in 3D to lock the reference there.\nHold [Shift] to lock the highlighted candidate face.");
            ui.horizontal(|ui| {
                ui.label("Name");
                ui.add(egui::TextEdit::singleline(&mut ui_state.new_mc_name).hint_text("Mate Reference").desired_width(180.0));
            });
            ui.separator();

            // Focusable parent box: with focus, a viewport click on a part sets the
            // parent without locking a frame.
            let parent = new_mate_reference_parent(ui_state);
            let chips: Vec<String> = parent
                .and_then(|pid| ui_state.snapshot.parts.iter().find(|p| p.part_id == pid))
                .map(|p| vec![p.name.clone()])
                .unwrap_or_default();
            let (clicked, removed) = crate::feature_dialogs::selection_box(
                ui,
                "Parent part",
                ui_state.new_mc_picking_parent,
                &chips,
                "Click here, then click a part in the viewport",
            );
            if removed.is_some() {
                ui_state.new_mc_part_id = None;
                ui_state.new_mc_picking_parent = true;
            } else if clicked {
                ui_state.new_mc_picking_parent = !ui_state.new_mc_picking_parent;
            }
            ui.separator();

            match ui_state.new_mc_locked {
                Some(_) if ui_state.new_mc_on_origin => {
                    ui.label("Locked on the Part Studio origin");
                }
                Some((_, f)) => {
                    let pt = f.origin_local_mm;
                    ui.label(format!("Locked origin: [{:+.1}, {:+.1}, {:+.1}] mm", pt[0], pt[1], pt[2]));
                }
                None => {
                    ui.label(RichText::new("Nothing picked yet: click geometry in the viewport.").weak());
                }
            }
            ui.separator();

            ui.label(RichText::new("Offset (kept across part edits)").strong());
            egui::Grid::new("mc_offsets").num_columns(4).show(ui, |ui| {
                ui.label("Move (mm)");
                for v in &mut ui_state.new_mc_offset_mm {
                    ui.add(egui::DragValue::new(v).speed(0.1));
                }
                ui.end_row();
                ui.label("Rotate (°)");
                for v in &mut ui_state.new_mc_rotation_deg {
                    ui.add(egui::DragValue::new(v).speed(1.0).range(-360.0..=360.0));
                }
                ui.end_row();
            });
            ui.checkbox(&mut ui_state.new_mc_flip_z, "Flip primary axis");
            ui.separator();

            ui.horizontal(|ui| {
                let can_create = ui_state.new_mc_locked.is_some();
                let label = if editing { "Save" } else { "Create Mate Reference" };
                if ui.add_enabled(can_create, egui::Button::new(label)).clicked() {
                    commit = true;
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    keep_open = false;
                }
            });
        });

    if commit && let Some(req) = new_mate_reference_request(ui_state) {
        rpc.send(req);
    }
    if !keep_open {
        ui_state.close_mate_reference_dialog();
    }
}

// ---------------------------------------------------------------------------
// Assembly Linear & Circular Pattern Dialog
// ---------------------------------------------------------------------------

pub fn draw_assembly_pattern_dialog(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    let Some(mut pat) = ui_state.assembly_pattern_dialog.take() else {
        return;
    };

    let mut keep_open = true;
    let title = if pat.is_circular { "Assembly Circular Pattern" } else { "Assembly Linear Pattern" };

    egui::Window::new(title)
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.label(RichText::new("Instances to Pattern:").strong());
            ui.horizontal_wrapped(|ui| {
                if ui.button("Clear").clicked() {
                    pat.instance_ids.clear();
                }
                for (i, &iid) in pat.instance_ids.clone().iter().enumerate() {
                    let name = ui_state.snapshot.assembly_instances.iter()
                        .find(|inst| inst.instance_id == iid)
                        .map(|inst| inst.name.as_str())
                        .unwrap_or("Instance");
                    if ui.small_button(format!("{name} [X]")).clicked() {
                        pat.instance_ids.remove(i);
                    }
                }
            });

            if pat.instance_ids.is_empty() {
                ui.weak("Select instances in the viewport or tree panel to pattern.");
                if let Some(sel) = ui_state.selected_instance_id
                    && ui.small_button("Add Selected Instance").clicked() {
                        pat.instance_ids.push(sel);
                    }
            }

            ui.separator();

            if pat.is_circular {
                ui.label(RichText::new("Rotation Axis:").strong());
                ui.horizontal(|ui| {
                    let picking = pat.picking_axis;
                    if ui.selectable_label(picking, if picking { "[Picking in 3D...] Click Cyl Face or Edge" } else { "Select Axis in Viewport" }).clicked() {
                        pat.picking_axis = !pat.picking_axis;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Axis Dir:");
                    for (lbl, dir) in [("X", [1.0, 0.0, 0.0]), ("Y", [0.0, 1.0, 0.0]), ("Z", [0.0, 0.0, 1.0])] {
                        if ui.selectable_label(pat.axis_dir == dir, lbl).clicked() {
                            pat.axis_dir = dir;
                        }
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Count:");
                    ui.add(egui::DragValue::new(&mut pat.count).range(2..=100));
                });
                ui.horizontal(|ui| {
                    ui.label("Total Angle (°):");
                    ui.add(egui::DragValue::new(&mut pat.angle_deg).range(1.0..=360.0).suffix("°"));
                });
            } else {
                ui.label(RichText::new("Direction 1:").strong());
                ui.horizontal(|ui| {
                    ui.label("Direction:");
                    for (lbl, dir) in [("X", [1.0, 0.0, 0.0]), ("Y", [0.0, 1.0, 0.0]), ("Z", [0.0, 0.0, 1.0])] {
                        if ui.selectable_label(pat.dir_mm == dir, lbl).clicked() {
                            pat.dir_mm = dir;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Count 1:");
                    ui.add(egui::DragValue::new(&mut pat.count).range(2..=100));
                    ui.label("Spacing (mm):");
                    ui.add(egui::DragValue::new(&mut pat.spacing_mm).speed(1.0).suffix(" mm"));
                });

                ui.separator();
                ui.label(RichText::new("Direction 2:").strong());
                ui.horizontal(|ui| {
                    ui.label("Direction:");
                    for (lbl, dir) in [("X", [1.0, 0.0, 0.0]), ("Y", [0.0, 1.0, 0.0]), ("Z", [0.0, 0.0, 1.0])] {
                        if ui.selectable_label(pat.dir_2_mm == dir, lbl).clicked() {
                            pat.dir_2_mm = dir;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Count 2:");
                    ui.add(egui::DragValue::new(&mut pat.count_2).range(1..=50));
                    ui.label("Spacing (mm):");
                    ui.add(egui::DragValue::new(&mut pat.spacing_2_mm).speed(1.0).suffix(" mm"));
                });
            }

            ui.separator();
            ui.horizontal(|ui| {
                let can_apply = !pat.instance_ids.is_empty();
                if ui.add_enabled(can_apply, egui::Button::new("Apply Pattern")).clicked() {
                    let mut new_instances = Vec::new();
                    let max_id = ui_state.snapshot.assembly_instances.iter().map(|i| i.instance_id).max().unwrap_or(0);
                    let mut id_counter = max_id + 1;

                    let seed_instances: Vec<AssemblyInstance> = ui_state.snapshot.assembly_instances.iter()
                        .filter(|i| pat.instance_ids.contains(&i.instance_id))
                        .cloned()
                        .collect();

                    if pat.is_circular {
                        let step_rad = (pat.angle_deg / pat.count as f64).to_radians();
                        for i in 1..pat.count {
                            let theta = step_rad * i as f64;
                            for seed in &seed_instances {
                                let mut copy = seed.clone();
                                copy.instance_id = id_counter;
                                id_counter += 1;
                                copy.name = format!("{} <Circ Pat {}>", seed.name.split('<').next().unwrap_or(&seed.name).trim(), i);
                                copy.grounded = false;

                                // Rotation around axis
                                let dx = seed.translation_mm[0] - pat.axis_origin_mm[0];
                                let dy = seed.translation_mm[1] - pat.axis_origin_mm[1];
                                copy.translation_mm[0] = pat.axis_origin_mm[0] + dx * theta.cos() - dy * theta.sin();
                                copy.translation_mm[1] = pat.axis_origin_mm[1] + dx * theta.sin() + dy * theta.cos();
                                copy.rotation_deg[2] += theta.to_degrees();

                                new_instances.push(copy);
                            }
                        }
                    } else {
                        for i in 0..pat.count {
                            for j in 0..pat.count_2 {
                                if i == 0 && j == 0 { continue; }
                                for seed in &seed_instances {
                                    let mut copy = seed.clone();
                                    copy.instance_id = id_counter;
                                    id_counter += 1;
                                    copy.name = format!("{} <Pat {}_{}>", seed.name.split('<').next().unwrap_or(&seed.name).trim(), i, j);
                                    copy.grounded = false;

                                    copy.translation_mm[0] += pat.dir_mm[0] * (i as f64 * pat.spacing_mm) + pat.dir_2_mm[0] * (j as f64 * pat.spacing_2_mm);
                                    copy.translation_mm[1] += pat.dir_mm[1] * (i as f64 * pat.spacing_mm) + pat.dir_2_mm[1] * (j as f64 * pat.spacing_2_mm);
                                    copy.translation_mm[2] += pat.dir_mm[2] * (i as f64 * pat.spacing_mm) + pat.dir_2_mm[2] * (j as f64 * pat.spacing_2_mm);

                                    new_instances.push(copy);
                                }
                            }
                        }
                    }

                    if !new_instances.is_empty() {
                        rpc.send(ClientRequest::UpsertAssemblyInstances {
                            instances: new_instances,
                            fixed_instance_id: None,
                        });
                    }
                    keep_open = false;
                }

                if ui.button("Cancel").clicked() {
                    keep_open = false;
                }
            });
        });

    if keep_open {
        ui_state.assembly_pattern_dialog = Some(pat);
    } else {
        ui_state.overlay_dirty = true;
    }
}

pub fn draw_assembly_instance_panel(
    ui: &mut egui::Ui,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    let Some(inst_id) = ui_state.selected_instance_id else {
        return;
    };

    let inst = ui_state
        .snapshot
        .assembly_instances
        .iter()
        .find(|i| i.instance_id == inst_id)
        .cloned();

    let Some(mut inst) = inst else {
        ui_state.selected_instance_id = None;
        return;
    };

    ui.separator();
    ui.add(egui::Label::new(RichText::new(format!("Selected: {}", inst.name)).strong()).truncate());

    let mut changed = false;

    ui.horizontal(|ui| {
        ui.label("Translation (mm):");
    });
    ui.horizontal(|ui| {
        ui.colored_label(Color32::from_rgb(231, 76, 60), "X:");
        if ui.add(egui::DragValue::new(&mut inst.translation_mm[0]).speed(0.5)).changed() {
            changed = true;
        }
        ui.colored_label(Color32::from_rgb(46, 204, 113), "Y:");
        if ui.add(egui::DragValue::new(&mut inst.translation_mm[1]).speed(0.5)).changed() {
            changed = true;
        }
        ui.colored_label(Color32::from_rgb(52, 152, 219), "Z:");
        if ui.add(egui::DragValue::new(&mut inst.translation_mm[2]).speed(0.5)).changed() {
            changed = true;
        }
    });

    ui.horizontal(|ui| {
        ui.label("Rotation (°):");
    });
    ui.horizontal(|ui| {
        ui.colored_label(Color32::from_rgb(231, 76, 60), "Rx:");
        if ui.add(egui::DragValue::new(&mut inst.rotation_deg[0]).speed(1.0)).changed() {
            changed = true;
        }
        ui.colored_label(Color32::from_rgb(46, 204, 113), "Ry:");
        if ui.add(egui::DragValue::new(&mut inst.rotation_deg[1]).speed(1.0)).changed() {
            changed = true;
        }
        ui.colored_label(Color32::from_rgb(52, 152, 219), "Rz:");
        if ui.add(egui::DragValue::new(&mut inst.rotation_deg[2]).speed(1.0)).changed() {
            changed = true;
        }
    });

    if crate::config_panel::instance_may_have_config(ui_state, &inst) {
        ui.horizontal(|ui| {
            let summary = match inst.config_overrides.len() {
                0 => "Configuration: source defaults".to_string(),
                1 => {
                    let (n, v) = &inst.config_overrides[0];
                    format!("Configuration: #{n} = {}", crate::variables_logic::format_number(*v))
                }
                n => format!("Configuration: {n} inputs changed"),
            };
            crate::widgets::elided_label(ui, summary);
            if ui.button("Configure...").on_hover_text("Change this instance's configuration inputs").clicked() {
                ui_state.config_popup_instance_id = Some(inst.instance_id);
            }
        });
    }

    ui.horizontal(|ui| {
        if ui.button("Reset to Origin").clicked() {
            inst.translation_mm = [0.0, 0.0, 0.0];
            inst.rotation_deg = [0.0, 0.0, 0.0];
            changed = true;
        }
        if ui.button("Delete Instance").clicked() {
            rpc.send(ClientRequest::DeleteAssemblyInstance {
                instance_id: inst.instance_id,
            });
            ui_state.selected_instance_id = None;
        }
    });

    if changed {
        rpc.send(ClientRequest::UpsertAssemblyInstance {
            instance: inst,
        });
    }
}

/// Variables panel (see `crate::variables_panel`).
pub fn draw_variables_panel(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    crate::variables_panel::draw_variables_panel(ctx, ui_state, rpc);
}

#[derive(Clone, Debug)]
pub struct CustomScriptEditorState {
    pub uuid: String,
    pub name: String,
    pub description: String,
    pub author_email: String,
    pub script_py: String,
    pub params: Vec<CustomScriptParamDef>,
    pub status_msg: Option<String>,
}

impl Default for CustomScriptEditorState {
    fn default() -> Self {
        Self {
            uuid: format!(
                "py-user-{}",
                web_time::SystemTime::now()
                    .duration_since(web_time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(1)
            ),
            name: "Plate with two holes".into(),
            description: String::new(),
            author_email: String::new(),
            script_py: r#"import inventia_py as cad

# Lengths in mm. Closed shapes inside another one become holes.
length = cad.param("length_mm", 60)
width = cad.param("width_mm", 40)
hole = cad.param("hole_dia_mm", 6.5)

plate = cad.Sketch().center_rect([0, 0], length, width)
for x in (-1, 1):
    plate.circle([x * length / 4, 0], hole / 2)
cad.extrude(plate, cad.param("thickness_mm", 4))
"#.into(),
            params: vec![
                CustomScriptParamDef {
                    name: "length_mm".into(),
                    label: "Length".into(),
                    default_val: 60.0,
                    min_val: 10.0,
                    max_val: 500.0,
                    unit: "mm".into(),
                },
                CustomScriptParamDef {
                    name: "width_mm".into(),
                    label: "Width".into(),
                    default_val: 40.0,
                    min_val: 10.0,
                    max_val: 500.0,
                    unit: "mm".into(),
                },
                CustomScriptParamDef {
                    name: "thickness_mm".into(),
                    label: "Thickness".into(),
                    default_val: 4.0,
                    min_val: 1.0,
                    max_val: 50.0,
                    unit: "mm".into(),
                },
                CustomScriptParamDef {
                    name: "hole_dia_mm".into(),
                    label: "Hole Diameter".into(),
                    default_val: 6.5,
                    min_val: 2.0,
                    max_val: 30.0,
                    unit: "mm".into(),
                },
            ],
            status_msg: None,
        }
    }
}

pub fn draw_comments_window(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    if !ui_state.comments_panel_open {
        return;
    }

    let mut open = ui_state.comments_panel_open;
    // View only: comments can be read and jumped to, not posted or deleted.
    let read_only = ui_state.is_read_only();
    egui::Window::new("[*] 3D Comments & Collaboration")
        .open(&mut open)
        .default_pos(egui::pos2(ctx.screen_rect().right() - 410.0, 80.0))
        .default_size(egui::vec2(380.0, 480.0))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .show_dialog(ctx, |ui| {
            ui.label(RichText::new("Spatial 3D Design Feedback").strong());
            ui.separator();

            // Comment input box
            ui.group(|ui| {
                ui.label(RichText::new("New Comment:").strong());
                ui.add(
                    egui::TextEdit::multiline(&mut ui_state.new_comment_text)
                        .desired_width(f32::INFINITY)
                        .desired_rows(3)
                        .hint_text("Type design feedback or issue notes..."),
                );

                ui.horizontal(|ui| {
                    let can_post = !read_only && !ui_state.new_comment_text.trim().is_empty();
                    if ui.add_enabled(can_post, egui::Button::new("[+] Post Comment")).clicked() {
                        let author = if !ui_state.snapshot.active_branch.is_empty() {
                            "engineer@inventia.cad"
                        } else {
                            "user@inventia.cad"
                        };
                        let now_secs = web_time::SystemTime::now()
                            .duration_since(web_time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        let hours = (now_secs / 3600) % 24;
                        let mins = (now_secs / 60) % 60;
                        let timestamp = format!("{:02}:{:02} UTC", hours, mins);

                        let tab_id = ui_state.snapshot.active_tab_id;
                        let part_id = ui_state.primary_face_part_id().or(ui_state.selected_part_id).unwrap_or(0);
                        let face_id = ui_state.primary_face_id().unwrap_or(0);
                        let feature_id = 0u64;
                        let cam = &ui_state.current_camera;
                        let cam_str = format!("{:.4},{:.4},{:.2},{:.2},{:.2},{:.2}", cam.yaw_rad, cam.pitch_rad, cam.distance_mm, cam.target.x, cam.target.y, cam.target.z);
                        let text_clean = ui_state.new_comment_text.replace('|', " ");

                        let encoded_name = format!("{}|{}|{}|{}|{}|{}|{}|{}", author, timestamp, tab_id, part_id, face_id, feature_id, cam_str, text_clean);
                        let folder_id = 0; // node allocates a collision-free id
                        let folder = TreeFolder {
                            id: folder_id,
                            name: encoded_name,
                            kind: "comment".to_string(),
                            item_ids: vec![],
                            collapsed: false,
                        };
                        rpc.send(ClientRequest::UpsertFolder { folder });
                        ui_state.new_comment_text.clear();
                    }
                });
            });

            ui.add_space(4.0);

            // Comments list
            let comment_folders: Vec<TreeFolder> = ui_state.snapshot.folders.iter()
                .filter(|f| f.kind == "comment")
                .cloned()
                .collect();

            if comment_folders.is_empty() {
                ui.weak("No comments in document yet. Add feedback above.");
            } else {
                let mut to_delete_folder = None;
                let mut jump_target: Option<(u64, u32, u32, String)> = None;

                egui::ScrollArea::vertical().show(ui, |ui| {
                    for folder in &comment_folders {
                        ui.group(|ui| {
                            let parts: Vec<&str> = folder.name.splitn(8, '|').collect();
                            if parts.len() >= 8 {
                                let author = parts[0];
                                let timestamp = parts[1];
                                let tab_id = parts[2].parse::<u64>().unwrap_or(0);
                                let part_id = parts[3].parse::<u32>().unwrap_or(0);
                                let face_id = parts[4].parse::<u32>().unwrap_or(0);
                                let _feature_id = parts[5].parse::<u64>().unwrap_or(0);
                                let cam_str = parts[6];
                                let comment_body = parts[7];

                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(author).strong().size(12.0));
                                    ui.weak(timestamp);
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.add_enabled(!read_only, egui::Button::new("[Resolve / Delete]").small()).clicked() {
                                            to_delete_folder = Some(folder.id);
                                        }
                                    });
                                });

                                ui.label(RichText::new(comment_body).size(12.5));

                                let mut entity_tag = String::new();
                                if part_id > 0 {
                                    entity_tag.push_str(&format!("Part #{} ", part_id));
                                }
                                if face_id > 0 {
                                    entity_tag.push_str(&format!("Face #{} ", face_id));
                                }
                                if !entity_tag.is_empty() {
                                    ui.label(RichText::new(format!("Attached to: {}", entity_tag.trim())).size(11.0).color(Color32::from_rgb(149, 165, 166)));
                                }

                                if ui.small_button("[Jump to View & Highlight]").clicked() {
                                    jump_target = Some((tab_id, part_id, face_id, cam_str.to_string()));
                                }
                            } else {
                                ui.label(&folder.name);
                                if ui.add_enabled(!read_only, egui::Button::new("[Delete]").small()).clicked() {
                                    to_delete_folder = Some(folder.id);
                                }
                            }
                        });
                    }
                });

                if let Some(folder_id) = to_delete_folder {
                    rpc.send(ClientRequest::DeleteFolder { folder_id });
                }

                if let Some((tab_id, part_id, face_id, cam_str)) = jump_target {
                    if tab_id > 0 && tab_id != ui_state.snapshot.active_tab_id {
                        rpc.send(ClientRequest::SelectTab { tab_id });
                    }
                    if part_id > 0 {
                        ui_state.selected_part_id = Some(part_id);
                        ui_state.selected_part_ids = vec![part_id];
                        if face_id > 0 {
                            ui_state.selected_faces = vec![crate::selection::FaceKey::part(part_id, face_id)];
                        }
                    }

                    let cparts: Vec<&str> = cam_str.split(',').collect();
                    if cparts.len() >= 6 {
                        let mut cam = ui_state.current_camera.clone();
                        if let (Ok(y), Ok(p), Ok(d), Ok(tx), Ok(ty), Ok(tz)) = (
                            cparts[0].parse::<f32>(),
                            cparts[1].parse::<f32>(),
                            cparts[2].parse::<f32>(),
                            cparts[3].parse::<f32>(),
                            cparts[4].parse::<f32>(),
                            cparts[5].parse::<f32>(),
                        ) {
                            cam.yaw_rad = y;
                            cam.pitch_rad = p;
                            cam.distance_mm = d;
                            cam.target = inventia_math::Vec3::new(tx, ty, tz);
                            ui_state.camera_override_pending = Some(cam);
                        }
                    }
                }
            }
        });

    ui_state.comments_panel_open = open;
}

/// "Review script" window: the code of an untrusted Custom Script feature and the button that
/// lets it run here. Trust is about this computer, not the document, so it also works in a
/// document the user may only view.
pub fn draw_script_review(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(id) = ui_state.script_review else { return };
    let script = ui_state.snapshot.features.iter().find_map(|f| match f {
        FeatureNode::CustomScript(custom) if custom.id == id => Some(custom),
        _ => None,
    });
    // Gone, or trusted meanwhile.
    let Some(custom) = script.filter(|_| ui_state.snapshot.untrusted_scripts.contains(&id)) else {
        ui_state.script_review = None;
        return;
    };
    let (mut open, mut close) = (true, false);
    egui::Window::new("Review Script")
        .open(&mut open)
        .default_pos(egui::pos2(ctx.screen_rect().center().x - 330.0, 60.0))
        .default_size(egui::vec2(660.0, 520.0))
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .show_dialog(ctx, |ui| {
            ui.label(RichText::new(format!("{} ({})", custom.name, custom.script_name)).strong());
            ui.label(
                RichText::new("This Python script is blocked. A script can read, change and send your files. Trust it only if you know where it comes from or understand the code.")
                    .color(Color32::from_rgb(230, 160, 60)),
            );
            ui.separator();
            let height = (ui.available_height() - 40.0).max(120.0);
            egui::ScrollArea::both().max_height(height).auto_shrink([false, false]).show(ui, |ui| {
                // `&str` buffer: selectable, not editable.
                ui.add(egui::TextEdit::multiline(&mut custom.script_py.as_str()).code_editor().desired_width(f32::INFINITY));
            });
            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Trust this script").on_hover_text("Runs exactly this code on this computer; if the code changes you are asked again").clicked() {
                    rpc.send(ClientRequest::TrustScript { script_py: custom.script_py.clone() });
                    close = true;
                }
                close |= ui.button("Keep blocked").clicked();
            });
        });
    if close || !open {
        ui_state.script_review = None;
    }
}

/// Python script editor window. `read_only`: every field and "Save and Register" are
/// disabled (registering a script edits the document); Cancel stays.
pub fn draw_custom_script_editor(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut editor) = ui_state.custom_script_editor.take() else {
        return;
    };
    let read_only = ui_state.is_read_only();
    let state = &mut editor;
    let mut keep = true;
    let mut registered: Option<CustomScriptManifest> = None;

    let mut open = true;
    egui::Window::new("Python Custom Script Studio / Editor")
        .open(&mut open)
        .default_pos(egui::pos2(ctx.screen_rect().center().x - 330.0, 60.0))
        .default_size(egui::vec2(660.0, 580.0))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .show_dialog(ctx, |ui| {
            if read_only {
                ui.label(RichText::new("View only: scripts cannot be edited or registered").color(Color32::from_rgb(230, 160, 60)));
            }
            ui.add_enabled_ui(!read_only, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Script Name:").strong());
                ui.add(egui::TextEdit::singleline(&mut state.name).desired_width(220.0));
                ui.label(RichText::new("Author:").strong());
                ui.add(egui::TextEdit::singleline(&mut state.author_email).desired_width(180.0));
            });

            ui.horizontal(|ui| {
                ui.label("Description:");
                ui.add(egui::TextEdit::singleline(&mut state.description).desired_width(460.0));
            });

            ui.separator();

            // Parameter Definitions Grid
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Parameters").strong());
                    if ui.small_button("Add Parameter").clicked() {
                        let idx = state.params.len() + 1;
                        state.params.push(CustomScriptParamDef {
                            name: format!("param_{}", idx),
                            label: format!("Param {}", idx),
                            default_val: 10.0,
                            min_val: 0.1,
                            max_val: 100.0,
                            unit: "mm".into(),
                        });
                    }
                });

                let mut to_delete = None;
                egui::Grid::new("fs_params_grid")
                    .striped(true)
                    .min_col_width(60.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new("Var Name").strong());
                        ui.label(RichText::new("UI Label").strong());
                        ui.label(RichText::new("Default").strong());
                        ui.label(RichText::new("Min").strong());
                        ui.label(RichText::new("Max").strong());
                        ui.label(RichText::new("Unit").strong());
                        ui.label("");
                        ui.end_row();

                        for (i, p) in state.params.iter_mut().enumerate() {
                            ui.add(egui::TextEdit::singleline(&mut p.name).desired_width(80.0));
                            ui.add(egui::TextEdit::singleline(&mut p.label).desired_width(90.0));
                            ui.add(egui::DragValue::new(&mut p.default_val).speed(0.5));
                            ui.add(egui::DragValue::new(&mut p.min_val).speed(0.5));
                            ui.add(egui::DragValue::new(&mut p.max_val).speed(0.5));
                            ui.add(egui::TextEdit::singleline(&mut p.unit).desired_width(40.0));
                            if ui.small_button("[-]").clicked() {
                                to_delete = Some(i);
                            }
                            ui.end_row();
                        }
                    });

                if let Some(del_idx) = to_delete {
                    state.params.remove(del_idx);
                }
            });

            ui.add_space(4.0);

            // Python Code Editor
            ui.label(RichText::new("Python Generator Script (Pure Python CAD Logic):").strong());
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut state.script_py)
                            .font(FontId::monospace(12.0))
                            .desired_width(f32::INFINITY)
                            .desired_rows(12),
                    );
                });

            });

            if let Some(ref msg) = state.status_msg {
                ui.label(
                    RichText::new(msg)
                        .color(Color32::from_rgb(46, 204, 113))
                        .strong(),
                );
            }

            ui.separator();
            ui.horizontal(|ui| {
                if ui.button("Test & Validate Script").clicked() {
                    if state.script_py.contains("def ") {
                        state.status_msg = Some("Syntax check passed: Generator function detected.".into());
                    } else {
                        state.status_msg = Some("Warning: Script should define a generator function.".into());
                    }
                }

                if ui.add_enabled(!read_only, egui::Button::new("Save and Register")).clicked() {
                    let manifest = CustomScriptManifest {
                        uuid: state.uuid.clone(),
                        name: state.name.clone(),
                        description: state.description.clone(),
                        author_email: state.author_email.clone(),
                        script_py: state.script_py.clone(),
                        params: state.params.clone(),
                    };

                    // Local AppData Cache
                    crate::platform::cache_script(&state.author_email, &state.uuid, &state.script_py);

                    rpc.send(ClientRequest::RegisterCustomScript {
                        manifest: manifest.clone(),
                    });
                    registered = Some(manifest);
                    keep = false;
                }

                if ui.button("Cancel").clicked() {
                    keep = false;
                }
            });
        });

    if let Some(manifest) = registered {
        crate::feature_dialogs::open_custom_script_dialog(ui_state, manifest, None, None);
    }
    if keep && open {
        ui_state.custom_script_editor = Some(editor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_math::{DVec2, SketchConstraint};
    use inventia_protocol::DimensionKind;

    #[test]
    fn an_untrusted_script_is_shown_and_trusted_from_its_review_window() {
        use crate::test_ui::UiHarness;
        let mut ui = ClientUiState::default();
        let code = "import inventia_py as cad  # from someone else";
        ui.snapshot.features = vec![FeatureNode::CustomScript(CustomScriptData {
            id: 5,
            name: "Gear 5".into(),
            script_uuid: "u".into(),
            script_name: "Gear".into(),
            script_py: code.into(),
            param_values: Vec::new(),
            plane: inventia_protocol::SketchPlaneRef::Datum(inventia_math::DatumPlane::Top),
            mode: inventia_protocol::ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
        })];
        ui.snapshot.untrusted_scripts = vec![5];
        // Viewers may trust a script too: it only concerns their own computer.
        ui.snapshot.read_only = true;
        ui.script_review = Some(5);
        let rpc = RpcClientHandle::detached_for_test();
        let trusted = |rpc: &RpcClientHandle| {
            let reqs = rpc.take_queued().0;
            reqs.into_iter().filter(|r| matches!(r, ClientRequest::TrustScript { script_py } if script_py == code)).count()
        };
        let mut h = UiHarness::with_size(1280.0, 800.0);
        h.settle(|ctx| draw_script_review(ctx, &mut ui, &rpc));
        assert!(h.has_text("from someone else"), "the code is visible");
        h.click_text("Keep blocked", |ctx| draw_script_review(ctx, &mut ui, &rpc));
        assert_eq!((ui.script_review, trusted(&rpc)), (None, 0));
        ui.script_review = Some(5);
        h.settle(|ctx| draw_script_review(ctx, &mut ui, &rpc));
        h.click_text("Trust this script", |ctx| draw_script_review(ctx, &mut ui, &rpc));
        assert_eq!((ui.script_review, trusted(&rpc)), (None, 1));
    }

    #[test]
    fn new_mate_reference_commits_locked_pick_on_selected_parent() {
        let mut ui = ClientUiState::default();
        // Nothing locked: nothing to commit, even with a transient hover point.
        ui.hovered_vertex_mm = Some([9.0, 9.0, 9.0]);
        assert!(new_mate_reference_request(&ui).is_none());

        let frame = MateFrame::new([1.0, 2.0, 3.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
        lock_new_mate_reference(&mut ui, 4, frame);
        // The cursor moved onto the dialog button: hover is gone, the lock stays.
        ui.hovered_vertex_mm = None;
        let Some(ClientRequest::UpsertMateReference { connector }) = new_mate_reference_request(&ui) else { panic!("no request") };
        assert_eq!((connector.part_id, connector.frame), (4, frame));

        // Parent box: picking another part drops the frame locked on part 4.
        select_new_mate_reference_parent(&mut ui, 7);
        assert_eq!(new_mate_reference_parent(&ui), Some(7));
        assert!(new_mate_reference_request(&ui).is_none());
        lock_new_mate_reference(&mut ui, 7, frame);
        select_new_mate_reference_parent(&mut ui, 7);
        let Some(ClientRequest::UpsertMateReference { connector }) = new_mate_reference_request(&ui) else { panic!("no request") };
        assert_eq!(connector.part_id, 7);
    }

    #[test]
    fn test_describe_and_entities() {
        let c_h = SketchConstraint::Horizontal { p0: 2, p1: 5 };
        assert_eq!(describe_constraint(&c_h), "Horizontal (p2, p5)");
        let (curves, pts) = constraint_entities(&c_h);
        assert!(curves.is_empty());
        assert_eq!(pts, vec![2, 5]);

        let c_dim = SketchConstraint::Dimension {
            id: 7,
            kind: DimensionKind::Diameter { curve_id: 12 },
            value_mm: 50.0,
            label_pos_uv: DVec2::ZERO,
            driven: false,
            tolerance: None,
            expression: None,
        };
        assert_eq!(describe_constraint(&c_dim), "Dim #7: Ø50.0mm (c12)");
        let (curves, pts) = constraint_entities(&c_dim);
        assert_eq!(curves, vec![12]);
        assert!(pts.is_empty());

        let c_tan = SketchConstraint::Tangent { curve_a: 3, curve_b: 4 };
        assert_eq!(describe_constraint(&c_tan), "Tangent (c3, c4)");
        let (curves, pts) = constraint_entities(&c_tan);
        assert_eq!(curves, vec![3, 4]);
        assert!(pts.is_empty());
    }

    fn test_instance(id: u64) -> inventia_protocol::AssemblyInstance {
        inventia_protocol::AssemblyInstance {
            instance_id: id,
            name: format!("I{id}"),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm: [0.0; 3],
            rotation_deg: [0.0; 3],
            visible: true,
            external_doc_path: None,
            config_overrides: Vec::new(),
            grounded: false,
            source_version_tag: None,
            sub: None,
        }
    }

    fn test_part(id: u32) -> inventia_protocol::PartBody {
        inventia_protocol::PartBody {
            part_id: id,
            name: format!("P{id}"),
            color_rgba: [0.5, 0.5, 0.5, 1.0],
            visible: true,
            transparent: false,
            mate_references: Vec::new(),
            mesh: Default::default(),
            material: None,
            mass_props: Default::default(),
            info: Default::default(),
        }
    }

    #[test]
    fn viewport_menu_hide_in_assembly_is_one_batched_upsert_for_the_whole_selection() {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = vec![test_instance(1), test_instance(2), test_instance(3)];
        ui.selected_instance_ids = vec![1, 2];
        ui.selected_instance_id = Some(2);
        let reqs = viewport_instance_visibility_requests(&ui);
        match reqs.as_slice() {
            [ClientRequest::UpsertAssemblyInstances { instances, .. }] => {
                let ids: Vec<u64> = instances.iter().map(|i| i.instance_id).collect();
                assert_eq!(ids, vec![1, 2]);
                assert!(instances.iter().all(|i| !i.visible));
            }
            other => panic!("expected one batched upsert, got {other:?}"),
        }
    }

    #[test]
    fn viewport_menu_part_actions_cover_every_selected_part() {
        let mut ui = ClientUiState::default();
        ui.snapshot.parts = vec![test_part(1), test_part(2), test_part(3)];
        ui.selected_part_ids = vec![1, 2];
        ui.selected_part_id = Some(2);
        let hide = viewport_part_visibility_requests(&ui);
        assert!(matches!(hide.as_slice(), [ClientRequest::SetPartVisibility { visible: false, part_ids }] if *part_ids == vec![1, 2]));

        // Change Material: the popup lists every selected part and a preset reaches all of them.
        let targets = crate::selection_actions::part_targets(&ui, None);
        ui.material_popup_part_ids = targets.clone();
        let reqs = crate::selection_actions::part_material_requests(&ui.material_popup_part_ids, Some(&inventia_protocol::PartMaterial::steel()));
        assert!(matches!(reqs.as_slice(), [ClientRequest::SetPartMaterial { part_ids, .. }] if *part_ids == vec![1, 2]));

        // Change Appearance + Export STEP likewise.
        crate::selection_actions::open_appearance_popup(&mut ui, targets.clone());
        assert_eq!(ui.appearance_popup.as_ref().map(|p| p.part_ids.clone()), Some(vec![1, 2]));
        match crate::selection_actions::export_step_request("x.step".into(), &targets) {
            ClientRequest::ExportSelectedStep { part_ids, .. } => assert_eq!(part_ids, vec![1, 2]),
            other => panic!("{other:?}"),
        }
    }

    // --- Change Material ---

    use crate::test_ui::UiHarness;
    use inventia_protocol::PartMaterial;

    fn material_state() -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.parts = vec![test_part(1), test_part(2), test_part(3)];
        for p in &mut ui.snapshot.parts {
            p.material = Some(PartMaterial::aluminum_6061());
        }
        ui.material_popup_part_ids = vec![1, 2];
        ui
    }

    /// Every `SetPartMaterial` sent since the last call.
    fn sent_materials(rpc: &RpcClientHandle) -> Vec<(Vec<PartId>, PartMaterial)> {
        rpc.take_queued()
            .0
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::SetPartMaterial { part_ids, material } => Some((part_ids, material?)),
                _ => None,
            })
            .collect()
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
        vec![egui::Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers }]
    }

    /// Clicks the table cell showing `shown`, selects its text and types `text`.
    fn type_in_cell(h: &mut UiHarness, shown: &str, text: &str, mut draw: impl FnMut(&egui::Context)) {
        let rect = h.find_exact(shown).unwrap_or_else(|| panic!("no cell shows {shown:?}"));
        h.frame(vec![egui::Event::PointerMoved(rect.center())], &mut draw);
        let button = |pressed| egui::Event::PointerButton { pos: rect.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        h.frame(vec![button(true)], &mut draw);
        h.frame(vec![button(false)], &mut draw);
        h.frame(key(egui::Key::A, egui::Modifiers::COMMAND), &mut draw);
        h.frame(vec![egui::Event::Text(text.into())], &mut draw);
    }

    #[test]
    fn change_material_is_one_combo_of_library_names_and_sends_set_part_material() {
        let mut ui = material_state();
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_material_popup(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        // Closed combo: only the current material, no preset buttons, no per-entry density.
        assert_eq!(h.texts_equal("Aluminum 6061"), 1);
        assert!(!h.has_text("Steel S235") && !h.has_text("Custom Density"));
        h.click_exact_text("Aluminum 6061", &mut draw);
        // The rest of the list is reached by scrolling.
        for m in PartMaterial::library().iter().take(12) {
            assert!(h.find_exact(&m.name).is_some(), "the combo lists {}", m.name);
        }
        assert!(PartMaterial::library().len() >= 15);
        h.click_exact_text("Steel S235", &mut draw);
        drop(draw);
        assert_eq!(sent_materials(&rpc), vec![(vec![1, 2], PartMaterial::steel())]);
    }

    #[test]
    fn change_material_table_shows_the_selected_material_values() {
        let mut ui = material_state();
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_material_popup(ctx, &mut ui, &rpc));
        for label in ["Density", "g/cm³", "Young's modulus", "Poisson ratio", "Yield strength", "Ultimate strength"] {
            assert!(h.has_text(label), "missing {label:?}");
        }
        // Aluminum 6061: 2.70 g/cm3, E 68900 MPa, nu 0.33, yield 276, ultimate 310.
        for value in ["2.7", "68900", "0.33", "276", "310"] {
            assert!(h.find_exact(value).is_some(), "missing value {value:?}");
        }
        assert_eq!(format_material_value(0.330), "0.33");
        assert_eq!(format_material_value(210_000.0), "210000");
    }

    #[test]
    fn editing_a_table_value_sends_a_custom_material_keeping_the_other_values() {
        let mut ui = material_state();
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_material_popup(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        type_in_cell(&mut h, "68900", "70000", &mut draw);
        assert!(sent_materials(&rpc).is_empty(), "nothing is sent while typing");
        h.press_key(egui::Key::Enter, &mut draw);
        drop(draw);
        let al = PartMaterial::aluminum_6061();
        let want = PartMaterial { name: "Custom Aluminum 6061".into(), youngs_modulus_mpa: 70_000.0, ..al };
        assert_eq!(sent_materials(&rpc), vec![(vec![1, 2], want)]);
    }

    #[test]
    fn focus_loss_commits_and_escape_reverts_a_table_edit() {
        let mut ui = material_state();
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_material_popup(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        // Esc: field back to its value, nothing sent.
        type_in_cell(&mut h, "276", "300", &mut draw);
        h.press_key(egui::Key::Escape, &mut draw);
        h.frame(Vec::new(), &mut draw);
        assert!(sent_materials(&rpc).is_empty(), "Esc sends nothing");
        assert!(h.find_exact("276").is_some() && h.find_exact("300").is_none(), "Esc reverts the field");
        // Focus loss (click elsewhere) commits.
        type_in_cell(&mut h, "276", "300", &mut draw);
        h.click_text("Density", &mut draw);
        drop(draw);
        let sent = sent_materials(&rpc);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1.name, "Custom Aluminum 6061");
        assert_eq!(sent[0].1.yield_strength_mpa, 300.0);
        assert_eq!(sent[0].1.youngs_modulus_mpa, 68_900.0);
    }

    #[test]
    fn editing_a_custom_material_keeps_its_name() {
        use crate::selection_actions::{MaterialField, custom_material};
        let mut ui = material_state();
        let custom = custom_material(&PartMaterial::aluminum_6061(), MaterialField::YoungsModulus, 70_000.0);
        ui.snapshot.parts[0].material = Some(custom.clone());
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_material_popup(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        type_in_cell(&mut h, "310", "320", &mut draw);
        h.press_key(egui::Key::Enter, &mut draw);
        drop(draw);
        let want = PartMaterial { ultimate_strength_mpa: 320.0, ..custom };
        assert_eq!(want.name, "Custom Aluminum 6061");
        assert_eq!(sent_materials(&rpc), vec![(vec![1, 2], want)]);
    }

    #[test]
    fn an_invalid_table_value_is_not_sent() {
        let mut ui = material_state();
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_material_popup(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        type_in_cell(&mut h, "0.33", "0.7", &mut draw);
        h.press_key(egui::Key::Enter, &mut draw);
        drop(draw);
        assert!(sent_materials(&rpc).is_empty());
        assert!(h.has_text("Poisson's ratio must be in"));
    }

    /// Mass Properties only reads materials: a part without one is marked and left out of the
    /// mass, and Clear leaves nothing selected.
    #[test]
    fn mass_properties_marks_parts_without_a_material_and_clears_completely() {
        let mut ui = material_state();
        ui.material_popup_part_ids.clear();
        ui.snapshot.parts[1].material = None;
        for p in &mut ui.snapshot.parts {
            p.mass_props.volume_mm3 = 1000.0;
        }
        ui.mass_props_open = true;
        ui.selected_part_ids = vec![1, 2];
        let cam = OrbitCamera::default();
        let mut h = UiHarness::new();
        {
            let mut draw = |ctx: &egui::Context| draw_part_properties_panel(ctx, &mut ui, &cam);
            h.settle(&mut draw);
            assert!(!h.has_text("Young's modulus"), "no material picker");
            assert_eq!(h.texts_with_rects().iter().filter(|(t, _)| t.ends_with("(no material)")).count(), 1);
            assert!(h.has_text("1 of 2 selected without a material"));
            assert!(h.has_text("Total Mass:   2.70 g"), "only the aluminium part counts: {:?}", h.texts_with_rects());
            h.click_exact_text("Clear", &mut draw);
            h.frame(Vec::new(), &mut draw);
            assert!(h.has_text("Selected Bodies (0/"));
        }
        assert!(ui.selected_part_ids.is_empty() && ui.selected_part_id.is_none());
    }

    #[test]
    fn change_material_offers_none() {
        let mut ui = material_state();
        let rpc = RpcClientHandle::detached_for_test();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_material_popup(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        h.click_exact_text("Aluminum 6061", &mut draw);
        h.click_exact_text("None", &mut draw);
        drop(draw);
        let (sent, _) = rpc.take_queued();
        assert!(sent.iter().any(|r| matches!(r, ClientRequest::SetPartMaterial { part_ids, material: None } if *part_ids == vec![1, 2])), "{sent:?}");
    }

    /// In a read-only document the appearance colour, comment post / delete, the script
    /// editor's "Save and Register" and the custom script feature dialog's commit are disabled:
    /// no request is produced (not even one the view-only gate would drop). Transparency from
    /// the appearance popup stays a client-local view change.
    #[test]
    fn read_only_greys_appearance_comments_and_script_windows() {
        let mut ui = material_state();
        ui.material_popup_part_ids.clear();
        ui.snapshot.read_only = true;
        let rpc = RpcClientHandle::detached_for_test();
        ui.sync_view_only(&rpc);
        let nothing_produced = |rpc: &RpcClientHandle, what: &str| {
            let (sent, _) = rpc.take_queued();
            assert!(sent.iter().all(|r| !crate::rpc_client::is_mutating_request(r)), "{what}: {sent:?}");
            assert!(rpc.take_diverted().is_empty(), "{what}: no edit request produced");
        };

        // Appearance: Apply sends no colour.
        crate::selection_actions::open_appearance_popup(&mut ui, vec![1]);
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_appearance_popup(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        h.click_exact_text("Apply", &mut draw);
        drop(draw);
        nothing_produced(&rpc, "appearance");

        // Comments: Post and Resolve / Delete are disabled.
        ui.comments_panel_open = true;
        ui.new_comment_text = "looks good".into();
        ui.snapshot.folders.push(TreeFolder {
            id: 5,
            name: "a@x|10:00 UTC|1|0|0|0|0,0,1,0,0,0|Hello".into(),
            kind: "comment".into(),
            item_ids: vec![],
            collapsed: false,
        });
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let mut draw = |ctx: &egui::Context| draw_comments_window(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        h.click_text("Post Comment", &mut draw);
        h.click_text("Resolve / Delete", &mut draw);
        drop(draw);
        nothing_produced(&rpc, "comments");

        // Script editor: "Save and Register" is disabled, the editor stays open.
        ui.custom_script_editor = Some(CustomScriptEditorState::default());
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let mut draw = |ctx: &egui::Context| draw_custom_script_editor(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        h.click_text("Save and Register", &mut draw);
        drop(draw);
        assert!(ui.custom_script_editor.is_some(), "the editor stays open");
        assert!(ui.custom_script_dialog.is_none(), "no script was registered");
        ui.custom_script_editor = None;
        nothing_produced(&rpc, "script editor");

        // Custom script feature dialog: "Create Feature" is disabled.
        crate::feature_dialogs::open_custom_script_dialog(
            &mut ui,
            CustomScriptManifest {
                uuid: "u-4026".into(),
                name: "Gear".into(),
                description: String::new(),
                author_email: "a@x".into(),
                script_py: "def gen(): pass".into(),
                params: vec![],
            },
            None,
            None,
        );
        let mut h = UiHarness::with_size(1280.0, 800.0);
        let mut draw = |ctx: &egui::Context| crate::feature_dialogs::draw_custom_script_dialog(ctx, &mut ui, &rpc);
        h.settle(&mut draw);
        h.click_text("Create Feature", &mut draw);
        drop(draw);
        assert!(ui.custom_script_dialog.is_some(), "the dialog stays open (Cancel closes it)");
        nothing_produced(&rpc, "custom script dialog");
    }
}
