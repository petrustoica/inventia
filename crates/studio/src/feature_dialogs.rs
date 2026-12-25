#![forbid(unsafe_code)]

use inventia_math::{AssemblyMateKind, AssemblyMateSpec, DatumPlane, SketchCurve};
use inventia_protocol::{
    AssemblyInstance, BooleanData, BooleanOp, ChamferData, ChamferMode, ClientRequest, DerivedData,
    EdgeRef, ExtrudeData, ExtrudeMode, FaceRef, FeatureId, FeatureNode, CustomScriptData,
    CustomScriptManifest, FilletData, MirrorData, PartId, RegionRef, RevolveAxis, RevolveData,
    SketchPlaneRef, SweepData, TreeFolder,
};

use crate::assembly_drag::InstancePose;
use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;
use crate::widgets::WindowPlacement as _;


#[derive(Clone, Debug)]
pub struct CustomScriptDialogState {
    pub manifest: CustomScriptManifest,
    pub param_values: Vec<(String, f64)>,
    pub editing_feature_id: Option<FeatureId>,
    /// Plane the script's Top/XY frame is mapped to.
    pub plane: SketchPlaneRef,
    /// Parameter definitions replaced by the registered manifest's (editing an existing feature
    /// only carries values).
    pub params_resolved: bool,
}

pub fn open_custom_script_dialog(
    ui_state: &mut ClientUiState,
    manifest: CustomScriptManifest,
    editing_id: Option<FeatureId>,
    current_params: Option<Vec<(String, f64)>>,
) {
    open_custom_script_dialog_on_plane(ui_state, manifest, editing_id, current_params, SketchPlaneRef::Datum(DatumPlane::Top));
}

/// Like [`open_custom_script_dialog`], with the feature's placement plane (editing).
pub fn open_custom_script_dialog_on_plane(
    ui_state: &mut ClientUiState,
    manifest: CustomScriptManifest,
    editing_id: Option<FeatureId>,
    current_params: Option<Vec<(String, f64)>>,
    plane: SketchPlaneRef,
) {
    let vals = current_params.unwrap_or_else(|| {
        manifest
            .params
            .iter()
            .map(|p| (p.name.clone(), p.default_val))
            .collect()
    });
    ui_state.custom_script_dialog = Some(CustomScriptDialogState {
        manifest,
        param_values: vals,
        editing_feature_id: editing_id,
        plane,
        params_resolved: editing_id.is_none(),
    });
}

pub fn close_custom_script_dialog(ui_state: &mut ClientUiState) {
    ui_state.custom_script_dialog = None;
}

pub fn draw_feature_dialogs(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    draw_extrude_dialog(ctx, ui_state, rpc);
    draw_revolve_dialog(ctx, ui_state, rpc);
    draw_sweep_dialog(ctx, ui_state, rpc);
    draw_fillet_dialog(ctx, ui_state, rpc);
    draw_chamfer_dialog(ctx, ui_state, rpc);
    draw_mirror_dialog(ctx, ui_state, rpc);
    draw_boolean_dialog(ctx, ui_state, rpc);
    crate::modelling_dialog::draw(ctx, ui_state, rpc);
    crate::modelling_dialog::draw_cut_list(ctx, ui_state);
    draw_derived_dialog(ctx, ui_state, rpc);
    draw_insert_part_dialog(ctx, ui_state, rpc);
    draw_assembly_mate_dialog(ctx, ui_state, rpc);
    draw_movement_relation_dialog(ctx, ui_state, rpc);
}

/// Selection box: a framed area (amber border while it has focus) titled with
/// its count, holding one `[X]` chip per picked item, with `hint` while empty. Returns
/// `(clicked, removed)`: the box (or a chip) was clicked, and the index of a chip whose `[X]`
/// was pressed. The picks themselves arrive from clicks in the viewport; nothing here lists
/// what could be picked.
pub(crate) fn selection_box(ui: &mut egui::Ui, title: &str, focused: bool, chips: &[String], hint: &str) -> (bool, Option<usize>) {
    let frame = egui::Frame::group(ui.style()).stroke(if focused {
        egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(255, 195, 60))
    } else {
        ui.visuals().widgets.noninteractive.bg_stroke
    });
    let mut removed = None;
    // The click area over the whole box is registered from last frame's rect *before* the
    // chips are added, so the chips' own `[X]` buttons stay on top of it.
    let box_id = ui.make_persistent_id(("selection_box", title));
    let box_clicked = ui
        .ctx()
        .data(|d| d.get_temp::<egui::Rect>(box_id))
        .is_some_and(|rect| ui.interact(rect, box_id, egui::Sense::click()).clicked());
    let resp = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        // Not selectable text, or the labels would take the click meant for the box.
        ui.add(egui::Label::new(egui::RichText::new(format!("{title}: {} selected", chips.len())).strong()).selectable(false));
        ui.horizontal_wrapped(|ui| {
            for (i, chip) in chips.iter().enumerate() {
                if ui.small_button(format!("{chip} [X]")).clicked() {
                    removed = Some(i);
                }
            }
        });
        if chips.is_empty() {
            ui.add(egui::Label::new(egui::RichText::new(hint).weak()).selectable(false));
        }
    });
    ui.ctx().data_mut(|d| d.insert_temp(box_id, resp.response.rect));
    (box_clicked || removed.is_some(), removed)
}

/// Selection box for the sketch profiles (regions) of an extrude / revolve / sweep. Returns
/// `true` when the box was clicked (the caller moves focus to it).
fn draw_multi_sketch_regions(ui: &mut egui::Ui, selected: &mut Vec<RegionRef>, ui_state: &ClientUiState, live: &mut bool, focused: bool) -> bool {
    let chips: Vec<String> = selected
        .iter()
        .map(|r| {
            let name = ui_state.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::Sketch(s) if s.id == r.sketch_id => Some(s.name.clone()),
                _ => None,
            });
            format!("{}, shape {}", name.unwrap_or_else(|| "Sketch".into()), r.region_index + 1)
        })
        .collect();
    let open = ui_state.snapshot.features.iter().rev().find_map(|f| match f {
        FeatureNode::Sketch(s) => Some(s.regions.is_empty() && crate::dialogs::open_ends(s) > 0),
        _ => None,
    });
    let hint = if open == Some(true) {
        "The last sketch is not closed: its lines must join up end to end. Edit it and close the gaps."
    } else {
        "Click a closed shape in the 3D view to add it."
    };
    let (clicked, removed) = selection_box(ui, "Shapes to use", focused, &chips, hint);
    if let Some(i) = removed {
        selected.remove(i);
        *live = true;
    }
    clicked
}

fn part_name(ui_state: &ClientUiState, id: PartId) -> String {
    ui_state.snapshot.parts.iter().find(|p| p.part_id == id).map_or_else(|| format!("part {id}"), |p| p.name.clone())
}

fn draw_planar_face_chips(ui: &mut egui::Ui, selected: &mut Vec<FaceRef>, ui_state: &ClientUiState, live: &mut bool) {
    ui.label(egui::RichText::new("Or flat faces of a part:").strong());
    ui.horizontal_wrapped(|ui| {
        if ui.button("Clear All Faces").clicked() { selected.clear(); *live = true; }
        for (i, fref) in selected.clone().iter().enumerate() {
            if ui.small_button(format!("Face of {} [X]", part_name(ui_state, fref.part_id))).clicked() {
                selected.remove(i);
                *live = true;
            }
        }
    });
    if selected.is_empty() {
        ui.weak("Click a flat face in the 3D view.");
    }
}

/// Selection box for the bodies an operation merges with / acts on: click the
/// box to give it focus (`active`), then click bodies in the viewport; each pick is listed as a
/// removable chip. There is no list of all bodies to click through.
fn draw_body_picker(ui: &mut egui::Ui, title: &str, active: &mut bool, target_parts: &mut Vec<PartId>, ui_state: &ClientUiState, live: &mut bool) {
    let chips: Vec<String> = target_parts
        .iter()
        .map(|&pid| ui_state.snapshot.parts.iter().find(|p| p.part_id == pid).map(|p| p.name.clone()).unwrap_or_else(|| format!("Part #{pid}")))
        .collect();
    let (clicked, removed) = selection_box(ui, title, *active, &chips, "Click a body in the viewport to add it.");
    if let Some(i) = removed {
        target_parts.remove(i);
        *live = true;
    } else if clicked {
        *active = !*active;
    }
}

pub(crate) fn draw_merge_scope(ui: &mut egui::Ui, all: &str, merge_all: &mut bool, active: &mut bool, target_parts: &mut Vec<PartId>, ui_state: &ClientUiState, live: &mut bool) {
    ui.separator();
    if ui.checkbox(merge_all, all).changed() {
        // "All" replaces any earlier hand-picked bodies; they must not linger and come back
        // as the scope when the box is unticked again.
        if *merge_all { target_parts.clear(); }
        *live = true;
    }
    if !*merge_all {
        draw_body_picker(ui, "Merge Scope (Bodies)", active, target_parts, ui_state, live);
    } else {
        *active = false;
    }
}

fn draw_edge_chips(ui: &mut egui::Ui, selected: &mut Vec<EdgeRef>, ui_state: &ClientUiState, live: &mut bool) {
    ui.label(egui::RichText::new(format!("Edges: {}", selected.len())).strong());
    ui.horizontal_wrapped(|ui| {
        if ui.button("Clear All").clicked() { selected.clear(); *live = true; }
        for (i, eref) in selected.clone().iter().enumerate() {
            if ui.small_button(format!("{}: edge {} [X]", part_name(ui_state, eref.part_id), i + 1)).clicked() {
                selected.remove(i);
                *live = true;
            }
        }
    });
    ui.weak("Click edges in the 3D view to add or remove them.");
}

/// Whether the extrusion starts on a face of a part (a picked face, or a sketch on one).
fn starts_on_a_face(dlg: &crate::ui_state::ExtrudeDialogState, ui_state: &ClientUiState) -> bool {
    let id = dlg.selected_regions.first().map_or(dlg.sketch_id, |r| r.sketch_id);
    !dlg.selected_faces.is_empty()
        || ui_state.snapshot.features.iter().any(|f| matches!(f, FeatureNode::Sketch(s) if s.id == id && matches!(s.plane, inventia_protocol::SketchPlaneRef::PlanarFace { .. })))
}

/// The other direction; a formula stays one.
fn flip_depth(dlg: &mut crate::ui_state::ExtrudeDialogState) {
    dlg.depth_mm = -dlg.depth_mm;
    let e = dlg.depth_expr.trim();
    if e.is_empty() {
        return;
    }
    dlg.depth_expr = match (e.parse::<f64>(), e.strip_prefix("-(").and_then(|x| x.strip_suffix(')'))) {
        (Ok(v), _) => format!("{}", -v),
        (_, Some(inner)) if !inner.contains([')', '(']) => inner.to_string(),
        _ => format!("-({e})"),
    };
}

