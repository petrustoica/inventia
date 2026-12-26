#![forbid(unsafe_code)]

use egui::{Color32, RichText, Stroke};
use inventia_protocol::{
    AssemblyInstance, BooleanOp, ClientRequest, ExtrudeMode, FaceSurfaceKind, FeatureId, FeatureNode,
    PartId, TreeFolder,
};
use inventia_render::OrbitCamera;

use crate::inspector_panels::draw_assembly_instance_panel;
use crate::launcher::{pick_save_dxf_dialog, pick_save_step_dialog};
use crate::rpc_client::RpcClientHandle;
use crate::ui_state::{
    BooleanDialogState, ChamferDialogState, ClientUiState,
    ExtrudeDialogState, FilletDialogState, MirrorDialogState, PlaneDialogState, RevolveDialogState,
    SweepDialogState,
};
use crate::widgets::WindowPlacement as _;

pub fn draw_tree_panel(
    ui: &mut egui::Ui,
    ui_state: &mut ClientUiState,
    camera: &mut OrbitCamera,
    rpc: &RpcClientHandle,
) {
    draw_reference_updates(ui, ui_state, rpc);
    handle_tree_delete_key(ui, ui_state, rpc);
    ui_state.sync_datum_selection();
    crate::datum_tree::handle_rename_key(ui, ui_state);
    crate::datum_tree::draw_rename_dialog(ui.ctx(), ui_state, rpc);
    if ui_state.snapshot.is_assembly {
        draw_assembly_tree_panel(ui, ui_state, rpc);
        return;
    }

    draw_part_studio_tree_panel(ui, ui_state, camera, rpc);
}

/// Delete / Backspace while a tree row has keyboard focus. The window-level shortcut handler
/// does not see the key then (egui consumes it while any widget is focused), so the tree
/// deletes the whole selection itself. Never fires while a text field is being edited.
fn handle_tree_delete_key(ui: &egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    if ui_state.is_read_only() {
        return;
    }
    let ctx = ui.ctx();
    let Some(focused) = ctx.memory(|m| m.focused()) else { return };
    if egui::TextEdit::load_state(ctx, focused).is_some() {
        return;
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace)) {
        crate::viewport_input::delete_selection(ui_state, rpc);
    }
}

/// Click selection for list rows: plain replaces, Ctrl toggles, Shift adds the range from
/// the anchor (`order` is the visible row order).
pub(crate) fn click_select<T: PartialEq + Copy>(selected: &mut Vec<T>, anchor: Option<T>, id: T, order: &[T], ctrl: bool, shift: bool) {
    if ctrl {
        if let Some(pos) = selected.iter().position(|x| *x == id) {
            selected.remove(pos);
        } else {
            selected.push(id);
        }
    } else if shift
        && let Some(a) = anchor
        && let (Some(i0), Some(i1)) = (order.iter().position(|x| *x == a), order.iter().position(|x| *x == id))
    {
        for x in &order[i0.min(i1)..=i0.max(i1)] {
            if !selected.contains(x) {
                selected.push(*x);
            }
        }
    } else {
        selected.clear();
        selected.push(id);
    }
}

/// Warning marker + tooltip for mates whose `status` reports a problem.
pub(crate) fn mate_status_marker(ui: &mut egui::Ui, status: Option<&str>) {
    let Some(status) = status.filter(|s| !s.trim().is_empty()) else { return };
    let color = if status.starts_with("Unsatisfied") {
        Color32::from_rgb(241, 196, 15)
    } else {
        Color32::from_rgb(231, 76, 60)
    };
    // Short, so the panel keeps its width; the reason is in the tooltip.
    ui.colored_label(color, "[!]").on_hover_text(status);
}

/// What the last rebuild said about the feature called `name` (messages are `"<name>: <why>"`,
/// joined by "; ").
fn feature_problem<'a>(last_error: Option<&'a str>, name: &str) -> Option<&'a str> {
    let all = last_error?;
    let at = all.match_indices(name).map(|(i, _)| i).find(|&i| (i == 0 || all[..i].ends_with("; ")) && all[i + name.len()..].starts_with(": "))?;
    Some(&all[at + name.len() + 2..])
}

/// "Update available" notices for Derived features / instances linked to other documents.
fn draw_reference_updates(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    if ui_state.cloud.reference_updates.is_empty() || ui_state.is_read_only() {
        return;
    }
    let mut update: Option<inventia_protocol::cloud::ReferenceUpdate> = None;
    egui::Frame::new()
        .fill(Color32::from_rgba_unmultiplied(64, 156, 230, 28))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(64, 156, 230)))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (i, u) in ui_state.cloud.reference_updates.iter().enumerate() {
                ui.push_id(i, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(&u.item_name).strong());
                        ui.label(RichText::new(format!("Update available: {}", u.latest_label)).size(11.5))
                            .on_hover_text(format!("From \"{}\"", u.source_doc_name));
                        if ui.small_button("Update").clicked() {
                            update = Some(u.clone());
                        }
                    });
                });
            }
        });
    ui.add_space(4.0);
    if let Some(u) = update {
        rpc.send(ClientRequest::Cloud(inventia_protocol::cloud::CloudRequest::UpdateExternalReference {
            item_id: u.item_id,
            is_instance: u.is_instance,
            new_ref: u.latest,
        }));
    }
}

/// Draws `count` uniform-height rows inside an enclosing vertical `ScrollArea`, laying out only
/// rows that intersect the clip rect; the rest are replaced by empty space of the measured row
/// height, so lists with thousands of parts / instances cost `O(visible rows)` to draw.
fn virtual_rows(ui: &mut egui::Ui, id: egui::Id, count: usize, mut draw_row: impl FnMut(&mut egui::Ui, usize)) {
    if count == 0 {
        return;
    }
    let spacing = ui.spacing().item_spacing.y;
    let row_h: f32 = ui
        .ctx()
        .data(|d| d.get_temp(id))
        .unwrap_or(ui.spacing().interact_size.y)
        .max(1.0);
    let stride = row_h + spacing;
    let clip = ui.clip_rect();
    let top = ui.cursor().min.y;
    let first = (((clip.min.y - top) / stride).floor().max(0.0) as usize).min(count);
    let last = ((((clip.max.y - top) / stride).ceil().max(0.0) as usize) + 1).clamp(first, count);
    let width = ui.available_width();
    if first > 0 {
        ui.allocate_space(egui::vec2(width, first as f32 * stride - spacing));
    }
    let mut measured: Option<f32> = None;
    for i in first..last {
        let y0 = ui.cursor().min.y;
        draw_row(ui, i);
        let h = ui.cursor().min.y - y0 - spacing;
        if h > 0.0 {
            measured = Some(measured.map_or(h, |m: f32| m.max(h)));
        }
    }
    if last < count {
        ui.allocate_space(egui::vec2(width, (count - last) as f32 * stride - spacing));
    }
    if let Some(h) = measured
        && (h - row_h).abs() > 0.5
    {
        ui.ctx().data_mut(|d| d.insert_temp(id, h));
        ui.ctx().request_repaint();
    }
}

/// Tree click on an instance row: plain click selects only it, Ctrl toggles, Shift selects the
/// range from the anchor (same rule as the viewport).
fn click_instance_row(ui_state: &mut ClientUiState, id: u64) {
    use crate::selection::{ClickMode, ClickTarget};
    if ui_state.shift_held
        && let Some(anchor) = ui_state.last_selected_instance_anchor
    {
        let order: Vec<u64> = ui_state.snapshot.assembly_instances.iter().map(|i| i.instance_id).collect();
        let mut sel = ui_state.selected_instance_ids.clone();
        click_select(&mut sel, Some(anchor), id, &order, false, true);
        ui_state.selected_instance_ids = sel;
        ui_state.selected_instance_id = Some(id);
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
        return;
    }
    let mode = ClickMode::from_modifiers(ui_state.ctrl_held, false);
    ui_state.apply_assembly_click(ClickTarget::Instance(id), mode);
    ui_state.last_selected_instance_anchor = Some(id);
}

/// Instances a row's context-menu action applies to: the whole selection when the row is
/// part of it, else the row alone.
pub fn instance_menu_targets(ui_state: &ClientUiState, id: u64) -> Vec<u64> {
    let set = ui_state.selected_instance_set();
    if set.contains(&id) { set } else { vec![id] }
}

/// Applies `edit` to every instance in `ids` and sends them as ONE batched upsert (one undo
/// step).
fn send_instance_updates(ui_state: &ClientUiState, rpc: &RpcClientHandle, ids: &[u64], edit: impl Fn(&mut AssemblyInstance)) {
    if let Some(req) = crate::selection_actions::instance_update_request(ui_state, ids, edit) {
        rpc.send(req);
    }
}

/// Parts a Part Studio row menu acts on (the whole selection when the row is in it).
fn part_menu_targets(ui_state: &ClientUiState, row: PartId) -> Vec<PartId> {
    crate::selection_actions::part_targets(ui_state, Some(row))
}

/// Hide / Show of a part row's menu or eye button: every part the row's selection holds.
fn part_row_visibility_requests(ui_state: &ClientUiState, row: PartId) -> Vec<ClientRequest> {
    let targets = part_menu_targets(ui_state, row);
    let visible = !crate::selection_actions::parts_should_hide(ui_state, &targets);
    crate::selection_actions::part_visibility_requests(&targets, visible)
}

/// Hide / Show of an instance row's menu or eye button: ONE batched upsert for every instance
/// the row's selection holds.
fn instance_row_visibility_request(ui_state: &ClientUiState, row: u64) -> Option<ClientRequest> {
    let targets = instance_menu_targets(ui_state, row);
    let visible = !crate::selection_actions::instances_should_hide(ui_state, &targets);
    crate::selection_actions::instance_visibility_request(ui_state, &targets, visible)
}

/// `DeleteItems` for explicit ids (tree buttons acting on one row / group).
fn delete_items_request(instance_ids: Vec<u64>, mate_ids: Vec<u64>, folder_ids: Vec<u64>) -> ClientRequest {
    ClientRequest::DeleteItems { instance_ids, mate_ids, feature_ids: Vec::new(), folder_ids, connector_ids: Vec::new() }
}

/// Folder row click: plain click selects only the folder (clearing features), Ctrl toggles.
fn click_folder_row(ui_state: &mut ClientUiState, id: u64, ctrl: bool) {
    if ctrl {
        crate::selection::click(&mut ui_state.selected_folder_ids, id, crate::selection::ClickMode::Toggle);
    } else {
        ui_state.selected_folder_ids = vec![id];
        ui_state.selected_feature_ids.clear();
        ui_state.selected_custom_plane = None;
        ui_state.clear_datum_selection();
    }
    ui_state.overlay_dirty = true;
}

/// One instance row. Its mate references are children of the row (a dropdown arrow opens them
/// directly under the part).
fn render_instance_row(
    ui: &mut egui::Ui,
    inst: &AssemblyInstance,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    let connectors = crate::connector_tree::instance_connectors(ui_state, inst);
    if connectors.is_empty() {
        draw_instance_header(ui, inst, ui_state, rpc);
        return;
    }
    let id = ui.make_persistent_id(("assembly_instance_node", inst.instance_id));
    let state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false);
    let header = state.show_header(ui, |ui| draw_instance_header(ui, inst, ui_state, rpc));
    header.body(|ui| {
        // Hide Other / Hide All act on every connector of the assembly, not just this instance.
        let all = crate::connector_tree::assembly_connectors(ui_state);
        for mc in &connectors {
            crate::connector_tree::draw_connector_row(ui, ui_state, rpc, &inst.name, mc, false, &all, Some(inst.instance_id));
        }
    });
}

