#![forbid(unsafe_code)]
//! Tree rows of the default origin geometry (Top / Front / Right planes, origin point, X / Y / Z
//! axes) shared by Part Studio and Assembly trees: selection (Ctrl multi-select), rename
//! (double-click / F2 / context menu) and hide / show (row button / context menu, applied to
//! the whole datum selection as ONE undo step). Names and visibility live in the tab's
//! document state (`SetDatumDisplay`).

use egui::{Color32, RichText};
use inventia_math::PlaneFrame3;
use inventia_protocol::{ClientRequest, DatumKind, SketchPlaneRef};
use inventia_render::OrbitCamera;

use crate::connector_tree::{KeepPlane, plane_hide_requests};
use crate::plane_resize::PlaneTarget;
use crate::rpc_client::RpcClientHandle;
use crate::ui_state::ClientUiState;
use crate::widgets::WindowPlacement as _;

/// Datums a row action applies to: the datum selection when `kind` is part of it, else `kind`.
pub fn action_targets(selected: &[DatumKind], kind: DatumKind) -> Vec<DatumKind> {
    if selected.contains(&kind) { selected.to_vec() } else { vec![kind] }
}

/// Row click: plain replaces the whole selection, Ctrl / Shift toggles (see
/// [`ClientUiState::click_datum`]).
pub fn click_datum(ui_state: &mut ClientUiState, kind: DatumKind, toggle: bool) {
    ui_state.click_datum(kind, crate::selection::ClickMode::from_modifiers(toggle, false));
    pick_datum_for_mate_dialog(ui_state, kind);
}