fn draw_extrude_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.extrude_dialog.take() else { return; };
    let enter = crate::widgets::enter_confirms(ctx);
    let mut keep_open = true;
    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit Extrude" } else { "New Extrude" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut live = ui_state.pick_awaited_shapes(&mut dlg);
            let var_pairs: Vec<(String, f64)> = ui_state.snapshot.variables.iter().map(|v| (v.name.clone(), v.value_mm)).collect();

            ui.horizontal(|ui| {
                for (m, l) in [(ExtrudeMode::New, "New"), (ExtrudeMode::Add, "Add"), (ExtrudeMode::Remove, "Remove (Cut)")] {
                    if ui.selectable_value(&mut dlg.mode, m, l).changed() {
                        live = true;
                        // From a face of the part, a cut goes in and anything else comes out.
                        if starts_on_a_face(&dlg, ui_state) && !dlg.symmetric && (m == ExtrudeMode::Remove) == (dlg.depth_mm > 0.0) {
                            flip_depth(&mut dlg);
                        }
                    }
                }
            });

            ui.horizontal(|ui| {
                ui.label("Depth:");
                crate::widgets::focus_when_opened(ctx, egui::Id::new("extrude_depth_expr"));
                // An emptied field stays a text field while it is being typed in.
                if !dlg.depth_expr.is_empty() || ui.memory(|m| m.has_focus(egui::Id::new("extrude_depth_expr"))) {
                    let mut expr = dlg.depth_expr.clone();
                    if crate::widgets::value_text_edit(ui, egui::Id::new("extrude_depth_expr"), &mut expr, 70.0).changed() {
                        dlg.depth_expr = expr;
                        if let Ok(v) = inventia_math::eval_cad_expression(&dlg.depth_expr, &var_pairs, false) {
                            dlg.depth_mm = v;
                            live = true;
                        }
                    }
                } else if ui.add(egui::DragValue::new(&mut dlg.depth_mm).speed(0.5).range(-500.0..=500.0).suffix(" mm")).changed() {
                    live = true;
                }
                if ui.small_button("fx").on_hover_text("Enter expression or variable (#var)").clicked() {
                    if dlg.depth_expr.is_empty() {
                        dlg.depth_expr = format!("{:.2}", dlg.depth_mm);
                    } else {
                        dlg.depth_expr.clear();
                    }
                }
                if ui.small_button("Flip").clicked() {
                    flip_depth(&mut dlg);
                    live = true;
                }
            });
            if dlg.depth_expr.is_empty()
                && ui.add(egui::Slider::new(&mut dlg.depth_mm, -150.0..=150.0).text("mm")).changed() { live = true; }

            ui.horizontal(|ui| {
                ui.label("Start Offset:");
                // An emptied field stays a text field while it is being typed in.
                if !dlg.offset_expr.is_empty() || ui.memory(|m| m.has_focus(egui::Id::new("extrude_offset_expr"))) {
                    let mut expr = dlg.offset_expr.clone();
                    if crate::widgets::value_text_edit(ui, egui::Id::new("extrude_offset_expr"), &mut expr, 70.0).changed() {
                        dlg.offset_expr = expr;
                        if let Ok(v) = inventia_math::eval_cad_expression(&dlg.offset_expr, &var_pairs, false) {
                            dlg.offset_mm = v;
                            live = true;
                        }
                    }
                } else if ui.add(egui::DragValue::new(&mut dlg.offset_mm).speed(0.5).range(-500.0..=500.0).suffix(" mm")).changed() {
                    live = true;
                }
                if ui.small_button("fx").on_hover_text("Enter expression or variable (#var)").clicked() {
                    if dlg.offset_expr.is_empty() {
                        dlg.offset_expr = format!("{:.2}", dlg.offset_mm);
                    } else {
                        dlg.offset_expr.clear();
                    }
                }
            });

            if ui.checkbox(&mut dlg.symmetric, "Symmetric (Mid-Plane)").changed() { live = true; }
            
            draw_multi_sketch_regions(ui, &mut dlg.selected_regions, ui_state, &mut live, true);
            ui.add_space(4.0);
            draw_planar_face_chips(ui, &mut dlg.selected_faces, ui_state, &mut live);

            if dlg.mode != ExtrudeMode::New { draw_merge_scope(ui, "Merge with all bodies", &mut dlg.merge_all, &mut dlg.picking_merge_scope, &mut dlg.target_parts, ui_state, &mut live); }

            if live {
                let sk_id = dlg.selected_regions.first().map(|r| r.sketch_id).unwrap_or(dlg.sketch_id);
                dlg.sketch_id = sk_id;
                rpc.set_preview(Some(FeatureNode::Extrude(ExtrudeData {
                    id: dlg.editing_feature_id.unwrap_or(0),
                    name: "Preview Extrude".into(),
                    sketch_id: dlg.sketch_id,
                    selected_regions: dlg.selected_regions.clone(),
                    selected_faces: dlg.selected_faces.clone(),
                    depth_mm: dlg.depth_mm,
                    depth_expr: if dlg.depth_expr.is_empty() { None } else { Some(dlg.depth_expr.clone()) },
                    offset_mm: dlg.offset_mm,
                    offset_expr: if dlg.offset_expr.is_empty() { None } else { Some(dlg.offset_expr.clone()) },
                    symmetric: dlg.symmetric,
                    mode: dlg.mode,
                    target_parts: dlg.target_parts.clone(),
                    merge_all: dlg.merge_all,
                })));
                ui_state.overlay_dirty = true;
            }
            ui.separator();
            ui.horizontal(|ui| {
                let picked = !dlg.selected_regions.is_empty() || !dlg.selected_faces.is_empty();
                let typed_ok = |e: &str| e.trim().is_empty() || inventia_math::eval_cad_expression(e, &var_pairs, false).is_ok();
                let sized = dlg.depth_mm.abs() > 1e-6 && typed_ok(&dlg.depth_expr) && typed_ok(&dlg.offset_expr);
                let can_confirm = picked && sized;
                if !can_confirm {
                    ui.colored_label(crate::widgets::ERROR_RED, if picked { "Give a depth" } else { "Pick a shape" });
                }
                if let Some(fid) = dlg.editing_feature_id {
                    if ui.add_enabled(can_confirm, egui::Button::new("Done")).clicked() || (enter && can_confirm) {
                        rpc.send(ClientRequest::UpdateExtrude {
                            feature_id: fid,
                            selected_regions: dlg.selected_regions.clone(),
                            selected_faces: dlg.selected_faces.clone(),
                            depth_mm: dlg.depth_mm,
                            offset_mm: dlg.offset_mm,
                            symmetric: dlg.symmetric,
                            mode: dlg.mode,
                            target_parts: dlg.target_parts.clone(),
                            merge_all: dlg.merge_all,
                            depth_expr: if dlg.depth_expr.trim().is_empty() { None } else { Some(dlg.depth_expr.clone()) },
                            offset_expr: if dlg.offset_expr.trim().is_empty() { None } else { Some(dlg.offset_expr.clone()) },
                        });
                        rpc.set_preview(None);
                        rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                        keep_open = false;
                    }
                } else if ui.add_enabled(can_confirm, egui::Button::new("Create Extrude")).clicked() || (enter && can_confirm) {
                    rpc.send(ClientRequest::AddExtrude {
                        sketch_id: dlg.sketch_id,
                        selected_regions: dlg.selected_regions.clone(),
                        selected_faces: dlg.selected_faces.clone(),
                        depth_mm: dlg.depth_mm,
                        offset_mm: dlg.offset_mm,
                        symmetric: dlg.symmetric,
                        mode: dlg.mode,
                        target_parts: dlg.target_parts.clone(),
                        merge_all: dlg.merge_all,
                        depth_expr: if dlg.depth_expr.trim().is_empty() { None } else { Some(dlg.depth_expr.clone()) },
                        offset_expr: if dlg.offset_expr.trim().is_empty() { None } else { Some(dlg.offset_expr.clone()) },
                    });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
            });
        });
    if keep_open { ui_state.extrude_dialog = Some(dlg); } else { ui_state.geometry_dirty = true; ui_state.overlay_dirty = true; }
}

fn draw_revolve_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.revolve_dialog.take() else { return; };
    let enter = crate::widgets::enter_confirms(ctx);
    let mut keep_open = true;
    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit Revolve" } else { "New Revolve" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut live = false;
            ui.horizontal(|ui| {
                for (m, l) in [(ExtrudeMode::New, "New"), (ExtrudeMode::Add, "Add"), (ExtrudeMode::Remove, "Remove (Cut)")] {
                    if ui.selectable_value(&mut dlg.mode, m, l).changed() { live = true; }
                }
            });

            // Revolve Axis Viewport Selection & Quick Buttons
            ui.separator();
            ui.horizontal(|ui| {
                let picking = ui_state.revolve_picking_axis;
                let btn_text = if picking {
                    "[Picking in Viewport...] Click any Line/Edge/Cyl Face".to_string()
                } else {
                    format!("Axis: {} [Select in Viewport]", dlg.axis.label())
                };
                if ui.selectable_label(picking, egui::RichText::new(btn_text).strong()).clicked() {
                    ui_state.revolve_picking_axis = !ui_state.revolve_picking_axis;
                    ui_state.overlay_dirty = true;
                }
            });

            ui.horizontal(|ui| {
                ui.label("Quick Axes:");
                for (ax, lbl) in [
                    (RevolveAxis::SketchU, "U"),
                    (RevolveAxis::SketchV, "V"),
                    (RevolveAxis::WorldX, "X"),
                    (RevolveAxis::WorldY, "Y"),
                    (RevolveAxis::WorldZ, "Z"),
                ] {
                    if ui.selectable_label(dlg.axis == ax, lbl).clicked() {
                        dlg.axis = ax;
                        live = true;
                    }
                }

                // Dropdown of line curves
                egui::ComboBox::from_id_salt("revolve_axis_dropdown")
                    .selected_text(dlg.axis.label())
                    .show_ui(ui, |ui| {
                        for ax in [RevolveAxis::SketchU, RevolveAxis::SketchV, RevolveAxis::WorldX, RevolveAxis::WorldY, RevolveAxis::WorldZ] {
                            if ui.selectable_value(&mut dlg.axis, ax, ax.label()).changed() { live = true; }
                        }
                        for f in &ui_state.snapshot.features {
                            if let FeatureNode::Sketch(sk) = f {
                                for c in &sk.curves {
                                    if let SketchCurve::Line { id, .. } = c {
                                        let line_ax = RevolveAxis::SketchLine { sketch_id: sk.id, curve_id: *id };
                                        if ui.selectable_value(&mut dlg.axis, line_ax, format!("{}: Line #{id}", sk.name)).changed() { live = true; }
                                    }
                                }
                            }
                        }
                    });
            });

            ui.horizontal(|ui| {
                ui.label("Angle (°):");
                if ui.add(egui::DragValue::new(&mut dlg.angle_deg).speed(1.0).range(1.0..=360.0)).changed() { live = true; }
            });
            if ui.add(egui::Slider::new(&mut dlg.angle_deg, 1.0..=360.0).text("°")).changed() { live = true; }
            if ui.checkbox(&mut dlg.symmetric, "Symmetric").changed() { live = true; }
            draw_multi_sketch_regions(ui, &mut dlg.selected_regions, ui_state, &mut live, true);
            if dlg.mode != ExtrudeMode::New { draw_merge_scope(ui, "Merge with all bodies", &mut dlg.merge_all, &mut dlg.picking_merge_scope, &mut dlg.target_parts, ui_state, &mut live); }

            if live {
                let sk_id = dlg.selected_regions.first().map(|r| r.sketch_id).unwrap_or(dlg.sketch_id);
                dlg.sketch_id = sk_id;
                rpc.set_preview(Some(FeatureNode::Revolve(RevolveData {
                    id: dlg.editing_feature_id.unwrap_or(0), name: "Preview Revolve".into(), sketch_id: dlg.sketch_id,
                    selected_regions: dlg.selected_regions.clone(), axis: dlg.axis, angle_deg: dlg.angle_deg,
                    symmetric: dlg.symmetric, mode: dlg.mode, target_parts: dlg.target_parts.clone(), merge_all: dlg.merge_all,
                })));
                ui_state.overlay_dirty = true;
            }
            ui.separator();
            // An older feature without a list means "every shape of its sketch".
            let can_confirm = dlg.editing_feature_id.is_some() || !dlg.selected_regions.is_empty();
            if !can_confirm {
                ui.colored_label(crate::widgets::ERROR_RED, "Pick a shape");
            }
            ui.horizontal(|ui| {
                if let Some(fid) = dlg.editing_feature_id {
                    if ui.add_enabled(can_confirm, egui::Button::new("Done")).clicked() || (enter && can_confirm) {
                        rpc.send(ClientRequest::UpdateRevolve {
                            feature_id: fid, selected_regions: dlg.selected_regions.clone(), axis: dlg.axis,
                            angle_deg: dlg.angle_deg, symmetric: dlg.symmetric, mode: dlg.mode,
                            target_parts: dlg.target_parts.clone(), merge_all: dlg.merge_all,
                        });
                        rpc.set_preview(None);
                        rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                        keep_open = false;
                    }
                } else if ui.add_enabled(can_confirm, egui::Button::new("Create Revolve")).clicked() || (enter && can_confirm) {
                    rpc.send(ClientRequest::AddRevolve {
                        sketch_id: dlg.sketch_id, selected_regions: dlg.selected_regions.clone(), axis: dlg.axis,
                        angle_deg: dlg.angle_deg, symmetric: dlg.symmetric, mode: dlg.mode,
                        target_parts: dlg.target_parts.clone(), merge_all: dlg.merge_all,
                    });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
            });
        });
    if keep_open { ui_state.revolve_dialog = Some(dlg); } else { ui_state.geometry_dirty = true; ui_state.overlay_dirty = true; }
}