fn draw_instance_header(
    ui: &mut egui::Ui,
    inst: &AssemblyInstance,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    let row_rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), 20.0));
    let row_hovered = ui.rect_contains_pointer(row_rect);

    ui.horizontal(|ui| {
        if inst.grounded {
            ui.colored_label(Color32::from_rgb(243, 156, 18), "[G]")
                .on_hover_text("Grounded instance (fixed origin)");
        } else {
            ui.weak("[-]");
        }

        let is_sel = ui_state.selected_instance_set().contains(&inst.instance_id);

        let resp = crate::widgets::row_label(ui, is_sel, format!("[Inst] {}", inst.name), 48.0);
        if resp.clicked() {
            click_instance_row(ui_state, inst.instance_id);
        }
        // Right-click outside the selection selects the row first; inside it, the menu acts
        // on the whole selection.
        if resp.secondary_clicked() && !is_sel {
            ui_state.apply_assembly_click(crate::selection::ClickTarget::Instance(inst.instance_id), crate::selection::ClickMode::Replace);
            ui_state.last_selected_instance_anchor = Some(inst.instance_id);
        }

        resp.context_menu(|ui| {
            let targets = instance_menu_targets(ui_state, inst.instance_id);
            let n = targets.len();
            let suffix = if n > 1 { format!(" ({n})") } else { String::new() };
            // View only: Hide / Show / Isolate / Show All stay enabled (client-local); edits
            // are disabled.
            let read_only = ui_state.is_read_only();
            let hide = crate::selection_actions::instances_should_hide(ui_state, &targets);
            if ui.button(format!("{}{suffix}", if hide { "Hide" } else { "Show" })).clicked() {
                if let Some(req) = instance_row_visibility_request(ui_state, inst.instance_id) {
                    rpc.send(req);
                }
                ui.close_menu();
            }
            ui.separator();
            ui.add_enabled_ui(!read_only, |ui| {
                if n == 1 && crate::config_panel::instance_may_have_config(ui_state, inst) && ui.button("Change Configuration...").clicked() {
                    ui_state.config_popup_instance_id = Some(inst.instance_id);
                    ui.close_menu();
                }
                if ui.button(format!("Duplicate{suffix}")).clicked() {
                    // Id 0: the node allocates salted ids (never derive ids client-side).
                    let dups: Vec<AssemblyInstance> = targets
                        .iter()
                        .filter_map(|id| ui_state.snapshot.assembly_instances.iter().find(|i| i.instance_id == *id))
                        .map(|i| {
                            let mut d = i.clone();
                            d.instance_id = 0;
                            d.grounded = false;
                            d.translation_mm[0] += 35.0;
                            d
                        })
                        .collect();
                    if !dups.is_empty() {
                        rpc.send(ClientRequest::UpsertAssemblyInstances { instances: dups, fixed_instance_id: None });
                    }
                    ui.close_menu();
                }
                if ui.button(format!("{}{suffix}", if inst.grounded { "Unground" } else { "Ground" })).clicked() {
                    let g = !inst.grounded;
                    send_instance_updates(ui_state, rpc, &targets, |i| i.grounded = g);
                    ui.close_menu();
                }
                if ui.button(format!("Reset to Origin{suffix}")).clicked() {
                    send_instance_updates(ui_state, rpc, &targets, |i| {
                        i.translation_mm = [0.0; 3];
                        i.rotation_deg = [0.0; 3];
                    });
                    ui.close_menu();
                }
            });
            ui.separator();
            {
                if ui.button("Isolate").clicked() {
                    ui_state.isolated_instance_id = Some(inst.instance_id);
                    let others: Vec<u64> = ui_state
                        .snapshot
                        .assembly_instances
                        .iter()
                        .filter(|o| !targets.contains(&o.instance_id) && o.visible)
                        .map(|o| o.instance_id)
                        .collect();
                    send_instance_updates(ui_state, rpc, &others, |i| i.visible = false);
                    ui.close_menu();
                }
                if ui.button("Show All").clicked() {
                    let hidden: Vec<u64> =
                        ui_state.snapshot.assembly_instances.iter().filter(|a| !a.visible).map(|a| a.instance_id).collect();
                    send_instance_updates(ui_state, rpc, &hidden, |i| i.visible = true);
                    ui.close_menu();
                }
            }
            ui.separator();
            if ui.add_enabled(!read_only, egui::Button::new(format!("[-] Delete{suffix}"))).clicked() {
                crate::viewport_input::delete_selection(ui_state, rpc);
                ui.close_menu();
            }
        });

        // Show/Hide button on hover or when hidden (plain left-to-right: a right-to-left
        // layout inside a growing row widens the side panel every frame).
        if (row_hovered || !inst.visible)
            && ui.small_button(if inst.visible { "Hide" } else { "Show" }).on_hover_text("Toggle instance visibility").clicked()
            && let Some(req) = instance_row_visibility_request(ui_state, inst.instance_id)
        {
            rpc.send(req);
        }
    });
}

/// One assembly folder row: a collapsing node whose header holds the title and the delete
/// button (plain left-to-right, so the side panel never widens), and whose body lists its
/// instances. Replicate folders also list the mates of their copies and delete them all.
fn draw_assembly_folder(
    ui: &mut egui::Ui,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
    folder: &TreeFolder,
    instance_index: &std::collections::HashMap<u64, usize>,
) {
    let is_replicate = folder.kind == "replicate";
    let live = ui_state.snapshot.assembly_instances.iter().any(|i| i.sub.as_ref().is_some_and(|m| m.group == folder.id));
    let (badge, empty_text, delete_hint) = if is_replicate {
        ("[Replicate]", "Replicate is empty.", "Delete replicate (copies and their mates)")
    } else if live {
        ("[Sub-Assy]", "Sub-Assembly is empty.", "Delete the sub-assembly with its parts")
    } else if folder.kind.starts_with("subassembly:") {
        ("[Sub-Assy]", "Sub-Assembly is empty.", "Delete sub-assembly group")
    } else {
        ("[Folder]", "Folder is empty.", "Delete folder")
    };
    let id = ui.make_persistent_id(("assembly_folder_node", folder.id));
    let state = egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, !folder.collapsed);
    let header = state.show_header(ui, |ui| {
        crate::widgets::row_label(ui, false, format!("{badge} {}", folder.name), if live { 84.0 } else { 28.0 });
        if live && ui.add_enabled(!ui_state.is_read_only(), egui::Button::new("[free]").small()).on_hover_text("Make its parts independent: each moves on its own and no longer follows the sub-assembly").clicked() {
            rpc.send(ClientRequest::DetachSubassembly { folder_id: folder.id });
        }
        if ui.add_enabled(!ui_state.is_read_only(), egui::Button::new("[x]").small()).on_hover_text(delete_hint).clicked() {
            if is_replicate {
                rpc.send(crate::mate_tree::replicate_delete_request(ui_state, folder));
            } else {
                rpc.send(delete_items_request(vec![], vec![], vec![folder.id]));
            }
        }
    });
    header.body(|ui| {
        let mut member_count = 0;
        for &iid in &folder.item_ids {
            if let Some(inst) =
                instance_index.get(&iid).and_then(|&i| ui_state.snapshot.assembly_instances.get(i).cloned())
            {
                render_instance_row(ui, &inst, ui_state, rpc);
                member_count += 1;
            }
        }
        if is_replicate {
            let mates: Vec<_> = crate::mate_tree::replicate_folder_mate_ids(ui_state, folder)
                .into_iter()
                .filter_map(|mid| ui_state.snapshot.assembly_mates.iter().find(|m| m.id == mid).cloned())
                .collect();
            let order: Vec<u64> = mates.iter().map(|m| m.id).collect();
            for m in &mates {
                crate::mate_tree::draw_mate_row(ui, ui_state, rpc, m, &order);
            }
        }
        if member_count == 0 {
            ui.weak(empty_text);
        }
    });
}

fn draw_assembly_tree_panel(
    ui: &mut egui::Ui,
    ui_state: &mut ClientUiState,
    rpc: &RpcClientHandle,
) {
    ui.heading("Assembly Studio");
    ui.separator();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // Variables & Folder Buttons
            let var_count = ui_state.snapshot.variables.len();
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button(format!("[#x Variables ({var_count})]"))
                    .on_hover_text("Open Variables & Configurations table")
                    .clicked()
                {
                    ui_state.show_variables_panel = !ui_state.show_variables_panel;
                }
                if ui
                    .add_enabled(!ui_state.is_read_only(), egui::Button::new("[+ Folder]"))
                    .on_hover_text("Create folder for assembly instances")
                    .clicked()
                {
                    ui_state.create_folder_dialog =
                        Some(("instance".to_string(), "Folder 1".to_string()));
                }
            });
            ui.separator();

            // Origin (+Z Up): default planes, origin point and axes (renamable / hideable).
            egui::CollapsingHeader::new("Origin (+Z Up)")
                .id_salt("assembly_origin_datums")
                .default_open(true)
                .show(ui, |ui| {
                    crate::datum_tree::draw_datum_rows(ui, ui_state, None, rpc);
                });

            // Origin references for the mate dialog.
            if ui_state.assembly_mate_dialog.is_some() {
                egui::CollapsingHeader::new("Origin Mate References")
                .default_open(true)
                .show(ui, |ui| {
                    use inventia_protocol::DatumKind;
                    for kind in [DatumKind::Origin, DatumKind::AxisX, DatumKind::AxisY, DatumKind::AxisZ, DatumKind::Top, DatumKind::Front, DatumKind::Right] {
                        let name = ui_state.datum_name(kind);
                        if ui.selectable_label(false, name).clicked() {
                            crate::datum_tree::pick_datum_for_mate_dialog(ui_state, kind);
                        }
                    }
                });
            }
            ui.separator();

            // Folders analysis
            let all_folders = ui_state.snapshot.folders.clone();
            let instance_folders: Vec<_> = all_folders
                .iter()
                .filter(|f| f.kind == "instance")
                .cloned()
                .collect();
            let subassembly_folders: Vec<_> = all_folders
                .iter()
                .filter(|f| f.kind.starts_with("subassembly:"))
                .cloned()
                .collect();
            let replicate_folders: Vec<_> = all_folders
                .iter()
                .filter(|f| f.kind == "replicate")
                .cloned()
                .collect();

            let mut grouped_instance_ids = std::collections::HashSet::new();
            for f in &instance_folders {
                for &id in &f.item_ids {
                    grouped_instance_ids.insert(id);
                }
            }
            for f in &subassembly_folders {
                for &id in &f.item_ids {
                    grouped_instance_ids.insert(id);
                }
            }
            for f in &replicate_folders {
                for &id in &f.item_ids {
                    grouped_instance_ids.insert(id);
                }
            }

            // 1. Top Section: Assembly Instances
            // Index by id instead of cloning every instance each frame; rows clone only the
            // instance they draw.
            let instance_index: std::collections::HashMap<u64, usize> = ui_state
                .snapshot
                .assembly_instances
                .iter()
                .enumerate()
                .map(|(i, inst)| (inst.instance_id, i))
                .collect();
            let instance_count = ui_state.snapshot.assembly_instances.len();
            ui.label(
                egui::RichText::new(format!("Assembly Instances ({instance_count})"))
                    .strong(),
            );
            if instance_count == 0 {
                ui.weak("No instances yet.\nUse Insert in the top toolbar to insert parts.");
            }

            // Instance / sub-assembly / replicate folders.
            for folder in instance_folders.iter().chain(&subassembly_folders).chain(&replicate_folders) {
                draw_assembly_folder(ui, ui_state, rpc, folder, &instance_index);
            }

            // Top-level un-grouped instances (virtualized)
            let ungrouped: Vec<usize> = ui_state
                .snapshot
                .assembly_instances
                .iter()
                .enumerate()
                .filter(|(_, inst)| !grouped_instance_ids.contains(&inst.instance_id))
                .map(|(i, _)| i)
                .collect();
            virtual_rows(ui, egui::Id::new("assembly_instance_rows"), ungrouped.len(), |ui, row| {
                if let Some(inst) = ui_state.snapshot.assembly_instances.get(ungrouped[row]).cloned() {
                    render_instance_row(ui, &inst, ui_state, rpc);
                }
            });

            // 2. Assembly Mates List (mates of Replicate folders live under their folder).
            ui.separator();
            let in_folder: std::collections::HashSet<u64> = replicate_folders
                .iter()
                .flat_map(|f| crate::mate_tree::replicate_folder_mate_ids(ui_state, f))
                .collect();
            let top_level_mates: Vec<_> =
                ui_state.snapshot.assembly_mates.iter().filter(|m| !in_folder.contains(&m.id)).cloned().collect();

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(format!("Assembly Mates ({})", ui_state.snapshot.assembly_mates.len()))
                        .strong(),
                );
                let editable = !ui_state.is_read_only();
                if ui.add_enabled(editable, egui::Button::new("[+ Gear]").small()).clicked() {
                    ui_state.movement_relation_dialog = Some((1, 0, 0, 2.0, false));
                    ui_state.movement_relation_slot = 0;
                }
                if ui.add_enabled(editable, egui::Button::new("[+ Linear]").small()).clicked() {
                    ui_state.movement_relation_dialog = Some((2, 0, 0, 1.0, false));
                    ui_state.movement_relation_slot = 0;
                }
                if ui.add_enabled(editable, egui::Button::new("[+ Rack&Pinion]").small()).clicked() {
                    ui_state.movement_relation_dialog = Some((3, 0, 0, 2.0, false));
                    ui_state.movement_relation_slot = 0;
                }
            });

            if ui_state.snapshot.assembly_mates.is_empty() {
                ui.weak("No assembly mates yet.\nUse toolbar mate buttons to fasten or mate instances.");
            }

            let mate_order: Vec<u64> = ui_state.snapshot.assembly_mates.iter().map(|m| m.id).collect();
            for mate in &top_level_mates {
                crate::mate_tree::draw_mate_row(ui, ui_state, rpc, mate, &mate_order);
            }

            ui.separator();
            let editable = !ui_state.is_read_only();
            ui.add_enabled_ui(editable, |ui| draw_assembly_instance_panel(ui, ui_state, rpc));
        });
}