/// Mate frame (assembly world, instance 0 = the assembly origin) of an origin datum.
pub fn datum_mate_frame(kind: DatumKind) -> inventia_math::MateFrame {
    use inventia_math::MateFrame;
    match kind {
        DatumKind::Origin => MateFrame::default(),
        DatumKind::AxisX => MateFrame::new([0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        DatumKind::AxisY => MateFrame::new([0.0; 3], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        DatumKind::AxisZ => MateFrame::new([0.0; 3], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        DatumKind::Top => MateFrame::new([0.0; 3], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        DatumKind::Front => MateFrame::new([0.0; 3], [0.0, -1.0, 0.0], [1.0, 0.0, 0.0]),
        DatumKind::Right => MateFrame::new([0.0; 3], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
    }
}

/// While the assembly mate dialog is open, an origin datum click fills the active slot with
/// the assembly origin (instance 0) and that datum's frame. Returns `true` if it did.
pub fn pick_datum_for_mate_dialog(ui_state: &mut ClientUiState, kind: DatumKind) -> bool {
    let Some(dlg) = &mut ui_state.assembly_mate_dialog else { return false };
    let frame = datum_mate_frame(kind);
    if dlg.picking_first || dlg.instance_a.is_none() {
        dlg.instance_a = Some(0);
        dlg.connector_a = Some(frame);
        dlg.picking_first = false;
    } else {
        dlg.instance_b = Some(0);
        dlg.connector_b = Some(frame);
    }
    ui_state.overlay_dirty = true;
    true
}

fn send_plane_hides(rpc: &RpcClientHandle, ui_state: &ClientUiState, keep: KeepPlane) {
    for r in plane_hide_requests(ui_state, &ui_state.snapshot.features, Some(keep)) {
        rpc.send(r);
    }
}

/// "Hide (n)" / "Show (n)" / rename / reset-size entries for the datum selection (viewport
/// context menu). Returns `true` if an entry was clicked. Nothing is drawn without datums.
pub fn datum_context_items(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) -> bool {
    let Some(&last) = ui_state.selected_datums.last() else { return false };
    let targets = ui_state.selected_datums.clone();
    let n = targets.len();
    let label = if n > 1 { format!("{n} datums") } else { ui_state.datum_name(last) };
    ui.label(RichText::new(label).strong());
    let any_shown = targets.iter().any(|&k| ui_state.datum_shown(k));
    let mut clicked = false;
    if ui.button(if any_shown { "Hide" } else { "Show" }).clicked() {
        ui_state.set_datums_visible(rpc, targets, !any_shown);
        clicked = true;
    }
    if n == 1 && last.plane().is_some() {
        if ui.button("Hide Other Planes").clicked() {
            send_plane_hides(rpc, ui_state, KeepPlane::Datum(last));
            clicked = true;
        }
        if ui.button("Hide All Planes").clicked() {
            for r in plane_hide_requests(ui_state, &ui_state.snapshot.features, None) {
                rpc.send(r);
            }
            clicked = true;
        }
    }
    let editable = !ui_state.is_read_only();
    if n == 1 && ui.add_enabled(editable, egui::Button::new("Rename...")).clicked() {
        ui_state.rename_datum_dialog = Some((last, ui_state.datum_name(last)));
        clicked = true;
    }
    if n == 1 && last.plane().is_some() && ui.add_enabled(editable, egui::Button::new("Reset Plane Size")).clicked() {
        rpc.send(crate::plane_resize::reset_size_request(ui_state, PlaneTarget::Datum(last)));
        clicked = true;
    }
    ui.separator();
    clicked
}

fn tag(kind: DatumKind) -> &'static str {
    match kind {
        DatumKind::Top | DatumKind::Front | DatumKind::Right => "[Pl]",
        DatumKind::Origin => "[O]",
        DatumKind::AxisX | DatumKind::AxisY | DatumKind::AxisZ => "[Ax]",
    }
}

/// Draws the seven origin rows. `camera` enables the Part Studio sketch / plane actions.
pub fn draw_datum_rows(ui: &mut egui::Ui, ui_state: &mut ClientUiState, mut camera: Option<&mut OrbitCamera>, rpc: &RpcClientHandle) {
    let read_only = ui_state.is_read_only();
    for kind in DatumKind::ALL {
        let name = ui_state.datum_name(kind);
        let vis = ui_state.datum_shown(kind);
        let selected = ui_state.selected_datums.contains(&kind);
        let row_rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), 20.0));
        let row_hovered = ui.rect_contains_pointer(row_rect);

        ui.horizontal(|ui| {
            let mut text = RichText::new(format!("{} {name}", tag(kind)));
            if !vis {
                text = text.color(Color32::from_rgb(120, 124, 132)).italics();
            }
            let resp = ui.selectable_label(selected, text);
            if resp.clicked() && kind == DatumKind::Origin && ui_state.creating_mate_reference_part_studio && !ui_state.snapshot.is_assembly {
                crate::inspector_panels::lock_new_mate_reference_on_origin(ui_state);
            } else if resp.clicked()
                && let Some(plane) = kind.plane()
                && !ui_state.sketch_changing_plane
                && crate::viewport_input::select_plane_in_sketch(
                    ui_state,
                    inventia_protocol::ExternalRefSource::DatumPlane { plane },
                    &PlaneFrame3::from_datum(plane),
                    &name,
                )
            {
                // Taken as a line of the open sketch.
            } else if resp.clicked()
                && let Some(plane) = kind.plane()
                && ui_state.modelling_dialog.as_mut().is_some_and(|d| d.click_datum_plane(plane, rpc))
            {
                ui_state.overlay_dirty = true;
            } else if resp.clicked() || (resp.secondary_clicked() && !selected) {
                let toggle = resp.clicked() && (ui_state.ctrl_held || ui_state.shift_held || ui.input(|i| i.modifiers.command || i.modifiers.shift));
                click_datum(ui_state, kind, toggle);
            }
            if resp.double_clicked() && !read_only {
                ui_state.rename_datum_dialog = Some((kind, name.clone()));
            }

            resp.context_menu(|ui| {
                let targets = action_targets(&ui_state.selected_datums, kind);
                let n = targets.len();
                let suffix = if n > 1 { format!(" ({n})") } else { String::new() };
                if ui.add_enabled(!read_only, egui::Button::new("Rename...")).clicked() {
                    ui_state.rename_datum_dialog = Some((kind, name.clone()));
                    ui.close_menu();
                }
                // View only: hide / show are client-local (view_only.rs), so they stay enabled.
                if ui.button(format!("Hide{suffix}")).clicked() {
                    ui_state.set_datums_visible(rpc, targets.clone(), false);
                    ui.close_menu();
                }
                if ui.button(format!("Show{suffix}")).clicked() {
                    ui_state.set_datums_visible(rpc, targets, true);
                    ui.close_menu();
                }
                if let Some(plane) = kind.plane() {
                    if ui.button("Hide Other Planes").clicked() {
                        send_plane_hides(rpc, ui_state, KeepPlane::Datum(kind));
                        ui.close_menu();
                    }
                    if ui.button("Hide All Planes").clicked() {
                        for r in plane_hide_requests(ui_state, &ui_state.snapshot.features, None) {
                            rpc.send(r);
                        }
                        ui.close_menu();
                    }
                    if ui.add_enabled(!read_only, egui::Button::new("Reset Plane Size")).clicked() {
                        rpc.send(crate::plane_resize::reset_size_request(ui_state, PlaneTarget::Datum(kind)));
                        ui.close_menu();
                    }
                    if let Some(cam) = camera.as_deref_mut() {
                        ui.separator();
                        if ui.add_enabled(!read_only, egui::Button::new("Create Sketch")).clicked() {
                            ui_state.start_sketch_on_plane(SketchPlaneRef::Datum(plane), cam);
                            ui.close_menu();
                        }
                        if ui.add_enabled(!read_only, egui::Button::new("+ Offset Plane")).clicked() {
                            ui_state.open_plane_dialog_with_base(SketchPlaneRef::Datum(plane));
                            ui.close_menu();
                        }
                    }
                }
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if row_hovered || !vis {
                    let vis_text = if vis { "Hide" } else { "Show" };
                    if ui.small_button(vis_text).on_hover_text("Toggle visibility (applies to the datum selection)").clicked() {
                        ui_state.set_datums_visible(rpc, action_targets(&ui_state.selected_datums, kind), !vis);
                    }
                }
            });
        });
    }
}

/// F2 on a tree datum selection opens the rename dialog (not while a text field has focus).
pub fn handle_rename_key(ui: &egui::Ui, ui_state: &mut ClientUiState) {
    let ctx = ui.ctx();
    if ctx.memory(|m| m.focused()).is_some_and(|f| egui::TextEdit::load_state(ctx, f).is_some()) {
        return;
    }
    if ui_state.rename_datum_dialog.is_none()
        && !ui_state.is_read_only()
        && ctx.input(|i| i.key_pressed(egui::Key::F2))
        && let Some(&kind) = ui_state.selected_datums.last()
    {
        ui_state.rename_datum_dialog = Some((kind, ui_state.datum_name(kind)));
    }
}

/// Modal rename of a datum. Enter / [V] commits; a blank name restores the default.
pub fn draw_rename_dialog(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some((kind, mut name)) = ui_state.rename_datum_dialog.take() else { return };
    let mut close = false;
    let mut commit = false;
    egui::Window::new("Rename")
        .id(egui::Id::new("rename_datum_dialog"))
        .open_at(ctx, egui::Id::new("rename_datum_dialog"), egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.label(RichText::new(format!("Default: {}", kind.default_name())).weak());
            ui.horizontal(|ui| {
                ui.label("Name:");
                let resp = ui.text_edit_singleline(&mut name);
                if !resp.has_focus() && !resp.lost_focus() {
                    resp.request_focus();
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    commit = true;
                }
            });
            ui.horizontal(|ui| {
                if ui.button("Rename").clicked() {
                    commit = true;
                }
                if ui.button("Reset").on_hover_text("Restore the default name").clicked() {
                    name.clear();
                    commit = true;
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }
            });
        });
    if commit {
        rpc.send(ClientRequest::SetDatumDisplay {
            tab_id: ui_state.snapshot.active_tab_id,
            datums: vec![kind],
            name: Some(name),
            visible: None,
            bounds_mm: None,
        });
    } else if !close {
        ui_state.rename_datum_dialog = Some((kind, name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_apply_to_selection_only_when_row_is_in_it() {
        let sel = [DatumKind::Top, DatumKind::AxisX];
        assert_eq!(action_targets(&sel, DatumKind::AxisX), sel.to_vec());
        assert_eq!(action_targets(&sel, DatumKind::Origin), vec![DatumKind::Origin]);
        assert_eq!(action_targets(&[], DatumKind::Front), vec![DatumKind::Front]);
    }

    #[test]
    fn click_mirrors_plane_datums_into_selected_datum() {
        let mut ui = ClientUiState::default();
        click_datum(&mut ui, DatumKind::AxisZ, false);
        assert_eq!(ui.selected_datum, None);
        click_datum(&mut ui, DatumKind::Front, true);
        assert_eq!(ui.selected_datums, vec![DatumKind::AxisZ, DatumKind::Front]);
        assert_eq!(ui.selected_datum, Some(inventia_math::DatumPlane::Front));
        click_datum(&mut ui, DatumKind::Right, false);
        assert_eq!(ui.selected_datums, vec![DatumKind::Right]);
        assert_eq!(ui.selected_datum, Some(inventia_math::DatumPlane::Right));

        // A tool set another plane directly: it replaces the datum selection.
        ui.selected_datum = Some(inventia_math::DatumPlane::Top);
        ui.sync_datum_selection();
        assert_eq!(ui.selected_datums, vec![DatumKind::Top]);
        // A tool cleared the plane: axes stay, planes go.
        ui.selected_datums.push(DatumKind::AxisY);
        ui.selected_datum = None;
        ui.sync_datum_selection();
        assert_eq!(ui.selected_datums, vec![DatumKind::AxisY]);
    }

    #[test]
    fn datum_clicks_follow_the_shared_selection_rule() {
        use crate::selection::{ClickMode, ClickTarget, FaceKey};
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = vec![crate::assembly_drag::tests::inst(4, [0.0; 3], [0.0; 3])];
        ui.selected_faces = vec![FaceKey::instance(4, 1)];
        ui.selected_mate_ids = vec![9];

        // Plain datum click replaces faces / mates.
        ui.click_datum(DatumKind::Top, ClickMode::Replace);
        assert!(ui.selected_faces.is_empty() && ui.selected_mate_ids.is_empty());
        // Ctrl adds, Ctrl again removes.
        ui.click_datum(DatumKind::AxisX, ClickMode::Toggle);
        assert_eq!(ui.selected_datums, vec![DatumKind::Top, DatumKind::AxisX]);
        ui.click_datum(DatumKind::Top, ClickMode::Toggle);
        assert_eq!((ui.selected_datums.clone(), ui.selected_datum), (vec![DatumKind::AxisX], None));

        // Ctrl-click on geometry keeps datums; a plain click on geometry replaces them.
        ui.apply_assembly_click(ClickTarget::Face(FaceKey::instance(4, 1)), ClickMode::Toggle);
        assert_eq!(ui.selected_datums, vec![DatumKind::AxisX]);
        ui.apply_assembly_click(ClickTarget::Instance(4), ClickMode::Replace);
        assert!(ui.selected_datums.is_empty());

        // Snapshots keep datums (they always exist); tab / document switches clear them.
        ui.click_datum(DatumKind::Front, ClickMode::Replace);
        ui.prune_stale_selection();
        assert_eq!((ui.selected_datums.clone(), ui.selected_datum), (vec![DatumKind::Front], Some(inventia_math::DatumPlane::Front)));
        ui.clear_all_selection();
        assert!(ui.selected_datums.is_empty() && ui.selected_datum.is_none());
    }

    #[test]
    fn part_studio_plain_clicks_replace_datums() {
        use crate::selection::ClickMode;
        let mut ui = ClientUiState::default();
        ui.click_datum(DatumKind::Top, ClickMode::Replace);
        ui.click_datum(DatumKind::Origin, ClickMode::Toggle);
        ui.selected_part_ids = vec![3];
        // Plain datum click replaces parts too.
        ui.click_datum(DatumKind::Right, ClickMode::Replace);
        assert!(ui.selected_part_ids.is_empty());
        assert_eq!(ui.selected_datums, vec![DatumKind::Right]);
        // Escape / empty click / tool clears both the list and the plane mirror.
        ui.clear_datum_selection();
        assert!(ui.selected_datums.is_empty() && ui.selected_datum.is_none());
    }

    #[test]
    fn origin_click_fills_the_active_mate_dialog_slot() {
        use crate::ui_state::AssemblyMateDialogState;
        let mut ui = ClientUiState::default();
        ui.assembly_mate_dialog = Some(AssemblyMateDialogState {
            editing_mate_id: None,
            name: "M".into(),
            kind: inventia_math::AssemblyMateKind::Fastened,
            instance_a: None,
            connector_a: None,
            instance_b: None,
            connector_b: None,
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            picking_first: true,
        });
        click_datum(&mut ui, DatumKind::Origin, false);
        let dlg = ui.assembly_mate_dialog.as_ref().unwrap();
        assert_eq!(dlg.instance_a, Some(0));
        assert_eq!(dlg.connector_a, Some(inventia_math::MateFrame::default()));
        assert!(!dlg.picking_first);
        click_datum(&mut ui, DatumKind::Origin, false);
        let dlg = ui.assembly_mate_dialog.as_ref().unwrap();
        assert_eq!(dlg.instance_b, Some(0));
        assert_eq!(dlg.connector_b, Some(inventia_math::MateFrame::default()));
    }

    #[test]
    fn datums_are_not_deleted() {
        let mut ui = ClientUiState::default();
        ui.click_datum(DatumKind::Right, crate::selection::ClickMode::Replace);
        assert!(crate::viewport_input::delete_selection_request(&ui).is_none());
    }

    #[test]
    fn datum_plane_hide_other_sends_one_set_datum_display() {
        let rpc = RpcClientHandle::detached_for_test();
        let ui = ClientUiState::default();
        send_plane_hides(&rpc, &ui, KeepPlane::Datum(DatumKind::Front));
        let (reqs, _) = rpc.take_queued();
        assert!(
            matches!(reqs.as_slice(), [ClientRequest::SetDatumDisplay { datums, visible: Some(false), .. }]
                if *datums == vec![DatumKind::Top, DatumKind::Right]),
            "got {reqs:?}"
        );
    }
}