fn draw_sweep_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut sw) = ui_state.editing_sweep.take() else { return; };
    let enter = crate::widgets::enter_confirms(ctx);
    let mut keep_open = true;

    egui::Window::new(if sw.editing_feature_id.is_some() { "Edit Sweep" } else { "New Sweep" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut live = false;

            ui.horizontal(|ui| {
                for (m, l) in [
                    (ExtrudeMode::New, "New"),
                    (ExtrudeMode::Add, "Add"),
                    (ExtrudeMode::Remove, "Remove (Cut)"),
                ] {
                    if ui.selectable_value(&mut sw.mode, m, l).changed() {
                        live = true;
                    }
                }
            });
            ui.separator();

            // Slot 0: Profile. Slot 1: Path. Each is a selection box: click it to give it focus,
            // then click in the viewport to fill it.
            if draw_multi_sketch_regions(ui, &mut sw.selected_regions, ui_state, &mut live, sw.picking_slot == 0) {
                sw.picking_slot = 0;
            }
            ui.add_space(4.0);
            draw_planar_face_chips(ui, &mut sw.selected_faces, ui_state, &mut live);

            ui.separator();

            let mut path_chips: Vec<String> = sw
                .path_curve_ids
                .iter()
                .map(|cid| {
                    let name = sw.path_sketch_id.and_then(|sid| {
                        ui_state.snapshot.features.iter().find_map(|f| match f {
                            FeatureNode::Sketch(s) if s.id == sid => Some(s.name.clone()),
                            _ => None,
                        })
                    });
                    match name {
                        Some(n) => format!("{n} Curve #{cid}"),
                        None => format!("Curve #{cid}"),
                    }
                })
                .collect();
            let n_curves = path_chips.len();
            path_chips.extend(sw.path_edges.iter().enumerate().map(|(i, _)| format!("Edge {}", i + 1)));
            let (path_clicked, path_removed) = selection_box(
                ui,
                "Sweep Path (Curves / Edges)",
                sw.picking_slot == 1,
                &path_chips,
                "Click a sketch curve or a 3D edge in the viewport to add it.",
            );
            if path_clicked {
                sw.picking_slot = 1;
            }
            if let Some(i) = path_removed {
                if i < n_curves {
                    sw.path_curve_ids.remove(i);
                } else {
                    sw.path_edges.remove(i - n_curves);
                }
                live = true;
            }

            if sw.mode != ExtrudeMode::New {
                let mut scope_active = sw.picking_slot == 2;
                draw_merge_scope(ui, "Merge with all bodies", &mut sw.merge_all, &mut scope_active, &mut sw.target_parts, ui_state, &mut live);
                if scope_active {
                    sw.picking_slot = 2;
                } else if sw.picking_slot == 2 {
                    sw.picking_slot = 0;
                }
            }

            if live {
                let prof_sk = sw.selected_regions.first().map(|r| r.sketch_id).unwrap_or(sw.profile_sketch_id.unwrap_or(0));
                let path_sk = sw.path_sketch_id.unwrap_or(0);
                rpc.set_preview(Some(FeatureNode::Sweep(SweepData {
                    id: sw.editing_feature_id.unwrap_or(0),
                    name: "Preview Sweep".into(),
                    profile_sketch_id: prof_sk,
                    selected_regions: sw.selected_regions.clone(),
                    selected_faces: sw.selected_faces.clone(),
                    path_sketch_id: path_sk,
                    path_curve_ids: sw.path_curve_ids.clone(),
                    path_edges: sw.path_edges.clone(),
                    mode: sw.mode,
                    target_parts: sw.target_parts.clone(),
                    merge_all: sw.merge_all,
                })));
                ui_state.overlay_dirty = true;
            }

            ui.separator();
            ui.horizontal(|ui| {
                let has_prof = !sw.selected_regions.is_empty() || !sw.selected_faces.is_empty();
                let has_path = !sw.path_curve_ids.is_empty() || !sw.path_edges.is_empty();
                let can_commit = has_prof && has_path;

                let btn_text = if sw.editing_feature_id.is_some() { "Done" } else { "Commit Sweep" };
                if ui.add_enabled(can_commit, egui::Button::new(btn_text)).clicked() || (enter && can_commit) {
                    let id = sw.editing_feature_id.unwrap_or_else(|| ui_state.next_feature_id());
                    let prof_sk = sw.selected_regions.first().map(|r| r.sketch_id).unwrap_or(sw.profile_sketch_id.unwrap_or(0));
                    let path_sk = sw.path_sketch_id.unwrap_or(0);
                    rpc.send(ClientRequest::UpsertFeature {
                        feature: FeatureNode::Sweep(SweepData {
                            id,
                            name: format!("Sweep {id}"),
                            profile_sketch_id: prof_sk,
                            selected_regions: sw.selected_regions.clone(),
                            selected_faces: sw.selected_faces.clone(),
                            path_sketch_id: path_sk,
                            path_curve_ids: sw.path_curve_ids.clone(),
                            path_edges: sw.path_edges.clone(),
                            mode: sw.mode,
                            target_parts: sw.target_parts.clone(),
                            merge_all: sw.merge_all,
                        }),
                    });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
            });
        });

    if keep_open {
        ui_state.editing_sweep = Some(sw);
    } else {
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

fn draw_fillet_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.fillet_dialog.take() else { return; };
    let enter = crate::widgets::enter_confirms(ctx);
    let mut keep_open = true;
    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit Fillet" } else { "New Fillet" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut live = false;
            // Above the list of edges, so it stays put while edges are added.
            ui.horizontal(|ui| {
                ui.label("Radius (mm):");
                if ui.add(egui::DragValue::new(&mut dlg.radius_mm).speed(0.2).range(0.01..=10_000.0)).changed() { live = true; }
            });
            ui.separator();
            draw_edge_chips(ui, &mut dlg.selected_edges, ui_state, &mut live);

            if live {
                let id = dlg.editing_feature_id.unwrap_or(0);
                rpc.set_preview(Some(FeatureNode::Fillet(FilletData {
                    id, name: dlg.name.clone(), edges: dlg.selected_edges.clone(), radius_mm: dlg.radius_mm,
                })));
                ui_state.overlay_dirty = true;
            }
            ui.separator();
            ui.horizontal(|ui| {
                let btn_text = if dlg.editing_feature_id.is_some() { "Done" } else { "Create Fillet" };
                if ui.button(btn_text).clicked() || enter {
                    let id = dlg.editing_feature_id.unwrap_or_else(|| ui_state.next_feature_id());
                    rpc.send(ClientRequest::UpsertFeature {
                        feature: FeatureNode::Fillet(FilletData {
                            id, name: dlg.name.clone(), edges: dlg.selected_edges.clone(), radius_mm: dlg.radius_mm,
                        }),
                    });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
            });
        });
    if keep_open { ui_state.fillet_dialog = Some(dlg); } else { ui_state.geometry_dirty = true; ui_state.overlay_dirty = true; }
}

fn draw_chamfer_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.chamfer_dialog.take() else { return; };
    let enter = crate::widgets::enter_confirms(ctx);
    let mut keep_open = true;
    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit Chamfer" } else { "New Chamfer" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut live = false;
            draw_edge_chips(ui, &mut dlg.selected_edges, ui_state, &mut live);
            ui.separator();
            ui.horizontal(|ui| {
                if ui.selectable_value(&mut dlg.mode, ChamferMode::EqualDistance, "Equal Distance").changed() { live = true; }
                if ui.selectable_value(&mut dlg.mode, ChamferMode::TwoDistances, "Two Distances").changed() { live = true; }
            });
            ui.horizontal(|ui| {
                ui.label(if dlg.mode == ChamferMode::EqualDistance { "Distance (mm):" } else { "Distance 1 (mm):" });
                if ui.add(egui::DragValue::new(&mut dlg.dist1_mm).speed(0.2).range(0.01..=10_000.0)).changed() { live = true; }
            });
            if dlg.mode == ChamferMode::TwoDistances {
                ui.horizontal(|ui| {
                    ui.label("Distance 2 (mm):");
                    if ui.add(egui::DragValue::new(&mut dlg.dist2_mm).speed(0.2).range(0.01..=10_000.0)).changed() { live = true; }
                });
                if ui.add(egui::Slider::new(&mut dlg.dist2_mm, 0.1..=50.0).text("mm")).changed() { live = true; }
                if ui.checkbox(&mut dlg.flip_direction, "Flip Direction").changed() { live = true; }
            }

            if live {
                let id = dlg.editing_feature_id.unwrap_or(0);
                rpc.set_preview(Some(FeatureNode::Chamfer(ChamferData {
                    id, name: dlg.name.clone(), edges: dlg.selected_edges.clone(), mode: dlg.mode,
                    dist1_mm: dlg.dist1_mm, dist2_mm: dlg.dist2_mm, flip_direction: dlg.flip_direction,
                })));
                ui_state.overlay_dirty = true;
            }
            ui.separator();
            ui.horizontal(|ui| {
                let btn_text = if dlg.editing_feature_id.is_some() { "Done" } else { "Create Chamfer" };
                if ui.button(btn_text).clicked() || enter {
                    let id = dlg.editing_feature_id.unwrap_or_else(|| ui_state.next_feature_id());
                    rpc.send(ClientRequest::UpsertFeature {
                        feature: FeatureNode::Chamfer(ChamferData {
                            id, name: dlg.name.clone(), edges: dlg.selected_edges.clone(), mode: dlg.mode,
                            dist1_mm: dlg.dist1_mm, dist2_mm: dlg.dist2_mm, flip_direction: dlg.flip_direction,
                        }),
                    });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
            });
        });
    if keep_open { ui_state.chamfer_dialog = Some(dlg); } else { ui_state.geometry_dirty = true; ui_state.overlay_dirty = true; }
}

fn draw_mirror_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.mirror_dialog.take() else { return; };
    let enter = crate::widgets::enter_confirms(ctx);
    let mut keep_open = true;
    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit 3D Mirror" } else { "New 3D Mirror" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut live = false;
            draw_body_picker(ui, "Target Bodies to Mirror", &mut dlg.picking_merge_scope, &mut dlg.target_parts, ui_state, &mut live);
            ui.separator();
            let mirror_label = ui_state.plane_ref_label(&dlg.mirror_plane);
            ui.label(egui::RichText::new(format!("Mirror Plane: {mirror_label}")).strong());
            egui::ComboBox::from_id_salt("mirror_plane_cb").selected_text(mirror_label).show_ui(ui, |ui| {
                for d in [DatumPlane::Top, DatumPlane::Front, DatumPlane::Right] {
                    let p = SketchPlaneRef::Datum(d);
                    let l = ui_state.plane_ref_label(&p);
                    if ui.selectable_label(dlg.mirror_plane == p, l).clicked() { dlg.mirror_plane = p; live = true; }
                }
                for f in &ui_state.snapshot.features {
                    if let FeatureNode::Plane(pl) = f {
                        let p = SketchPlaneRef::CustomPlane { plane_id: pl.id, frame: pl.frame };
                        if ui.selectable_label(dlg.mirror_plane == p, &pl.name).clicked() { dlg.mirror_plane = p; live = true; }
                    }
                }
            });
            if ui.checkbox(&mut dlg.merge, "Merge (Add) with targets").changed() { live = true; }

            if live {
                let id = dlg.editing_feature_id.unwrap_or(0);
                rpc.set_preview(Some(FeatureNode::Mirror(MirrorData {
                    id, name: dlg.name.clone(), target_parts: dlg.target_parts.clone(),
                    mirror_plane: dlg.mirror_plane.clone(), merge: dlg.merge,
                })));
                ui_state.overlay_dirty = true;
            }
            ui.separator();
            ui.horizontal(|ui| {
                let btn_text = if dlg.editing_feature_id.is_some() { "Done" } else { "Create Mirror" };
                if ui.button(btn_text).clicked() || enter {
                    let id = dlg.editing_feature_id.unwrap_or_else(|| ui_state.next_feature_id());
                    rpc.send(ClientRequest::UpsertFeature {
                        feature: FeatureNode::Mirror(MirrorData {
                            id, name: dlg.name.clone(), target_parts: dlg.target_parts.clone(),
                            mirror_plane: dlg.mirror_plane.clone(), merge: dlg.merge,
                        }),
                    });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
            });
        });
    if keep_open { ui_state.mirror_dialog = Some(dlg); } else { ui_state.geometry_dirty = true; ui_state.overlay_dirty = true; }
}

