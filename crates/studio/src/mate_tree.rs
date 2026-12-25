#![forbid(unsafe_code)]
//! Assembly mate rows of the tree: select, Show / Hide (draws the mate's two connector frames
//! in the viewport), Hide Other / Hide All Mates, and "click a mate to fill the focused slot"
//! of the movement relation / replicate dialogs (no mate lists to pick from).

use egui::RichText;
use inventia_math::AssemblyMateSpec;
use inventia_protocol::{ClientRequest, TreeFolder};

use crate::rpc_client::RpcClientHandle;
use crate::ui_state::{AssemblyMateDialogState, ClientUiState};

/// Mates that touch a replicated instance of `folder` (they go away with the folder), in
/// snapshot order.
pub fn replicate_folder_mate_ids(ui: &ClientUiState, folder: &TreeFolder) -> Vec<u64> {
    ui.snapshot
        .assembly_mates
        .iter()
        .filter(|m| folder.item_ids.contains(&m.instance_a) || folder.item_ids.contains(&m.instance_b))
        .map(|m| m.id)
        .collect()
}

/// Delete on a Replicate folder row: the folder plus its child instances and mates.
pub fn replicate_delete_request(ui: &ClientUiState, folder: &TreeFolder) -> ClientRequest {
    ClientRequest::DeleteItems {
        instance_ids: folder
            .item_ids
            .iter()
            .copied()
            .filter(|id| ui.snapshot.assembly_instances.iter().any(|i| i.instance_id == *id))
            .collect(),
        mate_ids: replicate_folder_mate_ids(ui, folder),
        feature_ids: Vec::new(),
        folder_ids: vec![folder.id],
        connector_ids: Vec::new(),
    }
}

pub fn mate_shown(ui: &ClientUiState, id: u64) -> bool {
    ui.shown_mate_ids.contains(&id)
}

pub fn toggle_mate_shown(ui: &mut ClientUiState, id: u64) {
    if let Some(pos) = ui.shown_mate_ids.iter().position(|m| *m == id) {
        ui.shown_mate_ids.remove(pos);
    } else {
        ui.shown_mate_ids.push(id);
    }
    ui.overlay_dirty = true;
}

/// Hide Other (`keep = Some(id)`) / Hide All (`keep = None`) mates.
pub fn hide_other_mates(ui: &mut ClientUiState, keep: Option<u64>) {
    ui.shown_mate_ids.retain(|id| Some(*id) == keep);
    ui.overlay_dirty = true;
}

/// Clicking a mate while the movement relation or replicate dialog is open fills the dialog's
/// focused mate slot. Returns `true` when a dialog took the pick.
pub fn pick_mate_for_dialogs(ui: &mut ClientUiState, mate_id: u64) -> bool {
    let Some(mate) = ui.snapshot.assembly_mates.iter().find(|m| m.id == mate_id).cloned() else { return false };
    if mate.is_movement_relation() {
        return false;
    }
    if let Some(dlg) = &mut ui.movement_relation_dialog {
        if ui.movement_relation_slot == 0 {
            dlg.1 = mate_id;
        } else {
            dlg.2 = mate_id;
        }
        ui.movement_relation_slot = 1 - ui.movement_relation_slot.min(1);
        return true;
    }
    if let Some(dlg) = &mut ui.assembly_replicate_dialog {
        dlg.set_seed_mate(&mate);
        return true;
    }
    false
}

fn edit_dialog_for(mate: &AssemblyMateSpec) -> AssemblyMateDialogState {
    AssemblyMateDialogState {
        editing_mate_id: Some(mate.id),
        name: mate.name.clone(),
        kind: mate.kind,
        instance_a: Some(mate.instance_a),
        connector_a: Some(mate.connector_a),
        instance_b: Some(mate.instance_b),
        connector_b: Some(mate.connector_b),
        offset_mm: mate.offset_mm,
        angle_deg: mate.angle_deg,
        flipped: mate.flipped,
        picking_first: false,
    }
}