fn draw_part_studio_tree_panel(
    ui: &mut egui::Ui,
    ui_state: &mut ClientUiState,
    camera: &mut OrbitCamera,
    rpc: &RpcClientHandle,
) {
    ui.heading("Part Studio");
    ui.separator();
    // View only: visibility / transparency / selection stay enabled, edits are disabled.
    let read_only = ui_state.is_read_only();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 1. Origin (+Z Up): default planes, origin point and axes (renamable / hideable).
            ui.label(egui::RichText::new("Origin (+Z Up)").strong());
            crate::datum_tree::draw_datum_rows(ui, ui_state, Some(&mut *camera), rpc);

            if let Some(fid) = ui_state.primary_face_id()
                && let Some(fd) = ui_state.snapshot.scene.faces.iter().find(|f| f.face_id == fid)
                && matches!(fd.kind, FaceSurfaceKind::Plane { .. })
            {
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!read_only, egui::Button::new(format!("[Sk] Sketch on Face #{fid}"))).clicked() {
                        ui_state.start_new_sketch_on_selection(camera);
                    }
                    if ui.add_enabled(!read_only, egui::Button::new("+Plane")).clicked() {
                        ui_state.open_plane_dialog();
                    }
                    if ui.button("Export DXF").on_hover_text("Export planar face outline to DXF").clicked()
                        && let Some(path) = pick_save_dxf_dialog(&format!("Face_{fid}")) {
                            rpc.send(ClientRequest::ExportFaceDxf { path, face_ids: vec![fid] });
                        }
                });
            }

            // 2. Features Tree & Folder Grouping
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("Features ({})", ui_state.snapshot.features.len() + crate::connector_tree::manual_connectors(ui_state, false).len())).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!read_only, egui::Button::new("[+ Folder]").small())
                        .on_hover_text("Group the selected features into a folder")
                        .clicked()
                    {
                        rpc.send(new_feature_folder_request(ui_state));
                    }
                });
            });

            for id in ui_state.snapshot.untrusted_scripts.clone() {
                ui.horizontal(|ui| {
                    let name = ui_state.snapshot.features.iter().find(|f| f.id() == id).map_or("Script", |f| f.name());
                    ui.colored_label(Color32::from_rgb(230, 160, 60), format!("Script blocked: {name}"));
                    if ui.small_button("Review...").on_hover_text("Read the script and choose whether it may run on this computer").clicked() {
                        ui_state.script_review = Some(id);
                    }
                });
            }

            // Moved out (not cloned) for the duration of the row loop; restored below.
            let features_clone = std::mem::take(&mut ui_state.snapshot.features);
            if features_clone.is_empty() {
                ui.weak("No features yet.\nSelect a plane and click Sketch [S].");
            }

            // Folders (filter out comments, instances, subassemblies) + their grouped features.
            let folders: Vec<TreeFolder> = ui_state.snapshot.folders.iter()
                .filter(|f| f.kind == "feature" || f.kind.is_empty())
                .cloned()
                .collect();
            let tree_rows = feature_tree_rows(&features_clone, &folders);

            let rollback_id = ui_state.snapshot.rollback_before;
            let rollback_idx = rollback_id.and_then(|r| features_clone.iter().position(|f| f.id() == r));

            // Mate references are sequential features: drawn in id (creation) order among the
            // feature rows, rolled back when after the rollback bar.
            let mut pending_mcs = crate::connector_tree::manual_connectors(ui_state, false);
            let all_mc_defs: Vec<inventia_protocol::MateReferenceDef> = pending_mcs.iter().map(|(_, m)| m.clone()).collect();
            pending_mcs.reverse();

            let mut actions = FeatureTreeActions::default();
            let mut feature_row_rects: Vec<(usize, FeatureId, egui::Rect)> = Vec::new();

            let pointer_released = ui.input(|i| i.pointer.any_released());

            for row in tree_rows.iter().copied() {
                let (idx, depth) = match row {
                    FeatureTreeRow::Folder(fi) => {
                        draw_feature_folder_row(ui, ui_state, rpc, &folders[fi], read_only);
                        continue;
                    }
                    FeatureTreeRow::Feature { idx, depth } => (idx, depth),
                };
                let node = &features_clone[idx];
                while pending_mcs.last().is_some_and(|(_, m)| m.id < node.id()) {
                    let (owner, mc) = pending_mcs.pop().expect("checked");
                    let rb = crate::connector_tree::connector_rolled_back(rollback_id, mc.id);
                    crate::connector_tree::draw_connector_row(ui, ui_state, rpc, &owner, &mc, rb, &all_mc_defs, None);
                }
                // Rollback Bar insertion point before this feature (sleek horizontal line)
                if Some(node.id()) == rollback_id {

                    let (rb_rect, rb_resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::click_and_drag());
                    let line_y = rb_rect.center().y;
                    let is_rb_active = rb_resp.hovered() || ui_state.dragging_rollback_bar;
                    let line_color = if is_rb_active { Color32::from_rgb(255, 195, 60) } else { Color32::from_rgb(243, 156, 18) };
                    let thickness = if is_rb_active { 3.0_f32 } else { 2.0_f32 };
                    ui.painter().line_segment(
                        [egui::pos2(rb_rect.left(), line_y), egui::pos2(rb_rect.right(), line_y)],
                        Stroke::new(thickness, line_color),
                    );
                    let handle_rect = egui::Rect::from_center_size(egui::pos2(rb_rect.center().x, line_y), egui::vec2(28.0, 5.0));
                    ui.painter().rect_filled(handle_rect, 2.5, line_color);

                    let rb_interact = ui.interact(rb_resp.rect, egui::Id::new(("rb_before", node.id())), egui::Sense::click_and_drag());
                    if rb_interact.drag_started() && !read_only {
                        ui_state.dragging_rollback_bar = true;
                    }
                    if rb_interact.clicked() && !read_only {
                        actions.set_rollback_to = Some(None);
                    }
                    rb_interact.context_menu(|ui| {
                        if ui.add_enabled(!read_only, egui::Button::new("Roll to End (Unroll All)")).clicked() {
                            actions.set_rollback_to = Some(None);
                            ui.close_menu();
                        }
                    });
                }

                let is_rolled_back = rollback_idx.is_some_and(|r| idx >= r);
                let is_selected = ui_state.selected_custom_plane == Some(node.id()) || ui_state.selected_feature_ids.contains(&node.id());
                let is_being_dragged = ui_state.dragging_feature_id == Some(node.id());

                // Compact plain row (height ~ 20px) with full-row hover highlight (no rounded box behind text)
                let row_height = 20.0;
                let avail_w = ui.available_width();
                let (row_rect, row_resp) = ui.allocate_exact_size(egui::vec2(avail_w, row_height), egui::Sense::click_and_drag());
                let content_rect = egui::Rect::from_min_max(
                    egui::pos2(row_rect.min.x + f32::from(depth) * 16.0, row_rect.min.y),
                    row_rect.max,
                );
                // Pointer position, not `hovered()`: the Show / Hide button on top of the row
                // must not hide itself while the pointer is on it.
                let is_hovered = ui.rect_contains_pointer(row_rect);

                if is_being_dragged {
                    ui.painter().rect_filled(row_rect, 2.0, Color32::from_rgb(60, 50, 70));
                } else if is_selected {
                    ui.painter().rect_filled(row_rect, 2.0, Color32::from_rgb(35, 55, 85));
                } else if is_hovered {
                    ui.painter().rect_filled(row_rect, 2.0, Color32::from_rgb(45, 50, 60));
                }

                let mut toggle_vis = false;

                let mut child_ui = ui.new_child(egui::UiBuilder::new().max_rect(content_rect));
                child_ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 0.0);

                    let (tag, detail) = match node {
                        FeatureNode::Plane(pl) => ("[Pl]", format!("{:+.1}mm", pl.offset_mm)),
                        FeatureNode::Sketch(sk) => ("[Sk]", format!("{} reg", sk.regions.len())),
                        FeatureNode::Extrude(ex) => {
                            let m = match ex.mode {
                                ExtrudeMode::New => "New",
                                ExtrudeMode::Add => "Add",
                                ExtrudeMode::Remove => "Cut",
                            };
                            ("[Ex]", format!("{m}, {:.1}mm", ex.depth_mm))
                        }
                        FeatureNode::Revolve(rev) => {
                            let m = match rev.mode {
                                ExtrudeMode::New => "New",
                                ExtrudeMode::Add => "Add",
                                ExtrudeMode::Remove => "Cut",
                            };
                            ("[Rev]", format!("{m}, {:.1}°", rev.angle_deg))
                        }
                        FeatureNode::Sweep(sw) => {
                            let m = match sw.mode {
                                ExtrudeMode::New => "New",
                                ExtrudeMode::Add => "Add",
                                ExtrudeMode::Remove => "Cut",
                            };
                            ("[Sw]", format!("{m} sweep"))
                        }
                        FeatureNode::Fillet(f) => ("[Fil]", format!("R{:.1}mm, {}e", f.radius_mm, f.edges.len())),
                        FeatureNode::Chamfer(c) => ("[Ch]", format!("{:.1}mm, {}e", c.dist1_mm, c.edges.len())),
                        FeatureNode::Hole(h) => ("[Hole]", h.thread.as_ref().map_or_else(|| format!("Ø{:.1}mm", h.diameter_mm), |t| t.size.clone())),
                        FeatureNode::Loft(l) => ("[Loft]", format!("{} sections", l.sections.len())),
                        FeatureNode::Surface(_) => ("[Surf]", String::new()),
                        FeatureNode::SheetMetal(_) => ("[Sheet]", String::new()),
                        FeatureNode::Frame(f) => ("[Frame]", f.profile.label()),
                        FeatureNode::Body(b) => match &b.op {
                            inventia_protocol::BodyOp::Shell { thickness_mm, .. } => ("[Shell]", format!("{thickness_mm:.1}mm")),
                            inventia_protocol::BodyOp::Move { copy, .. } => (if *copy { "[Copy]" } else { "[Move]" }, String::new()),
                            inventia_protocol::BodyOp::Delete { parts } => ("[Del]", format!("{} parts", parts.len())),
                            inventia_protocol::BodyOp::Linear { count, axis2, count2, .. } => ("[Pat]", if axis2.is_some() { format!("{count} x {count2}") } else { format!("{count}x") }),
                            inventia_protocol::BodyOp::Circular { count, .. } => ("[Pat]", format!("{count}x")),
                        },
                        FeatureNode::Mirror(m) => ("[Mir]", format!("{} parts", m.target_parts.len())),
                        FeatureNode::Boolean(b) => ("[Bool]", format!("{:?}, {}t", b.op, b.targets.len())),
                        FeatureNode::ImportStep(_) => ("[STEP]", String::new()),
                        FeatureNode::Derived(_) => ("[Der]", String::new()),
                        FeatureNode::CustomScript(custom) => ("[Py]", custom.script_name.to_string()),
                        FeatureNode::AssemblySketch(_) => ("[Sk>]", String::new()),
                    };

                    let label_text = if detail.is_empty() {
                        format!("{tag} {}", node.name())
                    } else {
                        format!("{tag} {} ({detail})", node.name())
                    };

                    // Room for the Show / Hide button.
                    let reserve = if matches!(node, FeatureNode::Plane(_) | FeatureNode::Sketch(_)) { 44.0 } else { 0.0 };
                    let name = |ui: &mut egui::Ui, label: egui::Label| {
                        ui.scope(|ui| {
                            ui.set_max_width((ui.available_width() - reserve).max(30.0));
                            ui.add(label.truncate())
                        })
                        .inner
                    };
                    if is_rolled_back {
                        name(ui, egui::Label::new(RichText::new(&label_text).color(Color32::from_rgb(130, 130, 140))).selectable(false));
                    } else if let Some(why) = feature_problem(ui_state.snapshot.last_error.as_deref(), node.name()) {
                        name(ui, egui::Label::new(RichText::new(format!("[!] {label_text}")).strong().color(crate::widgets::ERROR_RED)).selectable(false))
                            .on_hover_text(why);
                    } else {
                        name(ui, egui::Label::new(RichText::new(&label_text).strong()).selectable(false));
                    }

                    // Right-aligned hover-only Show/Hide button for Plane / Sketch
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        match node {
                            FeatureNode::Plane(pl) => {
                                if is_hovered || !pl.visible {
                                    let vis_text = if pl.visible { "Hide" } else { "Show" };
                                    if ui.small_button(vis_text).on_hover_text("Toggle plane visibility").clicked() {
                                        toggle_vis = true;
                                    }
                                }
                            }
                            FeatureNode::Sketch(sk) if is_hovered || !sk.visible => {
                                let vis_text = if sk.visible { "Hide" } else { "Show" };
                                if ui.small_button(vis_text).on_hover_text("Toggle sketch visibility").clicked() {
                                    toggle_vis = true;
                                }
                            }
                            _ => {}
                        }
                    });
                });

                // The row response comes from the allocation BEFORE the row widgets, so the Show /
                // Hide button drawn on top gets its clicks; labels only sense hover.
                feature_row_rects.push((idx, node.id(), row_rect));

                if toggle_vis {
                    match node {
                        FeatureNode::Plane(pl) => {
                            rpc.send(ClientRequest::SetFeatureVisibility { feature_ids: vec![pl.id], visible: !pl.visible });
                        }
                        FeatureNode::Sketch(sk) => {
                            rpc.send(ClientRequest::SetFeatureVisibility { feature_ids: vec![sk.id], visible: !sk.visible });
                        }
                        _ => {}
                    }
                }

                // Right-click outside the selection selects the row first.
                let right_select = row_resp.secondary_clicked() && !is_selected;
                if row_resp.clicked()
                    && let Some(d) = &mut ui_state.modelling_dialog
                    && d.click_in_tree(node, rpc)
                {
                    ui_state.overlay_dirty = true;
                } else if feature_row_clicked(
                    ui_state,
                    &features_clone,
                    node,
                    FeatureRowInput {
                        clicked: row_resp.clicked(),
                        right_select,
                        double_clicked: row_resp.double_clicked(),
                        both_at_once: ui.input(|i| i.events.iter().filter(|e| matches!(e, egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed: false, .. })).count() > 1),
                    },
                ) && !read_only
                {
                    actions.edit_feature_node = Some(node.clone());
                }
                if row_resp.drag_started() && !read_only {
                    ui_state.dragging_feature_id = Some(node.id());
                }

                row_resp.context_menu(|ui| {
                    if ui.add_enabled(!read_only, egui::Button::new("Edit Feature...")).clicked() {
                        actions.edit_feature_node = Some(node.clone());
                        ui.close_menu();
                    }
                    if ui.add_enabled(!read_only, egui::Button::new("Rename...")).clicked() {
                        ui_state.rename_feature_dialog = Some((node.id(), node.name().to_string()));
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.add_enabled(!read_only, egui::Button::new("Roll to Here")).clicked() {
                        actions.set_rollback_to = Some(Some(node.id()));
                        ui.close_menu();
                    }
                    if ui.add_enabled(!read_only, egui::Button::new("Roll to End")).clicked() {
                        actions.set_rollback_to = Some(None);
                        ui.close_menu();
                    }
                    ui.separator();
                    match node {
                        FeatureNode::Plane(pl) => {
                            if ui.button(if pl.visible { "Hide Plane" } else { "Show Plane" }).clicked() {
                                rpc.send(ClientRequest::SetFeatureVisibility {
                                    feature_ids: vec![pl.id],
                                    visible: !pl.visible,
                                });
                                ui.close_menu();
                            }
                            if ui.button("Hide Other Planes").clicked() {
                                let keep = Some(crate::connector_tree::KeepPlane::Feature(pl.id));
                                for r in crate::connector_tree::plane_hide_requests(ui_state, &features_clone, keep) {
                                    rpc.send(r);
                                }
                                ui.close_menu();
                            }
                            if ui.button("Hide All Planes").clicked() {
                                for r in crate::connector_tree::plane_hide_requests(ui_state, &features_clone, None) {
                                    rpc.send(r);
                                }
                                ui.close_menu();
                            }
                        }
                        FeatureNode::Sketch(sk) => {
                            if crate::connector_tree::sketch_menu_items(ui, &features_clone, Some(sk.id), rpc) {
                                ui.close_menu();
                            }
                        }
                        _ => {
                            if ui.add_enabled(!read_only, egui::Button::new("Toggle Visibility")).clicked() {
                                rpc.send(ClientRequest::SetFeatureVisibility {
                                    feature_ids: vec![node.id()],
                                    visible: false,
                                });
                                ui.close_menu();
                            }
                        }
                    }
                    let n_sel = ui_state.selected_feature_ids.len() + ui_state.selected_folder_ids.len();
                    let label = if n_sel > 1 { format!("Delete ({n_sel})") } else { "Delete Feature".to_string() };
                    if ui.add_enabled(!read_only, egui::Button::new(label)).clicked() {
                        // `snapshot.features` is moved out right now: the request is built
                        // after it is restored (it drops ids unknown to the snapshot).
                        actions.delete_feature = Some(node.id());
                        ui.close_menu();
                    }
                });
            }

            while let Some((owner, mc)) = pending_mcs.pop() {
                let rb = crate::connector_tree::connector_rolled_back(rollback_id, mc.id);
                crate::connector_tree::draw_connector_row(ui, ui_state, rpc, &owner, &mc, rb, &all_mc_defs, None);
            }

            // The open creation / edit dialog's preview, linked to its dialog (gone with it).
            if let Some(label) = ui_state.preview_row_label() {
                ui.add(egui::Label::new(RichText::new(label).italics().color(Color32::from_rgb(120, 185, 255))).selectable(false));
            }

            // Rollback bar at end of history (sleek horizontal line)
            if rollback_id.is_none() {
                let (rb_rect, rb_resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::click_and_drag());
                let line_y = rb_rect.center().y;
                let is_rb_active = rb_resp.hovered() || ui_state.dragging_rollback_bar;
                let line_color = if is_rb_active { Color32::from_rgb(255, 195, 60) } else { Color32::from_rgb(243, 156, 18) };
                let thickness = if is_rb_active { 3.0_f32 } else { 2.0_f32 };
                ui.painter().line_segment(
                    [egui::pos2(rb_rect.left(), line_y), egui::pos2(rb_rect.right(), line_y)],
                    Stroke::new(thickness, line_color),
                );
                let handle_rect = egui::Rect::from_center_size(egui::pos2(rb_rect.center().x, line_y), egui::vec2(28.0, 5.0));
                ui.painter().rect_filled(handle_rect, 2.5, line_color);

                let rb_interact = ui.interact(rb_resp.rect, egui::Id::new("rb_end"), egui::Sense::click_and_drag());
                if rb_interact.drag_started() && !read_only {
                    ui_state.dragging_rollback_bar = true;
                }
                if rb_interact.hovered() && pointer_released && ui_state.dragging_rollback_bar {
                    actions.set_rollback_to = Some(None);
                }
                rb_interact.context_menu(|ui| {
                    if ui.add_enabled(!read_only, egui::Button::new("Roll to End (Unroll All)")).clicked() {
                        actions.set_rollback_to = Some(None);
                        ui.close_menu();
                    }
                });
            }

            // Drop target indicator and release logic for feature reorder & rollback bar
            if (ui_state.dragging_rollback_bar || ui_state.dragging_feature_id.is_some()) && !feature_row_rects.is_empty() {
                let pointer_pos = ui.ctx().input(|i| i.pointer.interact_pos());
                let pointer_down = ui.ctx().input(|i| i.pointer.primary_down());

                if let Some(pos) = pointer_pos {
                    let mut target_slot = feature_row_rects.len();
                    for (k, (_, _, rect)) in feature_row_rects.iter().enumerate() {
                        if pos.y < rect.center().y {
                            target_slot = k;
                            break;
                        }
                    }

                    let x_left = feature_row_rects[0].2.left();
                    let x_right = feature_row_rects[0].2.right();
                    let line_y = if target_slot == 0 {
                        feature_row_rects[0].2.top() - 2.0
                    } else if target_slot >= feature_row_rects.len() {
                        feature_row_rects.last().unwrap().2.bottom() + 2.0
                    } else {
                        0.5 * (feature_row_rects[target_slot - 1].2.bottom() + feature_row_rects[target_slot].2.top())
                    };

                    let line_color = if ui_state.dragging_rollback_bar {
                        Color32::from_rgb(245, 190, 60)
                    } else {
                        Color32::from_rgb(120, 185, 255)
                    };

                    ui.painter().line_segment(
                        [egui::pos2(x_left, line_y), egui::pos2(x_right, line_y)],
                        Stroke::new(2.5_f32, line_color),
                    );

                    if !pointer_down {
                        if ui_state.dragging_rollback_bar {
                            let target_before = if target_slot < feature_row_rects.len() {
                                Some(feature_row_rects[target_slot].1)
                            } else {
                                None
                            };
                            let rollback_before = ui_state.snapshot.rollback_before;
                            if target_before != rollback_before {
                                rpc.send(ClientRequest::SetRollback { before_feature_id: target_before });
                            }
                            ui_state.dragging_rollback_bar = false;
                        }
                        if let Some(drag_fid) = ui_state.dragging_feature_id {
                            // Display rows may be nested in folders: map to the feature order.
                            let new_idx = feature_row_rects[target_slot.min(feature_row_rects.len() - 1)].0;
                            rpc.send(ClientRequest::ReorderFeature {
                                feature_id: drag_fid,
                                new_index: new_idx,
                            });
                            ui_state.dragging_feature_id = None;
                        }
                    }
                } else if !pointer_down {
                    ui_state.dragging_rollback_bar = false;
                    ui_state.dragging_feature_id = None;
                }
            } else if pointer_released {
                ui_state.dragging_feature_id = None;
                ui_state.dragging_rollback_bar = false;
            }

            apply_feature_tree_actions(ui_state, features_clone, actions, camera, rpc);

            // 4. Parts Section
            ui.separator();
            ui.label(egui::RichText::new(format!("Parts ({})", ui_state.snapshot.parts.len())).strong());
            if ui_state.snapshot.parts.is_empty() {
                ui.weak("No solid bodies yet.");
            }

            let mut pending_color_change = None;

            let part_count = ui_state.snapshot.parts.len();
            virtual_rows(ui, egui::Id::new("part_studio_part_rows"), part_count, |ui, part_idx| {
                // Cheap clone (meshes are shared): the row mutates `ui_state` while drawing.
                let Some(part) = ui_state.snapshot.parts.get(part_idx).cloned() else { return };
                let part = &part;
                let row_rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(ui.available_width(), 20.0));
                let row_hovered = ui.rect_contains_pointer(row_rect);

                ui.horizontal(|ui| {
                    // Part color edit button
                    let mut col = [part.color_rgba[0], part.color_rgba[1], part.color_rgba[2], part.color_rgba[3]];
                    if ui.add_enabled_ui(!read_only, |ui| ui.color_edit_button_rgba_unmultiplied(&mut col).changed()).inner {
                        pending_color_change = Some((part.part_id, col));
                    }

                    let is_sel = ui_state.selected_part_id == Some(part.part_id)
                        || ui_state.selected_part_ids.contains(&part.part_id);

                    let resp = crate::widgets::row_label(ui, is_sel, format!("[{}] {}", if part.info.surface { "Surface" } else { "Part" }, part.name), 48.0);
                    if resp.clicked() {
                        let pick = crate::modelling_dialog::Pick { part: Some(part.part_id), ..Default::default() };
                        if let Some(d) = ui_state.modelling_dialog.as_mut().filter(|d| d.wants().part) {
                            d.click(&pick, rpc);
                            ui_state.overlay_dirty = true;
                        } else if let Some(b) = &mut ui_state.boolean_dialog {
                            let slot = ui_state.boolean_picking_slot;
                            if b.op == BooleanOp::Union || slot == 0 {
                                if b.targets.contains(&part.part_id) {
                                    b.targets.retain(|&id| id != part.part_id);
                                } else {
                                    b.targets.push(part.part_id);
                                }
                            } else if b.tools.contains(&part.part_id) {
                                b.tools.retain(|&id| id != part.part_id);
                            } else {
                                b.tools.push(part.part_id);
                            }
                            ui_state.overlay_dirty = true;
                        } else if ui_state.shift_held && let Some(anchor) = ui_state.last_selected_part_anchor {
                            let pids: Vec<PartId> = ui_state.snapshot.parts.iter().map(|p| p.part_id).collect();
                            if let (Some(pos1), Some(pos2)) = (
                                pids.iter().position(|&id| id == anchor),
                                pids.iter().position(|&id| id == part.part_id),
                            ) {
                                let start = pos1.min(pos2);
                                let end = pos1.max(pos2);
                                ui_state.selected_part_ids = pids[start..=end].to_vec();
                                ui_state.selected_part_id = Some(part.part_id);
                                ui_state.overlay_dirty = true;
                            }
                        } else if ui_state.ctrl_held {
                            if ui_state.selected_part_ids.contains(&part.part_id) {
                                ui_state.selected_part_ids.retain(|&id| id != part.part_id);
                            } else {
                                ui_state.selected_part_ids.push(part.part_id);
                            }
                            ui_state.selected_part_id = ui_state.selected_part_ids.last().copied();
                            ui_state.last_selected_part_anchor = Some(part.part_id);
                            ui_state.overlay_dirty = true;
                        } else if is_sel && ui_state.selected_part_ids.len() == 1 {
                            ui_state.selected_part_id = None;
                            ui_state.selected_part_ids.clear();
                            ui_state.last_selected_part_anchor = None;
                            ui_state.overlay_dirty = true;
                        } else {
                            ui_state.clear_datum_selection();
                            ui_state.selected_part_id = Some(part.part_id);
                            ui_state.selected_part_ids = vec![part.part_id];
                            ui_state.last_selected_part_anchor = Some(part.part_id);
                            ui_state.overlay_dirty = true;
                        }
                    }

                    // Right-click outside the selection selects the row first; inside it the
                    // menu acts on the whole selection.
                    if resp.secondary_clicked() && !is_sel {
                        ui_state.clear_datum_selection();
                        ui_state.selected_part_id = Some(part.part_id);
                        ui_state.selected_part_ids = vec![part.part_id];
                        ui_state.last_selected_part_anchor = Some(part.part_id);
                        ui_state.overlay_dirty = true;
                    }

                    resp.context_menu(|ui| {
                        let targets = part_menu_targets(ui_state, part.part_id);
                        let n = targets.len();
                        let suffix = if n > 1 { format!(" ({n})") } else { String::new() };
                        let hide = crate::selection_actions::parts_should_hide(ui_state, &targets);
                        if ui.button(format!("{}{suffix}", if hide { "Hide Part" } else { "Show Part" })).clicked() {
                            for r in part_row_visibility_requests(ui_state, part.part_id) {
                                rpc.send(r);
                            }
                            ui.close_menu();
                        }
                        ui.separator();
                        if n == 1 && ui.add_enabled(!read_only, egui::Button::new("Rename...")).clicked() {
                            ui_state.rename_part_dialog = Some((part.part_id, part.name.clone()));
                            ui.close_menu();
                        }
                        if ui.add_enabled(!read_only, egui::Button::new(format!("Change Material...{suffix}"))).clicked() {
                            ui_state.material_popup_part_ids = targets.clone();
                            ui.close_menu();
                        }
                        if ui.add_enabled(!read_only, egui::Button::new(format!("Change Appearance...{suffix}"))).clicked() {
                            crate::selection_actions::open_appearance_popup(ui_state, targets.clone());
                            ui.close_menu();
                        }
                        let go_transparent = crate::selection_actions::parts_should_go_transparent(ui_state, &targets);
                        if ui.button(format!("{}{suffix}", if go_transparent { "Toggle Transparent" } else { "Make Opaque" })).clicked() {
                            for r in crate::selection_actions::part_transparency_requests(&targets, go_transparent) {
                                rpc.send(r);
                            }
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("Isolate").clicked() {
                            ui_state.pre_isolate_transparent_parts = ui_state
                                .snapshot
                                .parts
                                .iter()
                                .map(|p| (p.part_id, p.transparent))
                                .collect();
                            ui_state.isolated_part_id = Some(part.part_id);
                            for r in crate::selection_actions::isolate_transparency_requests(ui_state, &targets) {
                                rpc.send(r);
                            }
                            ui.close_menu();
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
                            ui.close_menu();
                        }
                        if ui.button("Show All Parts").clicked() {
                            let all: Vec<PartId> = ui_state.snapshot.parts.iter().map(|p| p.part_id).collect();
                            for r in crate::selection_actions::part_visibility_requests(&all, true) {
                                rpc.send(r);
                            }
                            ui.close_menu();
                        }
                        ui.separator();
                        if let Some(fid) = ui_state.primary_face_id()
                            && ui.button(format!("Export Face #{fid} DXF/DWG...")).clicked()
                            && let Some(path) = pick_save_dxf_dialog(&format!("Face_{fid}"))
                        {
                            rpc.send(ClientRequest::ExportFaceDxf {
                                path,
                                face_ids: vec![fid],
                            });
                            ui.close_menu();
                        }
                        if ui.button(format!("Export STEP...{suffix}")).clicked() {
                            let default_name = if n == 1 { part.name.clone() } else { "parts".to_string() };
                            if let Some(path) = pick_save_step_dialog(&default_name) {
                                rpc.send(crate::selection_actions::export_step_request(path, &targets));
                            }
                            ui.close_menu();
                        }
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if row_hovered || !part.visible {
                            let vis_label = if part.visible { "Hide" } else { "Show" };
                            if ui.small_button(vis_label).on_hover_text("Toggle part visibility").clicked() {
                                for r in part_row_visibility_requests(ui_state, part.part_id) {
                                    rpc.send(r);
                                }
                            }
                        }
                    });
                });
            });

            if let Some((pid, col)) = pending_color_change {
                if let Some(p) = ui_state.snapshot.parts.iter_mut().find(|p| p.part_id == pid) {
                    p.color_rgba = col;
                }
                ui_state.geometry_dirty = true;
                ui_state.pending_color_edit = Some((pid, col));
            }

            if !ui.ctx().input(|i| i.pointer.any_down())
                && let Some((pid, final_col)) = ui_state.pending_color_edit.take()
            {
                rpc.send(ClientRequest::SetPartColor {
                    part_ids: vec![pid],
                    color_rgba: final_col,
                });
            }
        });

    // Create Folder Dialog
    if let Some((kind, mut name)) = ui_state.create_folder_dialog.take() {
        let mut close = false;
        let mut commit = false;
        egui::Window::new("Create Folder")
            .open_at(ui.ctx(), egui::Id::new("Create Folder"), egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .resizable(true)
            .min_size(crate::widgets::DIALOG_MIN_SIZE)
            .collapsible(false)
            .show_dialog(ui.ctx(), |ui| {
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    ui.text_edit_singleline(&mut name);
                });
                ui.horizontal(|ui| {
                    if ui.button("Create").clicked() {
                        commit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if commit {
            let next_id = ui_state
                .snapshot
                .folders
                .iter()
                .map(|f| f.id)
                .max()
                .unwrap_or(0)
                + 1;
            rpc.send(ClientRequest::UpsertFolder {
                folder: TreeFolder {
                    id: next_id,
                    name,
                    kind,
                    item_ids: Vec::new(),
                    collapsed: false,
                },
            });
        } else if !close {
            ui_state.create_folder_dialog = Some((kind, name));
        }
    }

    // Modal Dialogs for Renaming
    if let Some((fid, mut name)) = ui_state.rename_feature_dialog.take() {
        let mut close = false;
        let mut commit = false;
        egui::Window::new("Rename Feature")
            .open_at(ui.ctx(), egui::Id::new("Rename Feature"), egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .resizable(true)
            .min_size(crate::widgets::DIALOG_MIN_SIZE)
            .collapsible(false)
            .show_dialog(ui.ctx(), |ui| {
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    commit |= crate::widgets::rename_field(ui, egui::Id::new(("Rename Feature", fid)), &mut name);
                });
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() {
                        commit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if commit {
            rpc.send(ClientRequest::RenameFeature {
                feature_id: fid,
                name,
            });
        } else if !close {
            ui_state.rename_feature_dialog = Some((fid, name));
        }
    }

    if let Some((pid, mut name)) = ui_state.rename_part_dialog.take() {
        let mut close = false;
        let mut commit = false;
        egui::Window::new("Rename Part")
            .open_at(ui.ctx(), egui::Id::new("Rename Part"), egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .resizable(true)
            .min_size(crate::widgets::DIALOG_MIN_SIZE)
            .collapsible(false)
            .show_dialog(ui.ctx(), |ui| {
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    commit |= crate::widgets::rename_field(ui, egui::Id::new(("Rename Part", pid)), &mut name);
                });
                ui.horizontal(|ui| {
                    if ui.button("Rename").clicked() {
                        commit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if commit {
            rpc.send(ClientRequest::RenamePart { part_id: pid, name });
        } else if !close {
            ui_state.rename_part_dialog = Some((pid, name));
        }
    }
}

/// Rows of the Part Studio feature tree in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FeatureTreeRow {
    /// Index into the (feature) folder list.
    Folder(usize),
    /// Index into the feature list; `depth` 1 = inside an expanded folder.
    Feature { idx: usize, depth: u8 },
}

/// Folders first, each followed by its features while expanded; then every feature that no
/// folder holds. A feature is shown once (in the first folder that lists it).
fn feature_tree_rows(features: &[FeatureNode], folders: &[TreeFolder]) -> Vec<FeatureTreeRow> {
    let mut rows = Vec::new();
    let mut placed = vec![false; features.len()];
    for (fi, folder) in folders.iter().enumerate() {
        rows.push(FeatureTreeRow::Folder(fi));
        for &item in &folder.item_ids {
            if let Some(idx) = features.iter().position(|f| f.id() == item)
                && !placed[idx]
            {
                placed[idx] = true;
                if !folder.collapsed {
                    rows.push(FeatureTreeRow::Feature { idx, depth: 1 });
                }
            }
        }
    }
    for (idx, was_placed) in placed.iter().enumerate() {
        if !was_placed {
            rows.push(FeatureTreeRow::Feature { idx, depth: 0 });
        }
    }
    rows
}

/// `[+ Folder]`: a new feature folder holding the currently selected features.
fn new_feature_folder_request(ui_state: &ClientUiState) -> ClientRequest {
    let next_folder_idx = ui_state.snapshot.folders.iter().filter(|f| f.kind == "feature").count() + 1;
    let mut item_ids: Vec<u64> = ui_state
        .selected_feature_ids
        .iter()
        .copied()
        .filter(|id| ui_state.snapshot.features.iter().any(|f| f.id() == *id))
        .collect();
    crate::selection::dedup_in_order(&mut item_ids);
    ClientRequest::UpsertFolder {
        folder: TreeFolder {
            id: 0, // node allocates a collision-free id
            name: format!("Folder {next_folder_idx}"),
            kind: "feature".into(),
            item_ids,
            collapsed: false,
        },
    }
}

/// "Delete Folder": removes the folder(s) only (never the grouped features).
fn folder_delete_request(ui_state: &ClientUiState, folder_id: u64) -> ClientRequest {
    let ids = if ui_state.selected_folder_ids.contains(&folder_id) {
        ui_state.selected_folder_ids.clone()
    } else {
        vec![folder_id]
    };
    delete_items_request(Vec::new(), Vec::new(), ids)
}

fn draw_feature_folder_row(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle, folder: &TreeFolder, read_only: bool) {
    ui.horizontal(|ui| {
        let mut f_clone = folder.clone();
        let chevron = if f_clone.collapsed { ">" } else { "v" };
        if ui.add_enabled(!read_only, egui::Button::new(chevron).small()).clicked() {
            f_clone.collapsed = !f_clone.collapsed;
            rpc.send(ClientRequest::UpsertFolder { folder: f_clone });
        }
        let is_sel = ui_state.selected_folder_ids.contains(&folder.id);
        let resp = crate::widgets::row_label(ui, is_sel, format!("[Folder] {} ({})", folder.name, folder.item_ids.len()), 0.0);
        if resp.clicked() || (resp.secondary_clicked() && !is_sel) {
            click_folder_row(ui_state, folder.id, resp.clicked() && ui_state.ctrl_held);
        }
        resp.context_menu(|ui| {
            if ui.add_enabled(!read_only, egui::Button::new("Delete Folder")).clicked() {
                rpc.send(folder_delete_request(ui_state, folder.id));
                ui_state.selected_folder_ids.clear();
                ui.close_menu();
            }
        });
    });
}

/// Pointer input of one feature row for one frame.
#[derive(Clone, Copy, Debug, Default)]
struct FeatureRowInput {
    clicked: bool,
    right_select: bool,
    /// egui's double-click (it counts clicks by time and distance only, not by row).
    double_clicked: bool,
    /// Both clicks of it arrived in one frame, so both hit this row.
    both_at_once: bool,
}

/// Selection / edit logic of a feature row click. Returns `true` when the row must be opened
/// for editing: only a double-click on the SAME feature as the previous click (rapid clicks on
/// two different rows are two selections, never an edit).
fn feature_row_clicked(ui_state: &mut ClientUiState, features: &[FeatureNode], node: &FeatureNode, input: FeatureRowInput) -> bool {
    let id = node.id();
    let mut edit = false;
    if input.clicked
        && let FeatureNode::Plane(pl) = node
        && !ui_state.sketch_changing_plane
        && crate::viewport_input::select_plane_in_sketch(
            ui_state,
            inventia_protocol::ExternalRefSource::CustomPlane { plane_id: id },
            &pl.frame,
            &pl.name,
        )
    {
        return false;
    }
    if input.clicked {
        edit = input.double_clicked && (input.both_at_once || ui_state.last_feature_click == Some(id));
        ui_state.last_feature_click = Some(id);
    } else if input.right_select {
        ui_state.last_feature_click = None;
    }
    if input.clicked || input.right_select {
        // Multi-select features (Ctrl toggles, Shift extends); Delete removes all.
        let order: Vec<u64> = features.iter().map(|f| f.id()).collect();
        let anchor = ui_state.selected_feature_ids.last().copied();
        let (ctrl, shift) = if input.right_select { (false, false) } else { (ui_state.ctrl_held, ui_state.shift_held) };
        if !ctrl && !shift {
            ui_state.selected_folder_ids.clear();
            ui_state.clear_datum_selection();
        }
        click_select(&mut ui_state.selected_feature_ids, anchor, id, &order, ctrl, shift);
        if let FeatureNode::Plane(pl) = node
            && ui_state.selected_feature_ids.contains(&pl.id)
        {
            ui_state.selected_custom_plane = Some(pl.id);
            ui_state.selected_faces.clear();
        } else if ui_state.selected_custom_plane.is_some_and(|p| !ui_state.selected_feature_ids.contains(&p)) {
            ui_state.selected_custom_plane = None;
        }
        ui_state.overlay_dirty = true;
    }
    edit
}

/// What the feature rows asked for while `snapshot.features` was moved out of the state.
#[derive(Default)]
struct FeatureTreeActions {
    set_rollback_to: Option<Option<FeatureId>>,
    edit_feature_node: Option<FeatureNode>,
    delete_feature: Option<FeatureId>,
}

/// Restores `snapshot.features` FIRST, then runs the requested actions (they read the snapshot).
fn apply_feature_tree_actions(
    ui_state: &mut ClientUiState,
    features: Vec<FeatureNode>,
    actions: FeatureTreeActions,
    camera: &mut OrbitCamera,
    rpc: &RpcClientHandle,
) {
    ui_state.snapshot.features = features;
    if let Some(before_id) = actions.set_rollback_to {
        rpc.send(ClientRequest::SetRollback { before_feature_id: before_id });
    }
    if let Some(id) = actions.delete_feature {
        if !ui_state.selected_feature_ids.contains(&id) {
            ui_state.selected_feature_ids = vec![id];
        }
        // The whole selection, one undo step (dependents cascade server-side).
        crate::viewport_input::delete_selection(ui_state, rpc);
    }
    if let Some(node) = actions.edit_feature_node {
        start_edit_feature(node, ui_state, camera, rpc);
    }
}

pub(crate) fn start_edit_feature(
    node: FeatureNode,
    ui_state: &mut ClientUiState,
    camera: &mut OrbitCamera,
    rpc: &RpcClientHandle,
) {
    if ui_state.refuse_edit() {
        return;
    }
    // The model is shown as it was before the feature while it is edited: its preview takes the
    // feature's place from the first moment, so the part does not vanish until a value changes.
    let preview = matches!(
        node,
        FeatureNode::Extrude(_) | FeatureNode::Revolve(_) | FeatureNode::Sweep(_) | FeatureNode::Fillet(_) | FeatureNode::Chamfer(_) | FeatureNode::Mirror(_) | FeatureNode::Boolean(_)
            | FeatureNode::Hole(_) | FeatureNode::Loft(_) | FeatureNode::Surface(_) | FeatureNode::SheetMetal(_) | FeatureNode::Frame(_) | FeatureNode::Body(_)
    )
    .then(|| node.clone());
    match node {
        FeatureNode::Plane(pl) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(pl.id),
            });
            ui_state.plane_dialog = Some(PlaneDialogState {
                editing_feature_id: Some(pl.id),
                name: pl.name.clone(),
                base: pl.base.clone(),
                offset_mm: pl.offset_mm,
                tilt_u_deg: pl.tilt_u_deg,
                tilt_v_deg: pl.tilt_v_deg,
                mode_index: 0,
                picked_points_mm: Vec::new(),
                picked_line_mm: None,
                angle_deg: 0.0,
                offset_expr: pl.offset_expr.clone().filter(|x| !x.trim().is_empty()).unwrap_or_else(|| format!("{}", pl.offset_mm)),
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Sketch(sk) => {
            ui_state.start_edit_sketch(sk.id, camera, rpc);
        }
        FeatureNode::Extrude(ext) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(ext.id),
            });
            ui_state.extrude_dialog = Some(ExtrudeDialogState {
                editing_feature_id: Some(ext.id),
                sketch_id: ext.sketch_id,
                selected_regions: ext.selected_regions.clone(),
                selected_faces: ext.selected_faces.clone(),
                depth_mm: ext.depth_mm,
                depth_expr: ext.depth_expr.clone().unwrap_or_default(),
                offset_mm: ext.offset_mm,
                offset_expr: ext.offset_expr.clone().unwrap_or_default(),
                symmetric: ext.symmetric,
                mode: ext.mode,
                target_parts: ext.target_parts.clone(),
                merge_all: ext.merge_all,
                picking_merge_scope: false,
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Revolve(rev) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(rev.id),
            });
            ui_state.revolve_dialog = Some(RevolveDialogState {
                editing_feature_id: Some(rev.id),
                sketch_id: rev.sketch_id,
                selected_regions: rev.selected_regions.clone(),
                axis: rev.axis,
                angle_deg: rev.angle_deg,
                symmetric: rev.symmetric,
                mode: rev.mode,
                target_parts: rev.target_parts.clone(),
                merge_all: rev.merge_all,
                picking_merge_scope: false,
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Sweep(sw) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(sw.id),
            });
            ui_state.editing_sweep = Some(SweepDialogState {
                editing_feature_id: Some(sw.id),
                profile_sketch_id: Some(sw.profile_sketch_id),
                selected_regions: sw.selected_regions.clone(),
                selected_faces: sw.selected_faces.clone(),
                path_sketch_id: Some(sw.path_sketch_id),
                path_curve_ids: sw.path_curve_ids.clone(),
                path_edges: sw.path_edges.clone(),
                mode: sw.mode,
                target_parts: sw.target_parts.clone(),
                merge_all: sw.merge_all,
                picking_slot: 0,
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Fillet(fil) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(fil.id),
            });
            ui_state.fillet_dialog = Some(FilletDialogState {
                editing_feature_id: Some(fil.id),
                name: fil.name.clone(),
                selected_edges: fil.edges.clone(),
                radius_mm: fil.radius_mm,
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Chamfer(ch) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(ch.id),
            });
            ui_state.chamfer_dialog = Some(ChamferDialogState {
                editing_feature_id: Some(ch.id),
                name: ch.name.clone(),
                selected_edges: ch.edges.clone(),
                mode: ch.mode,
                dist1_mm: ch.dist1_mm,
                dist2_mm: ch.dist2_mm,
                flip_direction: ch.flip_direction,
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Mirror(mir) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(mir.id),
            });
            ui_state.mirror_dialog = Some(MirrorDialogState {
                editing_feature_id: Some(mir.id),
                name: mir.name.clone(),
                target_parts: mir.target_parts.clone(),
                mirror_plane: mir.mirror_plane.clone(),
                merge: mir.merge,
                picking_merge_scope: true,
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Boolean(b) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(b.id),
            });
            ui_state.boolean_dialog = Some(BooleanDialogState {
                editing_feature_id: Some(b.id),
                name: b.name.clone(),
                op: b.op,
                targets: b.targets.clone(),
                tools: b.tools.clone(),
                keep_tools: b.keep_tools,
            });
            ui_state.overlay_dirty = true;
        }
        FeatureNode::Derived(der) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(der.id),
            });
            ui_state.open_derived_dialog();
            if let Some(d) = &mut ui_state.derived_dialog {
                d.editing_feature_id = Some(der.id);
                d.name = der.name.clone();
                d.external_doc_path = der.external_doc_path.clone();
                d.source_tab_id = der.source_tab_id;
                d.selected_part_ids = der.selected_part_ids.clone();
                d.picker = crate::collab::doc_picker::DocPickerState::from_existing(
                    der.external_doc_path.as_deref(),
                    der.source_tab_id,
                    &der.selected_part_ids,
                    der.source_version_tag.clone(),
                    &der.config_overrides,
                );
                if der.external_doc_path.is_none() {
                    d.available_parts = ui_state
                        .snapshot
                        .part_catalog
                        .iter()
                        .filter(|c| c.tab_id == der.source_tab_id)
                        .map(|c| (c.part.part_id, c.part.name.clone()))
                        .collect();
                }
            }
            ui_state.overlay_dirty = true;
        }
        FeatureNode::CustomScript(custom) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback {
                before_feature_id: Some(custom.id),
            });
            crate::inspector_panels::open_custom_script_dialog_for_editing(ui_state, &custom);
            ui_state.overlay_dirty = true;
        }
        node @ (FeatureNode::Hole(_) | FeatureNode::Loft(_) | FeatureNode::Surface(_) | FeatureNode::SheetMetal(_) | FeatureNode::Frame(_) | FeatureNode::Body(_)) => {
            ui_state.close_all_dialogs(rpc);
            rpc.send(ClientRequest::SetRollback { before_feature_id: Some(node.id()) });
            ui_state.modelling_dialog = Some(crate::modelling_dialog::ModellingDialog::new(node));
            ui_state.overlay_dirty = true;
        }
        FeatureNode::ImportStep(_) | FeatureNode::AssemblySketch(_) => {}
    }
    if preview.is_some() {
        rpc.set_preview(preview);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_math::DatumPlane;
    use inventia_protocol::{ExtrudeMode, CustomScriptData, SketchPlaneRef};

    #[test]
    fn test_custom_script_tree_node() {
        let custom = CustomScriptData {
            id: 42,
            name: "Spur Gear 1".into(),
            script_uuid: "py-spur-gear".into(),
            script_name: "Spur Gear".into(),
            script_py: "def generate(): pass".into(),
            param_values: vec![("module_mm".into(), 2.0), ("teeth_count".into(), 24.0)],
            plane: SketchPlaneRef::Datum(DatumPlane::Top),
            mode: ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
        };
        let node = FeatureNode::CustomScript(custom);
        assert_eq!(node.id(), 42);
        assert_eq!(node.name(), "Spur Gear 1");
    }

    #[test]
    fn a_failed_feature_is_found_in_the_rebuild_message() {
        let e = Some("Fillet 1: The radius 100 mm does not fit; Fillet 10: gone");
        assert_eq!(feature_problem(e, "Fillet 10"), Some("gone"));
        assert!(feature_problem(e, "Fillet 1").unwrap().starts_with("The radius"));
        assert_eq!(feature_problem(e, "Extrude 1"), None);
    }

    fn sketch(id: u64) -> FeatureNode {
        FeatureNode::Sketch(inventia_protocol::SketchData::new(id, format!("Sketch {id}"), SketchPlaneRef::Datum(DatumPlane::Top)))
    }

    fn folder(id: u64, items: &[u64], collapsed: bool) -> TreeFolder {
        TreeFolder { id, name: format!("F{id}"), kind: "feature".into(), item_ids: items.to_vec(), collapsed }
    }

    fn state_with_features(ids: &[u64]) -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.features = ids.iter().map(|&i| sketch(i)).collect();
        ui
    }

    #[test]
    fn delete_feature_menu_action_sends_delete_items_after_features_are_restored() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = state_with_features(&[1, 2, 3]);
        // Mid-frame state of draw_part_studio_tree_panel: the list is moved out.
        let features = std::mem::take(&mut ui.snapshot.features);
        let actions = FeatureTreeActions { delete_feature: Some(2), ..Default::default() };
        apply_feature_tree_actions(&mut ui, features, actions, &mut cam, &rpc);

        assert_eq!(ui.snapshot.features.len(), 3, "features restored");
        let (reqs, _) = rpc.take_queued();
        assert!(
            matches!(reqs.as_slice(), [ClientRequest::DeleteItems { feature_ids, .. }] if *feature_ids == vec![2]),
            "got {reqs:?}"
        );
    }

    #[test]
    fn edit_feature_drops_the_previous_dialog_preview_and_sets_rollback_last() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cam = OrbitCamera::default();
        let mut ui = state_with_features(&[1]);
        ui.open_extrude_for_sketch(1, &rpc);
        ui.snapshot.preview_mesh = Some(Default::default());
        ui.snapshot.rollback_before = Some(1);
        rpc.take_queued();

        let node = sketch(1);
        start_edit_feature(node, &mut ui, &mut cam, &rpc);
        assert!(ui.extrude_dialog.is_none());
        assert!(ui.snapshot.preview_mesh.is_none());
        assert!(matches!(rpc.take_queued().1, Some(None)));

        // Editing an extrude while another dialog (with preview) is open.
        ui.snapshot.preview_mesh = Some(Default::default());
        ui.open_extrude_for_sketch(1, &rpc);
        let ext = inventia_protocol::ExtrudeData {
            id: 9, name: "E".into(), sketch_id: 1, selected_regions: Vec::new(), selected_faces: Vec::new(),
            depth_mm: 5.0, depth_expr: None, offset_mm: 0.0, offset_expr: None, symmetric: false,
            mode: ExtrudeMode::New, target_parts: Vec::new(), merge_all: true,
        };
        rpc.take_queued();
        start_edit_feature(FeatureNode::Extrude(ext), &mut ui, &mut cam, &rpc);
        assert_eq!(ui.extrude_dialog.as_ref().unwrap().editing_feature_id, Some(9));
        let (reqs, preview) = rpc.take_queued();
        assert!(matches!(preview, Some(Some(FeatureNode::Extrude(ref e))) if e.id == 9), "the edited feature stays visible: {preview:?}");
        // The rollback request for the edited feature is the LAST one (nothing resets it after).
        assert!(matches!(reqs.last(), Some(ClientRequest::SetRollback { before_feature_id: Some(9) })), "got {reqs:?}");
    }

    #[test]
    fn folder_creation_seeds_selected_features() {
        let mut ui = state_with_features(&[1, 2, 3]);
        ui.selected_feature_ids = vec![3, 1, 99];
        let ClientRequest::UpsertFolder { folder } = new_feature_folder_request(&ui) else { panic!("not a folder upsert") };
        assert_eq!(folder.kind, "feature");
        assert_eq!(folder.item_ids, vec![3, 1], "unknown ids dropped, selection order kept");
        assert_eq!(folder.id, 0);
    }

    #[test]
    fn grouped_features_render_inside_expanded_folder_only_once() {
        let ui = state_with_features(&[1, 2, 3]);
        let rows = feature_tree_rows(&ui.snapshot.features, &[folder(10, &[2, 3], false)]);
        assert_eq!(
            rows,
            vec![
                FeatureTreeRow::Folder(0),
                FeatureTreeRow::Feature { idx: 1, depth: 1 },
                FeatureTreeRow::Feature { idx: 2, depth: 1 },
                FeatureTreeRow::Feature { idx: 0, depth: 0 },
            ]
        );
        // Collapsed: hidden, and not leaking into the top-level list.
        let rows = feature_tree_rows(&ui.snapshot.features, &[folder(10, &[2, 3], true)]);
        assert_eq!(rows, vec![FeatureTreeRow::Folder(0), FeatureTreeRow::Feature { idx: 0, depth: 0 }]);
        // A feature listed by two folders shows once.
        let rows = feature_tree_rows(&ui.snapshot.features, &[folder(10, &[2], false), folder(11, &[2], false)]);
        assert_eq!(rows.iter().filter(|r| matches!(r, FeatureTreeRow::Feature { idx: 1, .. })).count(), 1);
    }

    #[test]
    fn deleting_a_folder_sends_only_the_folder_ids() {
        let mut ui = state_with_features(&[1, 2]);
        ui.snapshot.folders = vec![folder(10, &[1], false), folder(11, &[2], false)];
        ui.selected_feature_ids = vec![1];
        match folder_delete_request(&ui, 10) {
            ClientRequest::DeleteItems { folder_ids, feature_ids, instance_ids, mate_ids, connector_ids } => {
                assert_eq!(folder_ids, vec![10]);
                assert!(feature_ids.is_empty() && instance_ids.is_empty() && mate_ids.is_empty() && connector_ids.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
        ui.selected_folder_ids = vec![10, 11];
        let ClientRequest::DeleteItems { folder_ids, .. } = folder_delete_request(&ui, 11) else { panic!() };
        assert_eq!(folder_ids, vec![10, 11]);
    }

    #[test]
    fn rapid_clicks_on_different_features_are_not_a_double_click() {
        let mut ui = state_with_features(&[1, 2]);
        let feats = ui.snapshot.features.clone();
        let click = FeatureRowInput { clicked: true, right_select: false, double_clicked: false, both_at_once: false };
        let dbl = FeatureRowInput { clicked: true, right_select: false, double_clicked: true, both_at_once: false };

        assert!(!feature_row_clicked(&mut ui, &feats, &feats[0], click));
        // egui reports the second click as a double-click, but it hit another row.
        assert!(!feature_row_clicked(&mut ui, &feats, &feats[1], dbl));
        assert_eq!(ui.selected_feature_ids, vec![2]);

        assert!(feature_row_clicked(&mut ui, &feats, &feats[0], FeatureRowInput { both_at_once: true, ..dbl }), "a slow frame holds both clicks");
        feature_row_clicked(&mut ui, &feats, &feats[1], click);

        // Same row twice: edit.
        assert!(feature_row_clicked(&mut ui, &feats, &feats[1], dbl));
        assert_eq!(ui.selected_feature_ids, vec![2]);
    }

    fn mc(id: u64, visible: bool) -> inventia_protocol::MateReferenceDef {
        let mut m = inventia_protocol::MateReferenceDef::new(id, format!("MC{id}"), 1, inventia_math::MateFrame::default());
        m.visible = visible;
        m
    }

    #[test]
    fn clicking_a_connector_row_selects_it_so_delete_removes_it() {
        let mut ui = state_with_features(&[]);
        ui.snapshot.mate_references = vec![mc(5, true), mc(6, true)];
        ui.selected_feature_ids = vec![99];
        crate::connector_tree::click_connector_row(&mut ui, 5, false);
        assert_eq!(ui.selected_connector_ids, vec![5]);
        assert!(ui.selected_feature_ids.is_empty());
        crate::connector_tree::click_connector_row(&mut ui, 6, true);
        assert_eq!(ui.selected_connector_ids, vec![5, 6]);
        crate::connector_tree::click_connector_row(&mut ui, 5, true);
        assert_eq!(ui.selected_connector_ids, vec![6]);
        let req = crate::viewport_input::delete_selection_request(&ui);
        assert!(
            matches!(&req, Some(ClientRequest::DeleteItems { connector_ids, .. }) if *connector_ids == vec![6]),
            "got {req:?}"
        );
        // Same in an assembly tab.
        ui.snapshot.is_assembly = true;
        let req = crate::viewport_input::delete_selection_request(&ui);
        assert!(matches!(&req, Some(ClientRequest::DeleteItems { connector_ids, .. }) if *connector_ids == vec![6]));
    }

    #[test]
    fn manual_connectors_sit_in_the_features_section_in_creation_order() {
        let mut ui = state_with_features(&[1, 4]);
        // Listed flat and per part in the snapshot: one row each, ordered by id.
        ui.snapshot.mate_references = vec![mc(9, true), mc(3, true)];
        let rows = crate::connector_tree::manual_connectors(&ui, false);
        assert_eq!(rows.iter().map(|(_, m)| m.id).collect::<Vec<_>>(), vec![3, 9]);
        // Rolled back exactly when sequenced after the rollback bar.
        let rolled: Vec<bool> = rows.iter().map(|(_, m)| crate::connector_tree::connector_rolled_back(Some(4), m.id)).collect();
        assert_eq!(rolled, vec![false, true]);
        assert!(!crate::connector_tree::connector_rolled_back(None, 9));
    }

    #[test]
    fn connector_rows_toggle_visibility_through_upsert() {
        let shown = mc(7, true);
        let hidden = mc(8, false);
        assert!(matches!(
            crate::connector_tree::connector_visibility_request(&shown, !shown.visible),
            ClientRequest::UpsertMateReference { connector } if connector.id == 7 && !connector.visible
        ));
        assert!(matches!(
            crate::connector_tree::connector_visibility_request(&hidden, !hidden.visible),
            ClientRequest::UpsertMateReference { connector } if connector.id == 8 && connector.visible
        ));
    }

    #[test]
    fn hide_other_and_hide_all_emit_visibility_requests() {
        use crate::connector_tree::*;
        // Connectors.
        let mcs = [mc(1, true), mc(2, true), mc(3, false)];
        let others = connector_hide_requests(&mcs, Some(1));
        assert!(matches!(others.as_slice(), [ClientRequest::UpsertMateReference { connector }] if connector.id == 2 && !connector.visible));
        assert_eq!(connector_hide_requests(&mcs, None).len(), 2);

        // Sketches.
        let feats = vec![sketch(10), sketch(11), sketch(12)];
        // One request however many sketches: each one is a full answer from the node.
        let ids = |r: Option<ClientRequest>| match r {
            Some(ClientRequest::SetFeatureVisibility { feature_ids, visible: false }) => feature_ids,
            other => panic!("{other:?}"),
        };
        assert_eq!(ids(sketch_hide_request(&feats, Some(11))), [10, 12]);
        assert_eq!(ids(sketch_hide_request(&feats, None)), [10, 11, 12]);
        assert!(sketch_hide_request(&[], None).is_none());

        // Planes: datum planes via ONE SetDatumDisplay, custom planes per feature.
        let mut ui = state_with_features(&[]);
        let custom = FeatureNode::Plane(inventia_protocol::PlaneData::new_offset(20, "P".into(), SketchPlaneRef::Datum(DatumPlane::Top), 5.0));
        let feats = vec![custom];
        let others = plane_hide_requests(&ui, &feats, Some(KeepPlane::Datum(inventia_protocol::DatumKind::Front)));
        assert!(matches!(&others[0], ClientRequest::SetDatumDisplay { datums, visible: Some(false), .. }
            if *datums == vec![inventia_protocol::DatumKind::Top, inventia_protocol::DatumKind::Right]));
        assert!(matches!(&others[1], ClientRequest::SetFeatureVisibility { feature_ids, visible: false } if feature_ids == &[20]));
        let all = plane_hide_requests(&ui, &feats, None);
        assert!(matches!(&all[0], ClientRequest::SetDatumDisplay { datums, .. } if datums.len() == 3));
        let from_custom = plane_hide_requests(&ui, &feats, Some(KeepPlane::Feature(20)));
        assert_eq!(from_custom.len(), 1);
        ui.snapshot.features = feats;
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
    fn instance_row_hide_sends_one_batched_upsert_for_both_selected_instances() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = vec![test_instance(1), test_instance(2), test_instance(3)];
        ui.selected_instance_ids = vec![1, 2];
        assert_eq!(ui.selected_instance_set().len(), 2);
        // Right-clicking row 2 (inside the selection) hides both.
        rpc.send(instance_row_visibility_request(&ui, 2).expect("request"));
        let (reqs, _) = rpc.take_queued();
        match reqs.as_slice() {
            [ClientRequest::UpsertAssemblyInstances { instances, .. }] => {
                assert_eq!(instances.len(), 2);
                assert!(instances.iter().all(|i| !i.visible));
            }
            other => panic!("expected one batched upsert, got {other:?}"),
        }
    }

    #[test]
    fn part_row_hide_applies_to_every_selected_part() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.parts = vec![test_part(1), test_part(2), test_part(3)];
        ui.selected_part_ids = vec![1, 3];
        let reqs = part_row_visibility_requests(&ui, 3);
        assert!(matches!(reqs.as_slice(), [ClientRequest::SetPartVisibility { part_ids, visible: false }] if *part_ids == vec![1, 3]));
        // A row outside the selection acts alone.
        assert_eq!(part_row_visibility_requests(&ui, 2).len(), 1);
    }

    /// Runs `frames` frames of the assembly tree inside a resizable left panel and returns the
    /// panel width of each frame.
    fn assembly_panel_widths(ui: &mut ClientUiState, frames: usize) -> Vec<f32> {
        let ctx = egui::Context::default();
        let rpc = RpcClientHandle::detached_for_test();
        let mut widths = Vec::new();
        for i in 0..frames {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))),
                time: Some(i as f64 * 0.05),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                let r = egui::SidePanel::left("inventia_feature_tree").default_width(245.0).width_range(150.0..=900.0).resizable(true).show(ctx, |ui_| {
                    crate::widgets::keep_width(ui_, |ui_| draw_assembly_tree_panel(ui_, ui, &rpc));
                });
                widths.push(r.response.rect.width());
            });
        }
        widths
    }

    #[test]
    fn expanded_assembly_folder_does_not_grow_the_panel() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = (1..=4).map(test_instance).collect();
        ui.snapshot.folders = vec![
            TreeFolder { id: 100, name: "Group".into(), kind: "instance".into(), item_ids: vec![1, 2], collapsed: false },
            TreeFolder { id: 101, name: "Copies".into(), kind: "replicate".into(), item_ids: vec![3, 4], collapsed: false },
        ];
        let widths = assembly_panel_widths(&mut ui, 12);
        let first = widths[2];
        for (i, w) in widths.iter().enumerate().skip(2) {
            assert!((w - first).abs() < 0.5, "panel width changed at frame {i}: {widths:?}");
        }
        assert!(first < 400.0, "panel grew to {first}");
    }

    /// Every button of a narrow tree with a subassembly can be reached.
    #[test]
    fn nothing_is_cut_off_beside_a_subassembly() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let rpc = RpcClientHandle::detached_for_test();
        ui.snapshot.is_assembly = true;
        let sub = Some(inventia_protocol::SubMember { group: 100, tab_id: 5, member: 1, translation_mm: [0.0; 3], rotation_deg: [0.0; 3] });
        ui.snapshot.assembly_instances = vec![AssemblyInstance { sub, ..test_instance(1) }];
        let name = "UAV-1200 Full assembly of everything <1>".into();
        ui.snapshot.folders = vec![TreeFolder { id: 100, name, kind: "subassembly:5".into(), item_ids: vec![1], collapsed: true }];
        let mut h = crate::test_ui::UiHarness::with_size(1280.0, 800.0);
        h.settle(|ctx| {
            egui::SidePanel::left("tree").exact_width(245.0).show(ctx, |ui_| {
                crate::widgets::keep_width(ui_, |ui_| draw_assembly_tree_panel(ui_, &mut ui, &rpc));
            });
        });
        let texts = h.texts_with_rects();
        assert!(texts.iter().any(|t| t.0 == "[free]") && texts.iter().any(|t| t.0.starts_with("No assembly mates")));
        let cut: Vec<_> = texts.iter().filter(|t| t.1.right() > 247.0).collect();
        assert!(cut.is_empty(), "{cut:?}");
    }

    /// The panel is as wide as it was made, however long the names are.
    #[test]
    fn long_names_do_not_widen_the_tree() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        ui.snapshot.assembly_instances = (1..=4)
            .map(|i| AssemblyInstance { name: format!("A part with a name that nobody would want to read in full {i}"), ..test_instance(i) })
            .collect();
        ui.snapshot.assembly_mates =
            vec![inventia_math::AssemblyMateSpec { id: 20, name: "Another very long name for one mate".into(), instance_a: 3, instance_b: 1, ..Default::default() }];
        ui.snapshot.folders =
            vec![TreeFolder { id: 100, name: "A folder that is named at great length too".into(), kind: "instance".into(), item_ids: vec![1, 2], collapsed: false }];
        let widths = assembly_panel_widths(&mut ui, 8);
        assert!(widths.iter().skip(2).all(|w| *w < 265.0), "{widths:?}");
    }

    #[test]
    fn open_instance_connectors_and_replicate_mates_keep_the_panel_width() {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        ui.snapshot.is_assembly = true;
        let mut part = test_part(1);
        part.mate_references = vec![mc(7, true), mc(8, false)];
        ui.snapshot.parts = vec![part];
        ui.snapshot.assembly_instances = (1..=4).map(test_instance).collect();
        ui.snapshot.assembly_mates = vec![
            inventia_math::AssemblyMateSpec { id: 20, name: "M".into(), instance_a: 3, instance_b: 1, ..Default::default() },
            inventia_math::AssemblyMateSpec { id: 21, name: "N".into(), instance_a: 1, instance_b: 2, ..Default::default() },
        ];
        ui.snapshot.folders =
            vec![TreeFolder { id: 101, name: "Copies".into(), kind: "replicate".into(), item_ids: vec![3, 4], collapsed: false }];
        // Open every instance node so the connector rows are drawn too.
        let ctx_widths = {
            let ctx = egui::Context::default();
            let rpc = RpcClientHandle::detached_for_test();
            let mut widths = Vec::new();
            for i in 0..12 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0))),
                    time: Some(i as f64 * 0.05),
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    let r = egui::SidePanel::left("inventia_feature_tree").default_width(245.0).resizable(true).show(ctx, |ui_| {
                        for inst in 1..=4u64 {
                            let id = ui_.make_persistent_id(("assembly_instance_node", inst));
                            let mut st = egui::collapsing_header::CollapsingState::load_with_default_open(ui_.ctx(), id, true);
                            st.set_open(true);
                            st.store(ui_.ctx());
                        }
                        draw_assembly_tree_panel(ui_, &mut ui, &rpc);
                    });
                    widths.push(r.response.rect.width());
                });
            }
            widths
        };
        let first = ctx_widths[2];
        for (i, w) in ctx_widths.iter().enumerate().skip(2) {
            assert!((w - first).abs() < 0.5, "panel width changed at frame {i}: {ctx_widths:?}");
        }
    }

    // --- Feature / datum rows through the whole studio UI ---

    use crate::test_ui::UiHarness;

    struct Studio {
        cam: OrbitCamera,
        launcher: crate::launcher::LauncherState,
        telemetry: crate::profiler_window::ProfilerTelemetry,
        rpc: RpcClientHandle,
    }

    fn studio() -> Studio {
        let mut launcher = crate::launcher::LauncherState::load();
        launcher.in_launcher = false;
        Studio {
            cam: OrbitCamera::default(),
            launcher,
            telemetry: crate::profiler_window::ProfilerTelemetry::new(),
            rpc: RpcClientHandle::detached_for_test(),
        }
    }

    fn plane_feature(id: u64, visible: bool) -> FeatureNode {
        let mut p = inventia_protocol::PlaneData::new_offset(id, format!("Plane {id}"), SketchPlaneRef::Datum(DatumPlane::Top), 10.0);
        p.visible = visible;
        FeatureNode::Plane(p)
    }

    fn visibility_requests(rpc: &RpcClientHandle) -> Vec<(u64, bool)> {
        rpc.take_queued()
            .0
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::SetFeatureVisibility { feature_ids, visible } => Some((feature_ids[0], visible)),
                _ => None,
            })
            .collect()
    }

    /// Clicks the Show / Hide button at the end of the row whose label contains `row_text`.
    fn click_row_button(h: &mut UiHarness, row_text: &str, button: &str, mut draw: impl FnMut(&egui::Context)) {
        let row = h.find(row_text).unwrap_or_else(|| panic!("no row {row_text:?}"));
        // Hover the row so its button is drawn.
        h.frame(vec![egui::Event::PointerMoved(row.center())], &mut draw);
        h.frame(Vec::new(), &mut draw);
        let btn = h
            .texts_with_rects()
            .into_iter()
            .filter(|(t, r)| t == button && (r.center().y - row.center().y).abs() < 8.0)
            .map(|(_, r)| r)
            .next()
            .unwrap_or_else(|| panic!("no {button:?} button on row {row_text:?}"));
        let press = |pressed| egui::Event::PointerButton { pos: btn.center(), button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE };
        h.frame(vec![egui::Event::PointerMoved(btn.center())], &mut draw);
        h.frame(vec![press(true)], &mut draw);
        h.frame(vec![press(false)], &mut draw);
        h.frame(Vec::new(), &mut draw);
    }

    #[test]
    fn default_plane_rows_have_no_sketch_or_plane_buttons_but_the_menu_keeps_them() {
        let mut ui = state_with_features(&[]);
        let mut s = studio();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| crate::ui_panels::draw_ui(ctx, &mut ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("[Pl] Top") && h.has_text("[Pl] Front") && h.has_text("[Pl] Right"));
        assert_eq!(h.texts_equal("Sketch"), 1, "the toolbar button only, none on the rows");
        assert_eq!(h.texts_equal("+Plane"), 0, "no row +Plane button");
        h.secondary_click_text("[Pl] Front", &mut draw);
        assert!(h.find_exact("Create Sketch").is_some() && h.find_exact("+ Offset Plane").is_some(), "the context menu keeps both");
    }

    #[test]
    fn show_and_hide_buttons_on_sketch_and_plane_rows_send_feature_visibility() {
        let mut ui = state_with_features(&[1]);
        ui.snapshot.features.push(plane_feature(2, false));
        let mut s = studio();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| crate::ui_panels::draw_ui(ctx, &mut ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        visibility_requests(&s.rpc);
        click_row_button(&mut h, "[Sk] Sketch 1", "Hide", &mut draw);
        assert_eq!(visibility_requests(&s.rpc), vec![(1, false)], "Hide on a sketch row");
        click_row_button(&mut h, "[Pl] Plane 2", "Show", &mut draw);
        assert_eq!(visibility_requests(&s.rpc), vec![(2, true)], "Show on a plane feature row");
        // A plain click on the row label still selects the feature.
        h.click_text("[Sk] Sketch 1", &mut draw);
        drop(draw);
        assert_eq!(ui.selected_feature_ids, vec![1]);
    }

    #[test]
    fn show_on_a_default_plane_turns_the_planes_toggle_on() {
        let mut ui = state_with_features(&[]);
        ui.show_datums = false;
        inventia_protocol::datum::apply_datum_display(&mut ui.snapshot.datum_display, inventia_protocol::DatumKind::Top, None, Some(false), None);
        let mut s = studio();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| crate::ui_panels::draw_ui(ctx, &mut ui, &mut s.cam, &s.rpc, &mut s.launcher, &mut s.telemetry);
        h.settle(&mut draw);
        s.rpc.take_queued();
        click_row_button(&mut h, "[Pl] Top", "Show", &mut draw);
        drop(draw);
        let sent = s.rpc.take_queued().0;
        assert!(
            sent.iter().any(|r| matches!(r, ClientRequest::SetDatumDisplay { datums, visible: Some(true), .. } if *datums == vec![inventia_protocol::DatumKind::Top])),
            "got {sent:?}"
        );
        assert!(ui.show_datums, "the toolbar Planes toggle is turned on");
    }

    /// A real double-click on a feature row opens the feature.
    #[test]
    fn double_clicking_a_feature_row_opens_it() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut ui_state = state_with_features(&[1, 2]);
        ui_state.connected = true;
        let mut cam = OrbitCamera::default();
        let mut h = crate::test_ui::UiHarness::new();
        let mut draw = |ctx: &egui::Context| {
            egui::SidePanel::left("t").default_width(300.0).show(ctx, |ui| draw_tree_panel(ui, &mut ui_state, &mut cam, &rpc));
        };
        h.settle(&mut draw);
        let row = h.find("Sketch 2").expect("the row").center();
        h.click_at(row, &mut draw);
        h.click_at(row, &mut draw);
        assert_eq!(ui_state.active_sketch.as_ref().map(|s| s.sketch.id), Some(2));
    }
}