fn draw_boolean_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.boolean_dialog.take() else { return; };
    let enter = crate::widgets::enter_confirms(ctx);
    let mut keep_open = true;
    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit Boolean" } else { "New Boolean" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            let mut live = false;
            ui.horizontal(|ui| {
                for (op, label) in [(BooleanOp::Union, "Union"), (BooleanOp::Subtract, "Subtract"), (BooleanOp::Intersect, "Intersect")] {
                    if ui.selectable_value(&mut dlg.op, op, label).changed() { live = true; }
                }
            });
            ui.separator();

            if dlg.op == BooleanOp::Union {
                let is_active = ui_state.boolean_picking_slot == 0;
                let text = format!("Bodies to Union (click in Viewport or Explorer): {} selected", dlg.targets.len());
                if ui.selectable_label(is_active, egui::RichText::new(text).strong()).clicked() {
                    ui_state.boolean_picking_slot = 0;
                }
                ui.horizontal_wrapped(|ui| {
                    for (i, &pid) in dlg.targets.clone().iter().enumerate() {
                        let name = ui_state.snapshot.parts.iter().find(|p| p.part_id == pid).map(|p| p.name.as_str()).unwrap_or("Part");
                        if ui.small_button(format!("{name} [X]")).clicked() {
                            dlg.targets.remove(i);
                            live = true;
                        }
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    let slot0_active = ui_state.boolean_picking_slot == 0;
                    let slot1_active = ui_state.boolean_picking_slot == 1;

                    if ui.selectable_label(slot0_active, format!("Target Bodies ({})", dlg.targets.len())).clicked() {
                        ui_state.boolean_picking_slot = 0;
                    }
                    if ui.selectable_label(slot1_active, format!("Tool Bodies ({})", dlg.tools.len())).clicked() {
                        ui_state.boolean_picking_slot = 1;
                    }
                });

                ui.label(egui::RichText::new("Target Bodies:").strong());
                ui.horizontal_wrapped(|ui| {
                    for (i, &pid) in dlg.targets.clone().iter().enumerate() {
                        let name = ui_state.snapshot.parts.iter().find(|p| p.part_id == pid).map(|p| p.name.as_str()).unwrap_or("Part");
                        if ui.small_button(format!("{name} [X]")).clicked() {
                            dlg.targets.remove(i);
                            live = true;
                        }
                    }
                });

                ui.separator();
                ui.label(egui::RichText::new("Tool Bodies:").strong());
                ui.horizontal_wrapped(|ui| {
                    for (i, &pid) in dlg.tools.clone().iter().enumerate() {
                        let name = ui_state.snapshot.parts.iter().find(|p| p.part_id == pid).map(|p| p.name.as_str()).unwrap_or("Part");
                        if ui.small_button(format!("{name} [X]")).clicked() {
                            dlg.tools.remove(i);
                            live = true;
                        }
                    }
                });
                if ui.checkbox(&mut dlg.keep_tools, "Keep tool bodies").changed() { live = true; }
            }

            if live {
                let id = dlg.editing_feature_id.unwrap_or(0);
                rpc.set_preview(Some(FeatureNode::Boolean(BooleanData {
                    id, name: dlg.name.clone(), op: dlg.op, targets: dlg.targets.clone(),
                    tools: dlg.tools.clone(), keep_tools: dlg.keep_tools,
                })));
                ui_state.overlay_dirty = true;
            }
            ui.separator();
            ui.horizontal(|ui| {
                let btn_text = if dlg.editing_feature_id.is_some() { "Done" } else { "Apply Boolean" };
                if ui.button(btn_text).clicked() || enter {
                    let id = dlg.editing_feature_id.unwrap_or_else(|| ui_state.next_feature_id());
                    rpc.send(ClientRequest::UpsertFeature {
                        feature: FeatureNode::Boolean(BooleanData {
                            id, name: dlg.name.clone(), op: dlg.op, targets: dlg.targets.clone(),
                            tools: dlg.tools.clone(), keep_tools: dlg.keep_tools,
                        }),
                    });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
            });
        });
    if keep_open { ui_state.boolean_dialog = Some(dlg); } else { ui_state.geometry_dirty = true; ui_state.overlay_dirty = true; }
}

fn draw_derived_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    use crate::collab::doc_picker;
    let Some(mut dlg) = ui_state.derived_dialog.take() else { return; };
    let mut keep_open = true;
    let read_only = ui_state.is_read_only();
    let mut cfg = std::mem::take(&mut ui_state.variables_ui.config);
    let editing_overrides: Vec<(String, f64)> = dlg
        .editing_feature_id
        .and_then(|id| {
            ui_state.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::Derived(d) if d.id == id && d.source_tab_id == dlg.source_tab_id => Some(d.config_overrides.clone()),
                _ => None,
            })
        })
        .unwrap_or_default();
    let mut ext_overrides: Option<Vec<(String, f64)>> = None;

    egui::Window::new(if dlg.editing_feature_id.is_some() { "Edit Derived Part" } else { "Insert Derived Part" })
        .id(egui::Id::new("derived_dialog"))
        .default_pos(crate::widgets::dialog_pos(ctx))
        .default_width(470.0)
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Name:");
                ui.text_edit_singleline(&mut dlg.name);
            });
            ui.separator();
            doc_picker::draw_scope_tabs(ui, &mut dlg.picker, &mut ui_state.cloud, rpc);
            ui.separator();

            if dlg.picker.is_external() {
                doc_picker::draw_external_picker(ui, &mut dlg.picker, &mut ui_state.cloud, rpc, false);
                if let Some(tab) = dlg.picker.current_tab(&ui_state.cloud)
                {
                    ui.separator();
                    ui.label(egui::RichText::new("Bodies to derive").strong());
                    doc_picker::draw_parts_checklist(ui, tab, &mut dlg.picker.selected_parts);
                    let commit = dlg.picker.outline(&ui_state.cloud).map(|o| o.commit.clone()).unwrap_or_default();
                    ext_overrides = Some(draw_picker_configuration(
                        ui,
                        "derived_cfg_ext",
                        &format!("derived-ext:{:?}:{commit}:{}", dlg.editing_feature_id, tab.tab_id),
                        &mut cfg.cols,
                        &mut cfg.derived_cache,
                        &tab.configurable_variables,
                        &mut dlg.picker.overrides,
                        !read_only,
                    ));
                }
            } else {
                // Same-document source (unchanged behavior).
                let candidate_tabs: Vec<_> = ui_state.snapshot.tabs.iter()
                    .filter(|t| t.kind.is_part_studio() && t.id != ui_state.snapshot.active_tab_id)
                    .collect();

                if !candidate_tabs.is_empty() {
                    let current_tab_label = candidate_tabs.iter()
                        .find(|t| t.id == dlg.source_tab_id)
                        .map(|t| t.name.clone())
                        .unwrap_or_else(|| {
                            if dlg.source_tab_id == 0 { "Select Part Studio...".into() } else { format!("Studio #{}", dlg.source_tab_id) }
                        });

                    ui.horizontal(|ui| {
                        ui.label("Source Studio:");
                        egui::ComboBox::from_id_salt("derived_tab_picker")
                            .selected_text(current_tab_label)
                            .show_ui(ui, |ui| {
                                for t in &candidate_tabs {
                                    if ui.selectable_label(dlg.source_tab_id == t.id, &t.name).clicked() {
                                        dlg.source_tab_id = t.id;
                                        dlg.selected_part_ids.clear();
                                        dlg.available_parts = ui_state.snapshot.part_catalog.iter()
                                            .filter(|c| c.tab_id == t.id)
                                            .map(|c| (c.part.part_id, c.part.name.clone()))
                                            .collect();
                                        dlg.config_vars = ui_state.snapshot.studio_variables_catalog.iter()
                                            .find(|(tid, _)| *tid == t.id)
                                            .map(|(_, vars)| {
                                                vars.iter()
                                                    .filter(|v| v.configurable)
                                                    .map(|v| (v.name.clone(), v.value_mm, format!("{:.2}", v.value_mm)))
                                                    .collect()
                                            })
                                            .unwrap_or_default();
                                    }
                                }
                            });
                    });
                } else {
                    ui.weak("No other Part Studios in this document. Create one, or pick another document above.");
                }

                ui.separator();
                ui.label(egui::RichText::new("Bodies to derive").strong());
                if dlg.available_parts.is_empty() {
                    ui.weak("No parts available in the selected Part Studio.");
                } else {
                    for (pid, pname) in &dlg.available_parts {
                        let mut is_sel = dlg.selected_part_ids.contains(pid);
                        if ui.push_id(pid, |ui| ui.checkbox(&mut is_sel, pname)).inner.changed() {
                            if is_sel { dlg.selected_part_ids.push(*pid); } else { dlg.selected_part_ids.retain(|id| id != pid); }
                        }
                    }
                }

                let src_vars: Vec<inventia_math::StudioVariable> = ui_state
                    .snapshot
                    .studio_variables_catalog
                    .iter()
                    .find(|(tid, _)| *tid == dlg.source_tab_id)
                    .map(|(_, vars)| vars.iter().filter(|v| v.configurable).cloned().collect())
                    .unwrap_or_default();
                let key = format!("derived-doc:{:?}:{}", dlg.editing_feature_id, dlg.source_tab_id);
                cfg.derived_cache.sync(&key, &src_vars, &editing_overrides);
                if !cfg.derived_cache.rows.is_empty() {
                    ui.separator();
                    ui.label(egui::RichText::new("Configuration").strong());
                    crate::config_panel::draw_config_rows(
                        ui,
                        egui::Id::new("derived_cfg_doc"),
                        &mut cfg.cols,
                        &mut cfg.derived_cache,
                        &src_vars,
                        !read_only,
                    );
                }
            }

            ui.separator();
            let resolved = if dlg.picker.is_external() { dlg.picker.resolve(&ui_state.cloud) } else { None };
            let can_confirm = !read_only
                && !cfg.derived_cache.has_errors()
                && if dlg.picker.is_external() {
                    resolved.is_some()
                        && !dlg.picker.selected_parts.is_empty()
                } else {
                    !dlg.selected_part_ids.is_empty()
                };
            let auto_insert = dlg.picker.take_insert_request(&ui_state.cloud);
            ui.horizontal(|ui| {
                let btn_text = if dlg.editing_feature_id.is_some() { "Done" } else { "Derive Parts" };
                if ui.add_enabled(can_confirm, egui::Button::new(egui::RichText::new(btn_text).strong())).clicked() || (auto_insert && can_confirm) {
                    let id = dlg.editing_feature_id.unwrap_or_else(|| ui_state.next_feature_id());
                    let feature = match resolved {
                        Some(src) => DerivedData {
                            id,
                            name: dlg.name.clone(),
                            external_doc_path: Some(src.external_doc_path),
                            source_tab_id: src.source_tab_id,
                            selected_part_ids: dlg.picker.selected_parts.clone(),
                            config_overrides: ext_overrides.clone().unwrap_or_else(|| dlg.picker.override_values()),
                            source_version_tag: src.version_tag,
                        },
                        None => DerivedData {
                            id,
                            name: dlg.name.clone(),
                            external_doc_path: None,
                            source_tab_id: dlg.source_tab_id,
                            selected_part_ids: dlg.selected_part_ids.clone(),
                            config_overrides: cfg.derived_cache.overrides(),
                            source_version_tag: None,
                        },
                    };
                    rpc.send(ClientRequest::UpsertFeature { feature: FeatureNode::Derived(feature) });
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    rpc.set_preview(None);
                    rpc.send(ClientRequest::SetRollback { before_feature_id: None });
                    keep_open = false;
                }
                if read_only {
                    ui.weak("Read only");
                }
            });
        });

    ui_state.variables_ui.config = cfg;
    if keep_open { ui_state.derived_dialog = Some(dlg); } else { ui_state.geometry_dirty = true; ui_state.overlay_dirty = true; }
}

/// Configuration section for a source picked in the document picker: shows the outline's
/// configurable variables as editable override rows, mirrors the values back into the picker
/// and returns the overrides to store (defaults omitted).
#[allow(clippy::too_many_arguments)]
fn draw_picker_configuration(
    ui: &mut egui::Ui,
    id: &str,
    key: &str,
    cols: &mut crate::widgets::Columns,
    cache: &mut crate::config_panel::RowsCache,
    source: &[inventia_math::StudioVariable],
    picker_overrides: &mut Vec<(String, f64, String)>,
    enabled: bool,
) -> Vec<(String, f64)> {
    let seed: Vec<(String, f64)> = crate::variables_logic::effective_overrides(picker_overrides, source);
    cache.sync(key, source, &seed);
    if cache.rows.is_empty() {
        return cache.overrides();
    }
    ui.separator();
    ui.label(egui::RichText::new("Configuration").strong());
    crate::config_panel::draw_config_rows(ui, egui::Id::new(id), cols, cache, source, enabled);
    *picker_overrides = cache.rows.iter().map(|r| (r.name.clone(), r.effective(), r.text.clone())).collect();
    cache.overrides()
}