/// One mate row. `order` is every mate id in display order (Shift range selection).
pub fn draw_mate_row(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle, mate: &AssemblyMateSpec, order: &[u64]) {
    ui.horizontal(|ui| {
        crate::tree_panel::mate_status_marker(ui, mate.status.as_deref());
        let instance_name = |id: u64| -> String {
            ui_state
                .snapshot
                .assembly_instances
                .iter()
                .find(|i| i.instance_id == id)
                .map_or_else(|| "?".to_string(), |i| i.name.clone())
        };
        let is_rel = mate.is_movement_relation();
        let label = if is_rel {
            let badge = match mate.movement_relation_info().map(|(c, ..)| c) {
                Some(1) => "[Gear] ",
                Some(2) => "[Linear] ",
                Some(3) => "[RackPinion] ",
                _ => "[Relation] ",
            };
            format!("{badge}{}", mate.name)
        } else {
            format!("[{:?}] {} ({} <-> {})", mate.kind, mate.name, instance_name(mate.instance_a), instance_name(mate.instance_b))
        };
        let shown = mate_shown(ui_state, mate.id);
        let text = if shown { RichText::new(label) } else { RichText::new(label).color(egui::Color32::from_rgb(170, 174, 182)) };

        // Click selects (Ctrl toggles, Shift extends; Delete removes all selected mates) and
        // fills the focused slot of an open movement relation / replicate dialog.
        let is_sel = ui_state.selected_mate_ids.contains(&mate.id);
        let mut resp = crate::widgets::row_label(ui, is_sel, text, 0.0);
        if let Some(status) = mate.status.as_deref().filter(|s| !s.trim().is_empty()) {
            resp = resp.on_hover_text(status);
        }
        if resp.clicked() || (resp.secondary_clicked() && !is_sel) {
            let anchor = ui_state.selected_mate_ids.last().copied();
            let (ctrl, shift) = if resp.clicked() { (ui_state.ctrl_held, ui_state.shift_held) } else { (false, false) };
            if !ctrl && !shift {
                // Plain click replaces the whole selection (geometry too).
                ui_state.selected_instance_ids.clear();
                ui_state.selected_instance_id = None;
                ui_state.selected_faces.clear();
                ui_state.selected_edges.clear();
                ui_state.clear_datum_selection();
                ui_state.geometry_dirty = true;
            }
            crate::tree_panel::click_select(&mut ui_state.selected_mate_ids, anchor, mate.id, order, ctrl, shift);
            ui_state.overlay_dirty = true;
            if resp.clicked() {
                pick_mate_for_dialogs(ui_state, mate.id);
            }
        }
        if resp.double_clicked() && !ui_state.is_read_only() {
            if is_rel {
                ui_state.movement_relation_dialog = mate.movement_relation_info();
            } else {
                ui_state.close_all_dialogs(rpc);
                ui_state.assembly_mate_dialog = Some(edit_dialog_for(mate));
                ui_state.overlay_dirty = true;
            }
        }

        resp.context_menu(|ui| {
            if ui.button(if shown { "Hide Mate" } else { "Show Mate" }).clicked() {
                toggle_mate_shown(ui_state, mate.id);
                ui.close_menu();
            }
            if ui.button("Hide Other Mates").clicked() {
                hide_other_mates(ui_state, Some(mate.id));
                // Hide Other keeps this one shown.
                if !mate_shown(ui_state, mate.id) {
                    ui_state.shown_mate_ids.push(mate.id);
                }
                ui.close_menu();
            }
            if ui.button("Hide All Mates").clicked() {
                hide_other_mates(ui_state, None);
                ui.close_menu();
            }
            ui.separator();
            // View only: showing mates is client-local; editing them is disabled.
            let editable = !ui_state.is_read_only();
            if is_rel {
                if ui.add_enabled(editable, egui::Button::new("Edit Relation...")).clicked() {
                    ui_state.movement_relation_dialog = mate.movement_relation_info();
                    ui.close_menu();
                }
            } else {
                if ui.add_enabled(editable, egui::Button::new("Edit Mate...")).clicked() {
                    ui_state.close_all_dialogs(rpc);
                    ui_state.assembly_mate_dialog = Some(edit_dialog_for(mate));
                    ui.close_menu();
                }
                if ui.add_enabled(editable, egui::Button::new("Flip Primary Axis (Z)")).clicked() {
                    let mut updated = mate.clone();
                    updated.flipped = !updated.flipped;
                    rpc.send(ClientRequest::UpsertAssemblyMate { mate: updated });
                    ui.close_menu();
                }
            }
            ui.separator();
            let n_sel = ui_state.selected_mate_ids.len() + ui_state.selected_instance_set().len();
            let label = if n_sel > 1 { format!("[-] Delete ({n_sel})") } else { "[-] Delete Mate".to_string() };
            if ui.add_enabled(editable, egui::Button::new(label)).clicked() {
                if !ui_state.selected_mate_ids.contains(&mate.id) {
                    ui_state.selected_mate_ids = vec![mate.id];
                }
                crate::viewport_input::delete_selection(ui_state, rpc);
                ui.close_menu();
            }
        });

        if (resp.hovered() || !shown) && ui.small_button(if shown { "Hide" } else { "Show" }).on_hover_text("Toggle mate visibility in the viewport").clicked() {
            toggle_mate_shown(ui_state, mate.id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::AssemblyInstance;

    fn inst(id: u64) -> AssemblyInstance {
        AssemblyInstance {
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

    fn mate(id: u64, a: u64, b: u64) -> AssemblyMateSpec {
        AssemblyMateSpec { id, name: format!("M{id}"), instance_a: a, instance_b: b, ..Default::default() }
    }

    fn state() -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = (1..=4).map(inst).collect();
        ui.snapshot.assembly_mates = vec![mate(10, 1, 2), mate(11, 3, 2), mate(12, 4, 2)];
        ui
    }

    #[test]
    fn mates_toggle_and_hide_other_hide_all() {
        let mut ui = state();
        toggle_mate_shown(&mut ui, 10);
        toggle_mate_shown(&mut ui, 11);
        assert!(mate_shown(&ui, 10) && mate_shown(&ui, 11) && !mate_shown(&ui, 12));
        hide_other_mates(&mut ui, Some(10));
        assert_eq!(ui.shown_mate_ids, vec![10]);
        hide_other_mates(&mut ui, None);
        assert!(ui.shown_mate_ids.is_empty());
        toggle_mate_shown(&mut ui, 12);
        toggle_mate_shown(&mut ui, 12);
        assert!(!mate_shown(&ui, 12));
    }

    #[test]
    fn clicking_mates_fills_the_focused_movement_relation_slot() {
        let mut ui = state();
        assert!(!pick_mate_for_dialogs(&mut ui, 10), "no dialog open: nothing to fill");
        ui.movement_relation_dialog = Some((1, 0, 0, 2.0, false));
        ui.movement_relation_slot = 0;
        assert!(pick_mate_for_dialogs(&mut ui, 10));
        assert_eq!(ui.movement_relation_dialog.map(|d| (d.1, d.2)), Some((10, 0)));
        assert_eq!(ui.movement_relation_slot, 1, "focus moves to the other slot");
        assert!(pick_mate_for_dialogs(&mut ui, 11));
        assert_eq!(ui.movement_relation_dialog.map(|d| (d.1, d.2)), Some((10, 11)));
        // Explicitly focusing slot 0 and clicking replaces Mate 1.
        ui.movement_relation_slot = 0;
        assert!(pick_mate_for_dialogs(&mut ui, 12));
        assert_eq!(ui.movement_relation_dialog.map(|d| (d.1, d.2)), Some((12, 11)));
    }

    #[test]
    fn clicking_a_mate_sets_the_replicate_seed() {
        let mut ui = state();
        ui.assembly_replicate_dialog = Some(crate::replicate::ReplicateDialogState::default());
        assert!(pick_mate_for_dialogs(&mut ui, 11));
        let dlg = ui.assembly_replicate_dialog.as_ref().unwrap();
        assert_eq!((dlg.seed_mate_id, dlg.source_instance_id), (Some(11), Some(3)));
    }

    #[test]
    fn replicate_folder_delete_lists_folder_instances_and_mates() {
        let ui = state();
        let folder = TreeFolder { id: 50, name: "Replicate x".into(), kind: "replicate".into(), item_ids: vec![3, 4], collapsed: false };
        match replicate_delete_request(&ui, &folder) {
            ClientRequest::DeleteItems { instance_ids, mate_ids, folder_ids, .. } => {
                assert_eq!(instance_ids, vec![3, 4]);
                assert_eq!(mate_ids, vec![11, 12]);
                assert_eq!(folder_ids, vec![50]);
            }
            other => panic!("{other:?}"),
        }
    }
}