fn draw_insert_part_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.insert_part_dialog.take() else { return; };
    let mut keep_open = true;
    let read_only = ui_state.is_read_only();
    let mut cfg = std::mem::take(&mut ui_state.variables_ui.config);
    let mut ext_overrides: Option<Vec<(String, f64)>> = None;

    egui::Window::new("Insert Instance into Assembly")
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            crate::collab::doc_picker::draw_scope_tabs(ui, &mut dlg.picker, &mut ui_state.cloud, rpc);
            ui.separator();

            if dlg.picker.is_external() {
                use crate::collab::doc_picker;
                doc_picker::draw_external_picker(ui, &mut dlg.picker, &mut ui_state.cloud, rpc, true);
                let mut parts: Vec<(PartId, String)> = Vec::new();
                if let Some(tab) = dlg.picker.current_tab(&ui_state.cloud) {
                    ui.separator();
                    ui.label(egui::RichText::new("Parts to insert").strong());
                    doc_picker::draw_parts_checklist(ui, tab, &mut dlg.picker.selected_parts);
                    let commit = dlg.picker.outline(&ui_state.cloud).map(|o| o.commit.clone()).unwrap_or_default();
                    ext_overrides = Some(draw_picker_configuration(
                        ui,
                        "insert_cfg_ext",
                        &format!("insert-ext:{commit}:{}", tab.tab_id),
                        &mut cfg.cols,
                        &mut cfg.insert_cache,
                        &tab.configurable_variables,
                        &mut dlg.picker.overrides,
                        !read_only,
                    ));
                    parts = tab
                        .parts
                        .iter()
                        .filter(|p| dlg.picker.selected_parts.contains(&p.part_id))
                        .map(|p| (p.part_id, p.name.clone()))
                        .collect();
                }
                ui.separator();
                let resolved = dlg.picker.resolve(&ui_state.cloud);
                let can_insert = resolved.is_some() && !parts.is_empty() && !read_only && !cfg.insert_cache.has_errors();
                let auto_insert = dlg.picker.take_insert_request(&ui_state.cloud);
                ui.horizontal(|ui| {
                    let label = if parts.len() > 1 { format!("Insert {} parts", parts.len()) } else { "Insert".to_string() };
                    if (ui.add_enabled(can_insert, egui::Button::new(egui::RichText::new(label).strong())).clicked() || (auto_insert && can_insert))
                        && let Some(src) = resolved
                    {
                        let overrides = ext_overrides.clone().unwrap_or_else(|| dlg.picker.override_values());
                        let instances: Vec<AssemblyInstance> = parts
                            .iter()
                            .map(|(pid, pname)| AssemblyInstance {
                                instance_id: 0, // allocated (salted) by the node
                                name: format!("{pname} <1>"),
                                source_tab_id: src.source_tab_id,
                                source_part_id: *pid,
                                // Studio meshes are in studio coordinates: keep the layout.
                                translation_mm: [0.0; 3],
                                rotation_deg: [0.0, 0.0, 0.0],
                                visible: true,
                                external_doc_path: Some(src.external_doc_path.clone()),
                                config_overrides: overrides.clone(),
                                grounded: false,
                                source_version_tag: src.version_tag.clone(),
                            })
                            .collect();
                        rpc.send(ClientRequest::UpsertAssemblyInstances { instances, fixed_instance_id: None });
                        keep_open = false;
                    }
                    if ui.button("Close").clicked() {
                        keep_open = false;
                    }
                });
            } else {
                egui::ScrollArea::vertical()
                    .max_height(350.0)
                    .show(ui, |ui| {
                        // Part Studios section with collapsible headers
                        ui.label(egui::RichText::new("Part Studios:").strong());
                        let studios: Vec<_> = ui_state.snapshot.tabs.iter().filter(|t| t.kind.is_part_studio()).collect();
                        if studios.is_empty() {
                            ui.weak("No Part Studios available in document.");
                        } else {
                            for tab in studios {
                                let tab_parts: Vec<_> = ui_state
                                    .snapshot
                                    .part_catalog
                                    .iter()
                                    .filter(|c| c.tab_id == tab.id && c.instance_id.is_none())
                                    .collect();
                                let src_vars: Vec<inventia_math::StudioVariable> = ui_state
                                    .snapshot
                                    .studio_variables_catalog
                                    .iter()
                                    .find(|(tid, _)| *tid == tab.id)
                                    .map(|(_, vars)| vars.iter().filter(|v| v.configurable).cloned().collect())
                                    .unwrap_or_default();
                                let cfg_key = format!("insert-doc:{}", tab.id);

                                egui::CollapsingHeader::new(format!("{} ({} parts)", tab.name, tab_parts.len()))
                                    .id_salt(("insert_studio", tab.id))
                                    .default_open(dlg.source_tab_id == tab.id)
                                    .show(ui, |ui| {
                                        // Configuration chosen here applies to every insert from this studio.
                                        if !src_vars.is_empty() {
                                            if cfg.insert_cache.key == cfg_key {
                                                cfg.insert_cache.sync(&cfg_key, &src_vars, &[]);
                                                ui.label(egui::RichText::new("Configuration for inserted instances").strong());
                                                crate::config_panel::draw_config_rows(
                                                    ui,
                                                    egui::Id::new(("insert_cfg_doc", tab.id)),
                                                    &mut cfg.cols,
                                                    &mut cfg.insert_cache,
                                                    &src_vars,
                                                    !read_only,
                                                );
                                                ui.separator();
                                            } else if ui
                                                .button(format!("Set configuration ({} inputs)...", src_vars.len()))
                                                .on_hover_text("Choose the configuration values used for instances inserted from this Part Studio")
                                                .clicked()
                                            {
                                                cfg.insert_cache.sync(&cfg_key, &src_vars, &[]);
                                            }
                                        }
                                        let tab_overrides =
                                            if cfg.insert_cache.key == cfg_key { cfg.insert_cache.overrides() } else { Vec::new() };
                                        let cfg_ok = cfg.insert_cache.key != cfg_key || !cfg.insert_cache.has_errors();
                                        // Insert Entire Part Studio button
                                        if !tab_parts.is_empty() {
                                            ui.horizontal(|ui| {
                                                if ui
                                                    .add_enabled(cfg_ok, egui::Button::new(format!("Insert all {} parts", tab_parts.len())))
                                                    .on_hover_text("Insert every part of this studio as linked instances")
                                                    .clicked()
                                                {
                                                    let mut new_instances = Vec::new();
                                                    for cp in tab_parts.iter() {
                                                        new_instances.push(AssemblyInstance {
                                                            instance_id: 0,
                                                            name: format!("{} <1>", cp.part.name),
                                                            source_tab_id: tab.id,
                                                            source_part_id: cp.part.part_id,
                                                            translation_mm: [0.0; 3],
                                                            rotation_deg: [0.0, 0.0, 0.0],
                                                            visible: true,
                                                            external_doc_path: None,
                                                            config_overrides: tab_overrides.clone(),
                                                            grounded: false,
                                                            source_version_tag: None,
                                                        });
                                                    }
                                                    rpc.send(ClientRequest::UpsertAssemblyInstances {
                                                        instances: new_instances,
                                                        fixed_instance_id: None,
                                                    });
                                                    keep_open = false;
                                                }
                                            });
                                            ui.separator();
                                        }

                                        // Individual parts listing
                                        for cp in tab_parts {
                                            ui.horizontal(|ui| {
                                                crate::widgets::elided_label(ui, &cp.part.name);
                                                if ui.add_enabled(cfg_ok, egui::Button::new("Insert").small()).clicked() {
                                                    let existing_count = ui_state
                                                        .snapshot
                                                        .assembly_instances
                                                        .iter()
                                                        .filter(|i| {
                                                            i.source_part_id == cp.part.part_id
                                                                && i.source_tab_id == tab.id
                                                        })
                                                        .count();
                                                    let count = existing_count + 1;
                                                    let offset_x = free_x(&ui_state.snapshot, cp.part.mesh.bounds);

                                                    rpc.send(ClientRequest::UpsertAssemblyInstance {
                                                        instance: AssemblyInstance {
                                                            instance_id: 0,
                                                            name: format!("{} <{}>", cp.part.name, count),
                                                            source_tab_id: tab.id,
                                                            source_part_id: cp.part.part_id,
                                                            translation_mm: [offset_x, 0.0, 0.0],
                                                            rotation_deg: [0.0, 0.0, 0.0],
                                                            visible: true,
                                                            external_doc_path: None,
                                                            config_overrides: tab_overrides.clone(),
                                                            grounded: false,
                                                            source_version_tag: None,
                                                        },
                                                    });
                                                    // Stays open for the next part; "Close" closes it.
                                                    ui_state.status_banner = format!("Inserted {} <{count}>", cp.part.name);
                                                }
                                            });
                                        }
                                    });
                            }
                        }

                        ui.separator();

                        // Sub-Assemblies section
                        ui.label(egui::RichText::new("Assemblies (Sub-Assemblies):").strong());
                        let sub_assemblies: Vec<_> = ui_state
                            .snapshot
                            .tabs
                            .iter()
                            .filter(|t| t.kind.is_assembly() && t.id != ui_state.snapshot.active_tab_id)
                            .collect();

                        if sub_assemblies.is_empty() {
                            ui.weak("No other assemblies in document.");
                        } else {
                            for sub_tab in sub_assemblies {
                                ui.horizontal(|ui| {
                                    ui.label(&sub_tab.name);
                                    if ui.small_button("Insert").on_hover_text("Insert a copy of this sub-assembly's instances").clicked() {
                                        let instances_to_clone = ui_state
                                            .cached_saved_tabs
                                            .get(&sub_tab.id)
                                            .map(|st| st.assembly_instances.clone())
                                            .unwrap_or_default();

                                        let mut cur_max_id = ui_state
                                            .snapshot
                                            .assembly_instances
                                            .iter()
                                            .map(|i| i.instance_id)
                                            .max()
                                            .unwrap_or(0);
                                        let mut new_instances = Vec::new();
                                        let mut inserted_ids = Vec::new();

                                        for orig in instances_to_clone {
                                            cur_max_id += 1;
                                            let mut copy = orig.clone();
                                            copy.instance_id = cur_max_id;
                                            copy.name = format!(
                                                "{} <sub:{}>",
                                                orig.name.split('<').next().unwrap_or(&orig.name).trim(),
                                                sub_tab.id
                                            );
                                            copy.grounded = false;
                                            inserted_ids.push(cur_max_id);
                                            new_instances.push(copy);
                                        }

                                        if !new_instances.is_empty() {
                                            rpc.send(ClientRequest::UpsertAssemblyInstances {
                                                instances: new_instances,
                                                fixed_instance_id: None,
                                            });
                                        }

                                        let next_fid = ui_state
                                            .snapshot
                                            .folders
                                            .iter()
                                            .map(|f| f.id)
                                            .max()
                                            .unwrap_or(0)
                                            + 1;
                                        rpc.send(ClientRequest::UpsertFolder {
                                            folder: TreeFolder {
                                                id: next_fid,
                                                name: format!("{} <1>", sub_tab.name),
                                                kind: format!("subassembly:{}", sub_tab.id),
                                                item_ids: inserted_ids,
                                                collapsed: false,
                                            },
                                        });
                                        keep_open = false;
                                    }
                                });
                            }
                        }
                    });

                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Close").clicked() {
                        keep_open = false;
                    }
                });
            }
        });

    ui_state.variables_ui.config = cfg;
    if keep_open {
        ui_state.insert_part_dialog = Some(dlg);
    } else {
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

pub fn draw_movement_relation_dialog(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    let Some((mut kind_code, mut mate_a_id, mut mate_b_id, mut ratio, mut reverse)) =
        ui_state.movement_relation_dialog.take()
    else {
        return;
    };
    let mut keep_open = true;

    egui::Window::new("Movement Relation (Gear / Linear / Rack & Pinion)")
        .default_pos(egui::pos2(320.0, 100.0))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.label(egui::RichText::new("Relation Type:").strong());
            ui.horizontal(|ui| {
                if ui.selectable_value(&mut kind_code, 1, "Gear").clicked() && ratio == 0.0 {
                    ratio = 2.0;
                }
                if ui.selectable_value(&mut kind_code, 2, "Linear").clicked() && ratio == 0.0 {
                    ratio = 1.0;
                }
                if ui.selectable_value(&mut kind_code, 3, "Rack & Pinion").clicked() && ratio == 0.0 {
                    ratio = 25.0;
                }
            });
            ui.separator();

            let available_mates: Vec<_> = ui_state
                .snapshot
                .assembly_mates
                .iter()
                .filter(|m| !m.is_movement_relation())
                .cloned()
                .collect();

            if available_mates.len() < 2 {
                ui.colored_label(
                    egui::Color32::from_rgb(231, 76, 60),
                    "At least 2 mates are needed to define a movement relation.",
                );
            } else {
                // Mates are picked by clicking them in the assembly tree: the focused slot is
                // filled, then focus moves to the other one.
                ui.weak("Click a mate in the tree to fill the highlighted slot.");
                for slot in 0..2u8 {
                    let id = if slot == 0 { mate_a_id } else { mate_b_id };
                    let chips: Vec<String> = available_mates
                        .iter()
                        .find(|m| m.id == id)
                        .map(|m| format!("[{:?}] {}", m.kind, m.name))
                        .into_iter()
                        .collect();
                    let (clicked, removed) = selection_box(
                        ui,
                        if slot == 0 { "Mate 1" } else { "Mate 2" },
                        ui_state.movement_relation_slot == slot,
                        &chips,
                        "Click a mate in the tree or the viewport.",
                    );
                    if removed.is_some() {
                        if slot == 0 { mate_a_id = 0; } else { mate_b_id = 0; }
                    }
                    if clicked {
                        ui_state.movement_relation_slot = slot;
                    }
                }
            }

            ui.separator();
            ui.horizontal(|ui| {
                let ratio_label = match kind_code {
                    1 => "Gear Ratio:",
                    2 => "Linear Ratio:",
                    3 => "Pitch Radius (mm):",
                    _ => "Ratio / Pitch:",
                };
                ui.label(ratio_label);
                ui.add(egui::DragValue::new(&mut ratio).speed(0.1));
            });

            ui.checkbox(&mut reverse, "Reverse Direction");

            ui.separator();
            ui.horizontal(|ui| {
                let can_create = mate_a_id != 0 && mate_b_id != 0 && mate_a_id != mate_b_id;
                if ui
                    .add_enabled(can_create, egui::Button::new("[Create Relation]"))
                    .clicked()
                {
                    let next_id = ui_state
                        .snapshot
                        .assembly_mates
                        .iter()
                        .map(|m| m.id)
                        .max()
                        .unwrap_or(0)
                        + 1;
                    let rel_name = match kind_code {
                        1 => format!("Gear Relation {}", next_id),
                        2 => format!("Linear Relation {}", next_id),
                        3 => format!("Rack & Pinion Relation {}", next_id),
                        _ => format!("Movement Relation {}", next_id),
                    };
                    let new_mate = AssemblyMateSpec::new_movement_relation(
                        next_id,
                        rel_name,
                        mate_a_id,
                        mate_b_id,
                        kind_code,
                        ratio,
                        reverse,
                    );
                    rpc.send(ClientRequest::UpsertAssemblyMate { mate: new_mate });
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    keep_open = false;
                }
            });
        });

    if keep_open {
        ui_state.movement_relation_dialog =
            Some((kind_code, mate_a_id, mate_b_id, ratio, reverse));
    }
}

fn instance_poses(ui_state: &ClientUiState) -> Vec<InstancePose> {
    ui_state
        .snapshot
        .assembly_instances
        .iter()
        .map(|i| InstancePose { id: i.instance_id, translation_mm: i.translation_mm, rotation_deg: i.rotation_deg })
        .collect()
}

fn write_instance_poses(ui_state: &mut ClientUiState, poses: &[InstancePose]) {
    for p in poses {
        if let Some(inst) = ui_state.snapshot.assembly_instances.iter_mut().find(|i| i.instance_id == p.id) {
            inst.translation_mm = p.translation_mm;
            inst.rotation_deg = p.rotation_deg;
        }
    }
    ui_state.geometry_dirty = true;
    ui_state.overlay_dirty = true;
}

/// Puts the instances back where they were before the mate preview moved them.
fn restore_mate_preview(ui_state: &mut ClientUiState) {
    if let Some(p) = ui_state.mate_preview.take() {
        // Only if nothing else moved them since (a server snapshot is already the truth).
        if p.applied == instance_poses(ui_state) {
            write_instance_poses(ui_state, &p.base);
        }
    }
}

/// Once both connectors are picked, solves the mate being defined together with the existing
/// ones and shows the resulting instance poses, so the user sees the parts move into place
/// before confirming. Re-solves whenever a dialog input changes.
fn sync_mate_preview(ui_state: &mut ClientUiState, dlg: &crate::ui_state::AssemblyMateDialogState) {
    if ui_state.assembly_drag.is_active() {
        return;
    }
    let (Some(instance_a), Some(connector_a), Some(instance_b), Some(connector_b)) =
        (dlg.instance_a, dlg.connector_a, dlg.instance_b, dlg.connector_b)
    else {
        restore_mate_preview(ui_state);
        return;
    };
    let key = format!(
        "{:?}|{instance_a}|{connector_a:?}|{instance_b}|{connector_b:?}|{}|{}|{}|{:?}",
        dlg.kind, dlg.offset_mm, dlg.angle_deg, dlg.flipped, dlg.editing_mate_id
    );
    let current = instance_poses(ui_state);
    let base = match ui_state.mate_preview.take() {
        Some(p) if p.applied == current => {
            if p.key == key {
                ui_state.mate_preview = Some(p);
                return;
            }
            p.base
        }
        // First solve, or the instances were moved by something else: start from what is shown.
        _ => current,
    };
    write_instance_poses(ui_state, &base);
    let mate = AssemblyMateSpec {
        id: dlg.editing_mate_id.unwrap_or(u64::MAX),
        kind: dlg.kind,
        instance_a,
        connector_a,
        instance_b,
        connector_b,
        offset_mm: dlg.offset_mm,
        angle_deg: dlg.angle_deg,
        flipped: dlg.flipped,
        ..Default::default()
    };
    let mut mates: Vec<AssemblyMateSpec> =
        ui_state.snapshot.assembly_mates.iter().filter(|m| Some(m.id) != dlg.editing_mate_id).cloned().collect();
    mates.push(mate);
    let applied = crate::assembly_drag::solve_preview(&mut ui_state.snapshot.assembly_instances, &mates, &[]);
    ui_state.mate_preview = Some(crate::ui_state::MatePreview { base, applied, key });
}

/// Where to put a new part so that it stands beside what is there: `x` of its origin.
fn free_x(snapshot: &inventia_protocol::DocumentSnapshot, new: Option<inventia_math::Aabb3>) -> f64 {
    let right = snapshot
        .assembly_instances
        .iter()
        .filter_map(|i| {
            let b = crate::scene_sync::catalog_entry_for_instance(&snapshot.part_catalog, i)?.part.mesh.bounds.filter(|b| b.is_valid())?;
            let m = inventia_render::assembly_instance_matrix(i);
            (0..8)
                .map(|k| {
                    let pick = |bit: u32, lo: f32, hi: f32| if k & bit == 0 { lo } else { hi };
                    m.transform_point3(inventia_math::Vec3::new(pick(1, b.min.x, b.max.x), pick(2, b.min.y, b.max.y), pick(4, b.min.z, b.max.z))).x
                })
                .reduce(f32::max)
        })
        .reduce(f32::max);
    match (right, new.filter(|b| b.is_valid())) {
        (Some(right), Some(b)) => f64::from(right + 10.0 - b.min.x),
        (Some(right), None) => f64::from(right + 10.0),
        (None, _) => 0.0,
    }
}

fn mate_instance_label(ui_state: &ClientUiState, instance: Option<u64>) -> String {
    match instance {
        Some(0) => "Origin".to_string(),
        Some(id) => ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == id).map_or_else(|| "a part".into(), |i| i.name.clone()),
        None => "[Click reference in 3D]".to_string(),
    }
}

fn draw_assembly_mate_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = ui_state.assembly_mate_dialog.take() else {
        // The dots offered as references go with the window.
        if !ui_state.candidate_mate_points.is_empty() && !ui_state.creating_mate_reference && !ui_state.creating_mate_reference_part_studio {
            ui_state.candidate_mate_points.clear();
            ui_state.hovered_mate_reference = None;
            ui_state.overlay_dirty = true;
        }
        // Closed from elsewhere: don't leave the previewed poses behind.
        restore_mate_preview(ui_state);
        return;
    };
    let mut keep_open = true;
    let mut applied = false;

    egui::Window::new(if dlg.editing_mate_id.is_some() { "Edit Assembly Mate" } else { "New Assembly Mate" })
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("Name:");
                ui.text_edit_singleline(&mut dlg.name);
            });

            ui.horizontal(|ui| {
                ui.label("Mate Type:");
                for (k, l) in [
                    (AssemblyMateKind::Fastened, "Fastened"),
                    (AssemblyMateKind::Revolute, "Revolute"),
                    (AssemblyMateKind::Slider, "Slider"),
                    (AssemblyMateKind::Cylindrical, "Cylindrical"),
                    (AssemblyMateKind::Planar, "Planar"),
                    (AssemblyMateKind::Parallel, "Parallel"),
                    (AssemblyMateKind::Ball, "Ball"),
                ] {
                    ui.selectable_value(&mut dlg.kind, k, l);
                }
            });

            ui.separator();
            ui.label(egui::RichText::new("Mate References:").strong());

            // Connector A
            ui.horizontal(|ui| {
                let text_a = format!("Reference A: {}", mate_instance_label(ui_state, dlg.instance_a));
                if ui.selectable_label(dlg.picking_first, text_a).clicked() {
                    dlg.picking_first = true;
                }
                if dlg.instance_a.is_some() && ui.small_button("[X]").clicked() {
                    dlg.instance_a = None;
                    dlg.connector_a = None;
                    dlg.picking_first = true;
                }
            });

            // Connector B
            ui.horizontal(|ui| {
                let text_b = format!("Reference B: {}", mate_instance_label(ui_state, dlg.instance_b));
                if ui.selectable_label(!dlg.picking_first, text_b).clicked() {
                    dlg.picking_first = false;
                }
                if dlg.instance_b.is_some() && ui.small_button("[X]").clicked() {
                    dlg.instance_b = None;
                    dlg.connector_b = None;
                    dlg.picking_first = false;
                }
            });

            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Offset (mm):");
                ui.add(egui::DragValue::new(&mut dlg.offset_mm).speed(0.5));
            });
            ui.horizontal(|ui| {
                ui.label("Angle (°):");
                ui.add(egui::DragValue::new(&mut dlg.angle_deg).speed(1.0).range(-360.0..=360.0));
                if ui.button("+90°").on_hover_text("Rotate the mate by another 90 degrees").clicked() {
                    dlg.angle_deg = (dlg.angle_deg + 90.0).rem_euclid(360.0);
                }
            });
            ui.checkbox(&mut dlg.flipped, "Flip Primary Axis (Z)");
            let mate_status = dlg
                .editing_mate_id
                .and_then(|id| ui_state.snapshot.assembly_mates.iter().find(|m| m.id == id))
                .and_then(|m| m.status.clone());
            if let Some(status) = mate_status {
                ui.colored_label(egui::Color32::from_rgb(230, 150, 60), format!("[!] {status}"));
            }

            ui.separator();
            ui.horizontal(|ui| {
                let can_confirm = dlg.instance_a.is_some() && dlg.connector_a.is_some() && dlg.instance_b.is_some() && dlg.connector_b.is_some();
                let btn_text = if dlg.editing_mate_id.is_some() { "Done" } else { "Apply Mate" };
                if ui.add_enabled(can_confirm, egui::Button::new(btn_text)).clicked() {
                    // 0 = let the node allocate a collision-free (salted) id.
                    let mate_id = dlg.editing_mate_id.unwrap_or(0);
                    let name = if dlg.name.is_empty() {
                        format!("{:?} Mate {}", dlg.kind, ui_state.snapshot.assembly_mates.len() + 1)
                    } else {
                        dlg.name.clone()
                    };
                    let (inst_a, conn_a) = (dlg.instance_a.unwrap(), dlg.connector_a.unwrap());
                    let (inst_b, conn_b) = (dlg.instance_b.unwrap(), dlg.connector_b.unwrap());
                    let anchor_a = mate_reference_anchor(ui_state, dlg.editing_mate_id, inst_a, &conn_a);
                    let anchor_b = mate_reference_anchor(ui_state, dlg.editing_mate_id, inst_b, &conn_b);
                    rpc.send(ClientRequest::UpsertAssemblyMate {
                        mate: AssemblyMateSpec {
                            id: mate_id,
                            name,
                            kind: dlg.kind,
                            instance_a: inst_a,
                            connector_a: conn_a,
                            instance_b: inst_b,
                            connector_b: conn_b,
                            offset_mm: dlg.offset_mm,
                            angle_deg: dlg.angle_deg,
                            flipped: dlg.flipped,
                            anchor_a,
                            anchor_b,
                            status: None,
                        },
                    });
                    applied = true;
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    keep_open = false;
                }
            });
        });

    if keep_open {
        sync_mate_preview(ui_state, &dlg);
        ui_state.assembly_mate_dialog = Some(dlg);
    } else {
        if applied {
            // The previewed poses stay until the server's solved poses arrive.
            ui_state.mate_preview = None;
        } else {
            restore_mate_preview(ui_state);
        }
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

/// Topology anchor for a picked mate reference: reuse the edited mate's anchor when the frame is
/// unchanged, otherwise infer it from the instance's part geometry (the server re-infers when
/// this returns None).
fn mate_reference_anchor(
    ui_state: &ClientUiState,
    editing_mate_id: Option<u64>,
    instance_id: u64,
    frame: &inventia_math::MateFrame,
) -> Option<inventia_math::assembly_solver::MateAnchor> {
    // The assembly origin is not a part: it has no topology to anchor to.
    if instance_id == 0 {
        return None;
    }
    if let Some(m) = editing_mate_id.and_then(|id| ui_state.snapshot.assembly_mates.iter().find(|m| m.id == id)) {
        if m.instance_a == instance_id && m.connector_a == *frame && m.anchor_a.is_some() {
            return m.anchor_a.clone();
        }
        if m.instance_b == instance_id && m.connector_b == *frame && m.anchor_b.is_some() {
            return m.anchor_b.clone();
        }
    }
    let inst = ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == instance_id)?;
    let catalog = &ui_state.snapshot.part_catalog;
    let part = catalog
        .iter()
        .find(|c| c.instance_id == Some(instance_id))
        .or_else(|| {
            catalog.iter().find(|c| {
                c.instance_id.is_none() && c.tab_id == inst.source_tab_id && c.part.part_id == inst.source_part_id
            })
        })
        .map(|c| &c.part)?;
    if part.mesh.faces.is_empty() && part.mesh.edges.is_empty() {
        return None;
    }
    inventia_protocol::mate_anchor::infer_mate_anchor(part, frame, None)
}

pub fn draw_sketch_plane_selector_dialog(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    camera: &mut inventia_render::OrbitCamera,
) {
    // Same flag the viewport click handler uses: a click on a plane / planar face starts the
    // sketch immediately.
    if !ui_state.selecting_sketch_plane || ui_state.active_sketch.is_some() {
        return;
    }
    let mut close = false;
    egui::Window::new("New Sketch - Select Plane")
        .default_pos(crate::widgets::dialog_pos(ctx))
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.label(egui::RichText::new("Click any Origin Plane or Planar Part Face in the viewport").strong());
            ui.separator();
            ui.label("Or choose a quick origin plane:");
            ui.horizontal(|ui| {
                for d in [DatumPlane::Top, DatumPlane::Front, DatumPlane::Right] {
                    let p = SketchPlaneRef::Datum(d);
                    let name = ui_state.plane_ref_label(&p);
                    if ui.button(&name).on_hover_text(format!("Start sketch on {name}")).clicked() {
                        ui_state.start_sketch_on_plane(p, camera);
                        close = true;
                    }
                }
            });
            ui.separator();
            if ui.button("Cancel").clicked() {
                close = true;
            }
        });

    if close {
        ui_state.selecting_sketch_plane = false;
    }
}

pub fn draw_custom_script_dialog(
    ctx: &egui::Context,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    let Some(mut state) = ui_state.custom_script_dialog.take() else {
        return;
    };

    let mut keep_open = true;
    let mut commit = false;
    // View only: inputs and the commit button are greyed; Cancel stays.
    let read_only = ui_state.is_read_only();

    // Editing an existing feature only carries parameter values: recover the registered
    // definitions (kinds, bounds, labels) by script uuid.
    if !state.params_resolved {
        state.params_resolved = true;
        let registered = ui_state
            .snapshot
            .custom_scripts
            .iter()
            .find(|m| m.uuid == state.manifest.uuid)
            .cloned();
        if let Some(m) = registered {
            state.manifest.params = m.params.clone();
            state.manifest.description = m.description.clone();
            state.manifest.author_email = m.author_email.clone();
            for p in &state.manifest.params {
                if !state.param_values.iter().any(|(k, _)| k == &p.name) {
                    state.param_values.push((p.name.clone(), p.default_val));
                }
            }
        }
    }

    egui::Window::new(format!("Custom Script: {}", state.manifest.name))
        .id(egui::Id::new("custom_script_feature_dialog"))
        .default_pos(egui::pos2(300.0, 100.0))
        .default_width(400.0)
        .movable(true)
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            if !state.manifest.description.is_empty() {
                ui.label(egui::RichText::new(&state.manifest.description).italics());
            }
            ui.label(egui::RichText::new(format!("Author: {}", state.manifest.author_email)).small().weak());
            ui.separator();

            if read_only {
                ui.label(egui::RichText::new("View only: this feature cannot be changed").color(egui::Color32::from_rgb(230, 160, 60)));
            }
            ui.add_enabled_ui(!read_only, |ui| {
            ui.horizontal(|ui| {
                ui.label("Placement plane");
                egui::ComboBox::from_id_salt("fs_plane_cb").selected_text(plane_label(ui_state, &state.plane)).width(200.0).show_ui(
                    ui,
                    |ui| {
                        for d in [DatumPlane::Top, DatumPlane::Front, DatumPlane::Right] {
                            let p = SketchPlaneRef::Datum(d);
                            let l = ui_state.plane_ref_label(&p);
                            if ui.selectable_label(state.plane == p, l).clicked() {
                                state.plane = p;
                            }
                        }
                        for f in &ui_state.snapshot.features {
                            if let FeatureNode::Plane(pl) = f {
                                let p = SketchPlaneRef::CustomPlane { plane_id: pl.id, frame: pl.frame };
                                let sel = matches!(&state.plane, SketchPlaneRef::CustomPlane { plane_id, .. } if *plane_id == pl.id);
                                if ui.selectable_label(sel, &pl.name).clicked() {
                                    state.plane = p;
                                }
                            }
                        }
                    },
                )
                .response
                .on_hover_text("The script's Top (XY) frame is mapped onto this plane");
            });
            ui.add_space(4.0);

            ui.label(egui::RichText::new("Parameters").strong());
            if state.manifest.params.is_empty() {
                ui.weak("This script has no editable parameters.");
            }
            egui::Grid::new("fs_dialog_params").num_columns(2).spacing(egui::vec2(10.0, 6.0)).show(ui, |ui| {
                for pdef in &state.manifest.params {
                    if let Some((_, val)) = state.param_values.iter_mut().find(|(k, _)| k == &pdef.name) {
                        let (label, options) = split_param_label(&pdef.label);
                        ui.label(&label).on_hover_text(format!("Script parameter: {}", pdef.name));
                        custom_script_param_widget(ui, pdef, &label, &options, val);
                        ui.end_row();
                    }
                }
            });

            });

            if let Some(err) = &ui_state.snapshot.last_error {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(format!("Last rebuild message: {err}")).small().color(egui::Color32::from_rgb(232, 86, 76)));
            }

            ui.separator();
            ui.horizontal(|ui| {
                let label = if state.editing_feature_id.is_some() { "Done" } else { "Create Feature" };
                if ui.add_enabled(!read_only, egui::Button::new(egui::RichText::new(label).strong())).clicked() {
                    commit = true;
                    keep_open = false;
                }
                if ui.button("Cancel").clicked() {
                    keep_open = false;
                }
            });
        });

    if commit {
        let fid = state
            .editing_feature_id
            .unwrap_or_else(|| ui_state.next_feature_id());
        let existing = state.editing_feature_id.and_then(|id| {
            ui_state.snapshot.features.iter().find_map(|f| match f {
                FeatureNode::CustomScript(fs) if fs.id == id => Some(fs.clone()),
                _ => None,
            })
        });
        let fs_data = CustomScriptData {
            id: fid,
            name: existing.as_ref().map(|e| e.name.clone()).unwrap_or_else(|| format!("{} {}", state.manifest.name, fid)),
            script_uuid: state.manifest.uuid.clone(),
            script_name: state.manifest.name.clone(),
            script_py: state.manifest.script_py.clone(),
            param_values: state.param_values.clone(),
            plane: state.plane.clone(),
            mode: existing.as_ref().map(|e| e.mode).unwrap_or(ExtrudeMode::New),
            target_parts: existing.as_ref().map(|e| e.target_parts.clone()).unwrap_or_default(),
            merge_all: existing.as_ref().map(|e| e.merge_all).unwrap_or(true),
        };
        rpc.send(ClientRequest::UpsertFeature {
            feature: FeatureNode::CustomScript(fs_data),
        });

        // Cache the .py script into <AppData>/Inventia/accounts/<account_id>/custom_scripts/<uuid>.py
        crate::platform::cache_script("default", &state.manifest.uuid, &state.manifest.script_py);

        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }

    if keep_open {
        ui_state.custom_script_dialog = Some(state);
    }
}

fn plane_label(ui_state: &ClientUiState, plane: &SketchPlaneRef) -> String {
    ui_state.plane_ref_label(plane)
}

/// Splits an imported parameter label "Style (0=Round, 1=Square)" into the base label and the
/// option names in index order (empty when the label has no `i=name` list).
pub fn split_param_label(label: &str) -> (String, Vec<String>) {
    let trimmed = label.trim_end();
    if let Some(open) = trimmed.rfind(" (")
        && trimmed.ends_with(')')
    {
        let inner = &trimmed[open + 2..trimmed.len() - 1];
        let mut opts: Vec<(usize, String)> = Vec::new();
        for part in inner.split(", ") {
            let Some((i, name)) = part.split_once('=') else { return (label.to_string(), Vec::new()) };
            let Ok(i) = i.trim().parse::<usize>() else { return (label.to_string(), Vec::new()) };
            opts.push((i, name.trim().to_string()));
        }
        opts.sort_by_key(|o| o.0);
        if !opts.is_empty() && opts.iter().enumerate().all(|(k, o)| o.0 == k) {
            return (trimmed[..open].to_string(), opts.into_iter().map(|o| o.1).collect());
        }
    }
    (label.to_string(), Vec::new())
}

/// Parameter editor by kind (`CustomScriptParamDef.unit`: "mm", "deg", "bool", "enum", "").
fn custom_script_param_widget(
    ui: &mut egui::Ui,
    pdef: &inventia_protocol::CustomScriptParamDef,
    label: &str,
    options: &[String],
    val: &mut f64,
) {
    let (lo, hi) = (pdef.min_val.min(pdef.max_val), pdef.max_val.max(pdef.min_val));
    match pdef.unit.as_str() {
        "bool" => {
            let mut on = *val > 0.5;
            if ui.checkbox(&mut on, "").on_hover_text(label).changed() {
                *val = if on { 1.0 } else { 0.0 };
            }
        }
        "enum" if !options.is_empty() => {
            let idx = (val.round().max(0.0) as usize).min(options.len() - 1);
            egui::ComboBox::from_id_salt(("fs_enum", &pdef.name)).selected_text(options[idx].clone()).width(180.0).show_ui(ui, |ui| {
                for (k, o) in options.iter().enumerate() {
                    if ui.selectable_label(k == idx, o).clicked() {
                        *val = k as f64;
                    }
                }
            });
        }
        "deg" => {
            // Values are stored in degrees, and the script receives degrees.
            ui.add(egui::Slider::new(val, lo..=hi).suffix(" deg").clamping(egui::SliderClamping::Never));
        }
        "mm" => {
            ui.add(egui::Slider::new(val, lo..=hi).suffix(" mm").clamping(egui::SliderClamping::Never));
        }
        _ => {
            let integer = pdef.default_val.fract() == 0.0 && lo.fract() == 0.0 && hi.fract() == 0.0;
            let mut s = egui::Slider::new(val, lo..=hi).clamping(egui::SliderClamping::Never);
            if integer {
                s = s.integer();
            }
            ui.add(s);
        }
    }
}

#[cfg(test)]
mod fs_dialog_tests {
    use super::split_param_label;

    #[test]
    fn enum_and_bool_labels() {
        assert_eq!(split_param_label("Style (0=Round, 1=Square)"), ("Style".to_string(), vec!["Round".to_string(), "Square".to_string()]));
        assert_eq!(split_param_label("Flip (0=no, 1=yes)"), ("Flip".to_string(), vec!["no".to_string(), "yes".to_string()]));
        assert_eq!(split_param_label("Width (outer)"), ("Width (outer)".to_string(), Vec::<String>::new()));
        assert_eq!(split_param_label("Depth"), ("Depth".to_string(), Vec::<String>::new()));
    }
}
#[cfg(test)]
mod dialog_tests {
    use super::*;
    use inventia_math::DatumPlane;
    use inventia_protocol::AssemblyInstance;
    use crate::test_ui::UiHarness;

    fn extrude_ui(rpc: &RpcClientHandle) -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.open_extrude_impl(7, Vec::new(), Vec::new(), None, rpc);
        rpc.take_queued();
        ui
    }

    #[test]
    fn merge_with_all_bodies_clears_the_picked_bodies() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = extrude_ui(&rpc);
        {
            let d = ui.extrude_dialog.as_mut().unwrap();
            d.mode = ExtrudeMode::Add;
            d.merge_all = false;
            d.target_parts = vec![3];
        }
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        h.click_text("Merge with all bodies", |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        let d = ui.extrude_dialog.as_ref().unwrap();
        assert!(d.merge_all);
        assert!(d.target_parts.is_empty(), "ticking 'all' drops the earlier picks");
        let (_, preview) = rpc.take_queued();
        match preview {
            Some(Some(FeatureNode::Extrude(e))) => {
                assert!(e.merge_all);
                assert!(e.target_parts.is_empty());
            }
            other => panic!("expected an Extrude preview, got {other:?}"),
        }
    }

    fn square_sketch(id: u64) -> FeatureNode {
        let mut sk = inventia_protocol::SketchData::new(id, "Sk A".into(), SketchPlaneRef::Datum(DatumPlane::Top));
        sk.visible = true;
        sk.regions = vec![inventia_math::SketchRegion {
            index: 0,
            outer_ccw: Vec::new(),
            holes_ccw: Vec::new(),
            area_mm2: 100.0,
            centroid_uv: inventia_math::DVec2::ZERO,
        }];
        FeatureNode::Sketch(sk)
    }

    #[test]
    fn extrude_profiles_are_a_selection_box_not_a_list() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = extrude_ui(&rpc);
        ui.snapshot.features.push(square_sketch(7));
        ui.extrude_dialog.as_mut().unwrap().selected_regions = vec![RegionRef { sketch_id: 7, region_index: 0, pin: Default::default() }];
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert!(h.has_text("Shapes to use: 1 selected"));
        assert!(h.has_text("Sk A, shape 1 [X]"), "the pick is a chip");
        assert!(!h.has_text("Available Regions"), "no list of every region to click through");
        h.click_text("Sk A, shape 1 [X]", |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert!(ui.extrude_dialog.as_ref().unwrap().selected_regions.is_empty(), "[X] removes the profile");
        let (_, preview) = rpc.take_queued();
        assert!(matches!(preview, Some(Some(FeatureNode::Extrude(_)))), "removing re-previews");
    }

    /// A sketch on a face: "Remove" goes into the part, "Add" out of it. No depth, no Create.
    #[test]
    fn a_cut_from_a_face_goes_into_the_part() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = extrude_ui(&rpc);
        let FeatureNode::Sketch(mut sk) = square_sketch(7) else { unreachable!() };
        sk.plane = inventia_protocol::SketchPlaneRef::PlanarFace { source_face_id: 3, frame: Default::default(), pin: Default::default() };
        ui.snapshot.features.push(FeatureNode::Sketch(sk));
        ui.extrude_dialog.as_mut().unwrap().selected_regions = vec![RegionRef { sketch_id: 7, region_index: 0, pin: Default::default() }];
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        h.click_text("Remove (Cut)", |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        let d = ui.extrude_dialog.as_ref().unwrap();
        assert_eq!((d.depth_mm, d.depth_expr.as_str()), (-25.0, "-25"));
        h.click_text("Add", |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.extrude_dialog.as_ref().unwrap().depth_mm, 25.0);
        rpc.take_queued();
        let d = ui.extrude_dialog.as_mut().unwrap();
        (d.depth_mm, d.depth_expr) = (0.0, "0".into());
        h.press_key(egui::Key::Enter, |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert!(ui.extrude_dialog.is_some() && h.has_text("Give a depth"), "nothing is created without a depth");
        let d = ui.extrude_dialog.as_mut().unwrap();
        (d.depth_mm, d.depth_expr) = (4.0, "4".into());
        h.press_key(egui::Key::Enter, |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert!(ui.extrude_dialog.is_none(), "Enter creates");
        assert!(rpc.take_queued().0.iter().any(|r| matches!(r, ClientRequest::AddExtrude { depth_mm, .. } if *depth_mm == 4.0)));
    }

    #[test]
    fn merge_scope_box_takes_focus_when_clicked_and_lists_no_bodies() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = extrude_ui(&rpc);
        {
            let d = ui.extrude_dialog.as_mut().unwrap();
            d.mode = ExtrudeMode::Add;
            d.merge_all = false;
        }
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert!(h.has_text("Merge Scope (Bodies): 0 selected"));
        assert!(!ui.extrude_dialog.as_ref().unwrap().picking_merge_scope);
        h.click_text("Merge Scope (Bodies)", |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert!(ui.extrude_dialog.as_ref().unwrap().picking_merge_scope, "clicking the box focuses it");
    }

    #[test]
    fn sweep_path_is_a_focusable_box_with_curve_chips() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.features.push(square_sketch(7));
        ui.editing_sweep = Some(crate::ui_state::SweepDialogState {
            path_sketch_id: Some(7),
            path_curve_ids: vec![4],
            ..Default::default()
        });
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_sweep_dialog(ctx, &mut ui, &rpc));
        assert!(!h.has_text("Available Path Curves"), "no collapsible curve list");
        assert!(h.has_text("Sk A Curve #4 [X]"));
        assert_eq!(ui.editing_sweep.as_ref().unwrap().picking_slot, 0);
        h.click_text("Sweep Path (Curves / Edges)", |ctx| draw_sweep_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.editing_sweep.as_ref().unwrap().picking_slot, 1, "the path box takes focus");
        h.click_text("Sk A Curve #4 [X]", |ctx| draw_sweep_dialog(ctx, &mut ui, &rpc));
        assert!(ui.editing_sweep.as_ref().unwrap().path_curve_ids.is_empty());
        h.click_text("Shapes to use", |ctx| draw_sweep_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.editing_sweep.as_ref().unwrap().picking_slot, 0, "the profile box takes focus back");
    }

    fn instance(id: u64, translation_mm: [f64; 3], grounded: bool) -> AssemblyInstance {
        AssemblyInstance {
            instance_id: id,
            name: format!("I{id}"),
            source_tab_id: 1,
            source_part_id: 1,
            translation_mm,
            rotation_deg: [0.0; 3],
            visible: true,
            external_doc_path: None,
            config_overrides: Vec::new(),
            grounded,
            source_version_tag: None,
        }
    }

    fn mate_dialog(a: Option<u64>, b: Option<u64>) -> crate::ui_state::AssemblyMateDialogState {
        let frame = inventia_math::MateFrame::default();
        crate::ui_state::AssemblyMateDialogState {
            editing_mate_id: None,
            name: "M".into(),
            kind: AssemblyMateKind::Fastened,
            instance_a: a,
            connector_a: a.map(|_| frame),
            instance_b: b,
            connector_b: b.map(|_| frame),
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            picking_first: a.is_none(),
        }
    }

    fn mate_ui(dlg: crate::ui_state::AssemblyMateDialogState) -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = vec![instance(1, [0.0; 3], true), instance(2, [50.0, 0.0, 0.0], false)];
        ui.assembly_mate_dialog = Some(dlg);
        ui
    }

    fn pose_of(ui: &ClientUiState, id: u64) -> [f64; 3] {
        ui.snapshot.assembly_instances.iter().find(|i| i.instance_id == id).unwrap().translation_mm
    }

    #[test]
    fn mate_dialog_names_the_assembly_origin_and_never_anchors_to_it() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = mate_ui(mate_dialog(Some(0), None));
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        assert!(h.has_text("Reference A: Origin"));
        assert!(h.has_text("Reference B: [Click reference in 3D]"));
        let frame = inventia_math::MateFrame::default();
        assert!(mate_reference_anchor(&ui, None, 0, &frame).is_none());
    }

    #[test]
    fn picking_both_connectors_previews_the_mate_and_cancel_reverts_it() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = mate_ui(mate_dialog(Some(1), Some(2)));
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        let p = pose_of(&ui, 2);
        assert!(p.iter().all(|v| v.abs() < 1e-3), "instance 2 moved onto instance 1's connector, got {p:?}");
        assert_eq!(pose_of(&ui, 1), [0.0; 3], "the grounded instance stays");
        assert!(rpc.take_queued().0.is_empty(), "previewing sends nothing to the server");
        h.click_text("Cancel", |ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        assert!(ui.assembly_mate_dialog.is_none());
        assert_eq!(pose_of(&ui, 2), [50.0, 0.0, 0.0], "cancel puts the part back");
        assert!(ui.mate_preview.is_none());
    }

    #[test]
    fn one_connector_alone_does_not_move_anything() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = mate_ui(mate_dialog(Some(1), None));
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        assert_eq!(pose_of(&ui, 2), [50.0, 0.0, 0.0]);
        assert!(ui.mate_preview.is_none());
    }

    #[test]
    fn rotate_90_button_advances_the_angle_and_wraps() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = mate_ui(mate_dialog(Some(1), Some(2)));
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        let before = ui.mate_preview.as_ref().unwrap().key.clone();
        for expected in [90.0, 180.0, 270.0, 0.0] {
            h.click_text("+90", |ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
            assert_eq!(ui.assembly_mate_dialog.as_ref().unwrap().angle_deg, expected);
        }
        h.click_text("+90", |ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.assembly_mate_dialog.as_ref().unwrap().angle_deg, 90.0);
        assert_ne!(ui.mate_preview.as_ref().unwrap().key, before, "the live preview is re-solved for the new angle");
    }

    #[test]
    fn applying_the_mate_keeps_the_previewed_poses_until_the_server_answers() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = mate_ui(mate_dialog(Some(1), Some(2)));
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        h.click_text("Apply Mate", |ctx| draw_assembly_mate_dialog(ctx, &mut ui, &rpc));
        let (sent, _) = rpc.take_queued();
        assert!(matches!(sent.as_slice(), [ClientRequest::UpsertAssemblyMate { .. }]));
        assert!(pose_of(&ui, 2).iter().all(|v| v.abs() < 1e-3));
        assert!(ui.mate_preview.is_none());
    }

    #[test]
    fn movement_relation_mates_are_selection_boxes_not_dropdowns() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.assembly_mates = vec![
            AssemblyMateSpec { id: 10, name: "Pin".into(), kind: AssemblyMateKind::Revolute, ..Default::default() },
            AssemblyMateSpec { id: 11, name: "Rail".into(), kind: AssemblyMateKind::Slider, ..Default::default() },
        ];
        ui.movement_relation_dialog = Some((1, 10, 0, 2.0, false));
        ui.movement_relation_slot = 0;
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_movement_relation_dialog(ctx, &mut ui, &rpc));
        assert!(h.has_text("Mate 1: 1 selected"));
        assert!(h.has_text("[Revolute] Pin [X]"));
        assert!(h.has_text("Mate 2: 0 selected"));
        // Clicking the empty second box gives it focus.
        h.click_text("Mate 2", |ctx| draw_movement_relation_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.movement_relation_slot, 1);
        // [X] empties the first slot.
        h.click_text("[Revolute] Pin [X]", |ctx| draw_movement_relation_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.movement_relation_dialog.map(|d| (d.1, d.2)), Some((0, 0)));
    }

    /// Click the depth, type 12, Enter: 12 mm, whatever stood there.
    #[test]
    fn typing_an_extrude_depth_replaces_the_old_one() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = extrude_ui(&rpc);
        ui.extrude_dialog.as_mut().unwrap().depth_mm = 25.0;
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        let depth = h.find_exact("25").expect("the depth is shown");
        h.click_at(depth.center(), |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        for k in ["1", "2"] {
            h.frame(vec![egui::Event::Text(k.into())], |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        }
        h.press_key(egui::Key::Enter, |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.extrude_dialog.as_ref().unwrap().depth_mm, 12.0);

        // Emptying the field first works as well.
        let depth = h.find_exact("12").unwrap();
        h.click_at(depth.center(), |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        h.press_key(egui::Key::Backspace, |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.extrude_dialog.as_ref().unwrap().depth_expr, "");
        h.frame(vec![egui::Event::Text("7".into())], |ctx| draw_extrude_dialog(ctx, &mut ui, &rpc));
        assert_eq!(ui.extrude_dialog.as_ref().unwrap().depth_mm, 7.0);
    }
}
