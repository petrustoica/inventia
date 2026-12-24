#![forbid(unsafe_code)]

//! Version & branch panel, merge dialog, sync status pill, read-only banner and
//! collaborator presence chips.

use std::collections::HashMap;

use egui::{Align, Layout, RichText, ScrollArea, vec2};
use inventia_protocol::cloud::{
    ChangeKind, CloudRequest, DocSyncState, MergeSide, OpenTarget, Permissions, RemoteConnState, VersionInfo,
    LOCAL_REMOTE_ID,
};
use inventia_protocol::{ClientRequest, DocumentSnapshot, HistoryEntry};

use super::state::{CloudDialog, CloudEffect, CloudState, DocLocation, NamePromptKind};
use super::util::{self, ACCENT, DANGER, MUTED, SUCCESS, WARN};
use crate::rpc_client::RpcClientHandle;
use crate::widgets::WindowPlacement as _;

fn clean_label(label: &str) -> &str {
    label.split(" (done by ").next().unwrap_or(label).split(" (by ").next().unwrap_or(label).trim()
}

fn change_kind_label(k: ChangeKind) -> &'static str {
    match k {
        ChangeKind::Added => "Added",
        ChangeKind::Modified => "Modified",
        ChangeKind::Removed => "Removed",
    }
}

/// Returns `Some(entry_id)` when the user checked out a history entry (caller restores the
/// camera that was saved for it).
pub fn draw_version_panel(
    ctx: &egui::Context,
    cloud: &mut CloudState,
    snapshot: &DocumentSnapshot,
    rpc: &RpcClientHandle,
) -> Option<u64> {
    if !cloud.version_panel_open {
        return None;
    }
    let branch = snapshot.active_branch.clone();
    let doc_open = cloud.open_doc.is_some();
    if doc_open {
        let want = cloud.open_doc_id().map(|d| (d.to_string(), branch.clone()));
        if cloud.history.loaded_for != want && !cloud.history.loading {
            cloud.refresh_version_panel(rpc, &branch);
        }
    }
    let perms = cloud.doc_permissions();
    let can_edit = perms.can_edit();
    let default_branch = cloud.open_doc.as_ref().map(|d| d.default_branch.clone()).unwrap_or_else(|| "main".into());

    let mut checkout: Option<u64> = None;
    let mut open = true;
    egui::Window::new("Versions & history")
        .id(egui::Id::new("versions_panel"))
        .open(&mut open)
        .default_pos(egui::pos2(ctx.screen_rect().right() - 440.0, 60.0))
        .default_size(vec2(410.0, 580.0))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .show_dialog(ctx, |ui| {
            // ------------------------------------------------------------ branches
            ui.horizontal(|ui| {
                ui.label(RichText::new("Branch").strong());
                let mut sel = branch.clone();
                egui::ComboBox::from_id_salt("vc_branch_combo").selected_text(&sel).width(160.0).show_ui(ui, |ui| {
                    if snapshot.branches.is_empty() {
                        ui.selectable_value(&mut sel, branch.clone(), &branch);
                    }
                    for b in &snapshot.branches {
                        let label = if b.name == default_branch { format!("{} (default)", b.name) } else { b.name.clone() };
                        ui.selectable_value(&mut sel, b.name.clone(), label);
                    }
                });
                if sel != branch {
                    rpc.send(ClientRequest::SwitchBranch { branch_name: sel });
                }
                if ui.add_enabled(can_edit && snapshot.branches.len() > 1, egui::Button::new("Merge...")).clicked() {
                    let source = snapshot.branches.iter().map(|b| b.name.clone()).find(|n| *n != branch).unwrap_or_default();
                    cloud.open_merge_dialog(rpc, source, branch.clone());
                }
                let deletable = can_edit && doc_open && branch != default_branch;
                if ui
                    .add_enabled(deletable, egui::Button::new("Delete"))
                    .on_hover_text("Delete this branch")
                    .on_disabled_hover_text("The default branch cannot be deleted")
                    .clicked()
                {
                    cloud.dialog = Some(CloudDialog::ConfirmDeleteBranch { branch: branch.clone() });
                }
            });
            ui.add_enabled_ui(can_edit, |ui| {
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut cloud.version_ui.new_branch).hint_text("New branch name").desired_width(150.0),
                    );
                    let has_sel = cloud.version_ui.selected_entry.is_some();
                    ui.add_enabled(has_sel, egui::Checkbox::new(&mut cloud.version_ui.branch_from_selected, "from selected"));
                    let name = cloud.version_ui.new_branch.trim().to_string();
                    let ok = !name.is_empty() && !snapshot.branches.iter().any(|b| b.name == name);
                    if (ui.add_enabled(ok, egui::Button::new("Create branch")).clicked() || (ok && resp.lost_focus() && util::enter_pressed(ui)))
                        && ok
                    {
                        let from = if cloud.version_ui.branch_from_selected { cloud.version_ui.selected_entry } else { None };
                        rpc.send(ClientRequest::CreateBranch { branch_name: name, from_entry_id: from });
                        cloud.version_ui.new_branch.clear();
                    }
                });
            });
            ui.separator();

            // ------------------------------------------------------------ versions
            ui.add_enabled_ui(can_edit && doc_open, |ui| {
                ui.label(RichText::new("Create version").strong());
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut cloud.version_ui.version_name).hint_text("Name, e.g. V2").desired_width(110.0));
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut cloud.version_ui.version_desc).hint_text("Description (optional)").desired_width(170.0),
                    );
                    let name = cloud.version_ui.version_name.trim().to_string();
                    let ok = !name.is_empty() && !cloud.versions.iter().any(|v| v.name == name);
                    if (ui.add_enabled(ok, egui::Button::new("Create")).clicked() || (ok && resp.lost_focus() && util::enter_pressed(ui)))
                        && ok
                    {
                        let description = cloud.version_ui.version_desc.trim().to_string();
                        cloud.send_then(
                            rpc,
                            CloudRequest::CreateVersionAt { name, description, entry_id: None },
                            vec![CloudRequest::ListVersions],
                        );
                        cloud.version_ui.version_name.clear();
                        cloud.version_ui.version_desc.clear();
                    }
                });
            });
            ui.separator();

            // ------------------------------------------------------------ history
            ui.horizontal(|ui| {
                ui.label(RichText::new("History").strong());
                ui.label(RichText::new(format!("on {branch}")).color(MUTED));
                if cloud.history.loading {
                    ui.spinner();
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if doc_open && ui.small_button("Refresh").clicked() {
                        cloud.refresh_version_panel(rpc, &branch);
                    }
                });
            });

            let versions_by_entry: HashMap<u64, &VersionInfo> = cloud.versions.iter().map(|v| (v.entry_id, v)).collect();
            let use_cloud = doc_open && cloud.history.loaded_for.is_some() && cloud.history.branch == branch;
            let legacy: Vec<&HistoryEntry>;
            let entries: Vec<&HistoryEntry> = if use_cloud {
                cloud.history.entries.iter().collect()
            } else {
                legacy = snapshot.history_log.iter().rev().collect();
                legacy
            };

            enum RowAct {
                Checkout(u64, Option<String>),
                Select(u64),
                Prompt(NamePromptKind, String),
                Restore(u64, String),
                LoadMore(u64),
            }
            let mut row_act: Option<RowAct> = None;
            ScrollArea::vertical().id_salt("vc_history_scroll").auto_shrink([false, false]).show(ui, |ui| {
                if entries.is_empty() {
                    util::empty_state(ui, "No history yet", "Every change you make is recorded here automatically.");
                }
                for e in &entries {
                    let version = versions_by_entry.get(&e.id).copied();
                    let version_name = version.map(|v| v.name.clone()).or_else(|| e.version_tag.clone());
                    let is_current = snapshot.active_history_id == Some(e.id);
                    let is_selected = cloud.version_ui.selected_entry == Some(e.id);
                    ui.push_id(e.id, |ui| {
                        let frame = egui::Frame::new()
                            .fill(if version_name.is_some() { WARN.gamma_multiply(0.10) } else { egui::Color32::TRANSPARENT })
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(4, 2));
                        let inner = frame.show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                if let Some(v) = &version_name {
                                    util::badge(ui, v, WARN);
                                }
                                let text = RichText::new(clean_label(&e.label)).size(12.5);
                                let text = if is_current { text.strong().color(ACCENT) } else { text };
                                ui.selectable_label(is_selected, text)
                            })
                            .inner
                        });
                        let resp = inner.inner;
                        let who_when = match version {
                            Some(v) => format!("{} - {}", v.created_by, util::relative_time(v.created_at_ms)),
                            None => format!("{} - {}", e.author_email, e.timestamp_str),
                        };
                        ui.label(RichText::new(who_when).size(10.5).color(MUTED));
                        if let Some(v) = version
                            && !v.description.is_empty()
                        {
                            ui.label(RichText::new(&v.description).size(11.0).italics());
                        }
                        if resp.clicked() {
                            row_act = Some(if is_selected {
                                RowAct::Checkout(e.id, version_name.clone())
                            } else {
                                RowAct::Select(e.id)
                            });
                        }
                        if resp.double_clicked() {
                            row_act = Some(RowAct::Checkout(e.id, version_name.clone()));
                        }
                        let resp = resp.on_hover_text("Click to select, click again (or double-click) to view read-only");
                        resp.context_menu(|ui| {
                            if ui.button("Open read-only").clicked() {
                                row_act = Some(RowAct::Checkout(e.id, version_name.clone()));
                                ui.close_menu();
                            }
                            if ui.add_enabled(can_edit && doc_open, egui::Button::new("Create version here...")).clicked() {
                                row_act = Some(RowAct::Prompt(NamePromptKind::CreateVersionAt { entry_id: Some(e.id) }, String::new()));
                                ui.close_menu();
                            }
                            if ui.add_enabled(can_edit, egui::Button::new("Branch from here...")).clicked() {
                                row_act = Some(RowAct::Prompt(NamePromptKind::BranchFrom { entry_id: Some(e.id) }, format!("{branch}-{}", e.id)));
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui.add_enabled(can_edit, egui::Button::new("Restore this state...")).clicked() {
                                row_act = Some(RowAct::Restore(e.id, clean_label(&e.label).to_string()));
                                ui.close_menu();
                            }
                        });
                    });
                    ui.add_space(2.0);
                }
                if use_cloud && cloud.history.has_more {
                    ui.vertical_centered(|ui| {
                        if ui.add_enabled(!cloud.history.loading, egui::Button::new("Load older history")).clicked()
                            && let Some(b) = cloud.history.entries.last().map(|e| e.id)
                        {
                            row_act = Some(RowAct::LoadMore(b));
                        }
                    });
                }
            });

            match row_act {
                Some(RowAct::Select(id)) => cloud.version_ui.selected_entry = Some(id),
                Some(RowAct::Checkout(id, version)) => {
                    cloud.version_ui.selected_entry = Some(id);
                    match (version, cloud.open_doc_id().map(str::to_string)) {
                        (Some(v), Some(doc_id)) => cloud.open_document(rpc, &doc_id, OpenTarget::Version(v)),
                        _ => {
                            rpc.send(ClientRequest::CheckoutHistoryEntry { entry_id: id });
                            checkout = Some(id);
                        }
                    }
                }
                Some(RowAct::Prompt(kind, name)) => {
                    cloud.dialog = Some(CloudDialog::NamePrompt { kind, name, description: String::new() });
                }
                Some(RowAct::Restore(entry_id, label)) => cloud.dialog = Some(CloudDialog::ConfirmRestore { entry_id, label }),
                Some(RowAct::LoadMore(before)) => cloud.request_history(rpc, &branch, Some(before)),
                None => {}
            }
        });
    if !open {
        cloud.version_panel_open = false;
    }
    checkout
}

pub fn draw_merge_dialog(ctx: &egui::Context, cloud: &mut CloudState, snapshot: &DocumentSnapshot, rpc: &RpcClientHandle) {
    let Some(mut dlg) = cloud.merge.take() else { return };
    let mut keep = true;
    let mut do_merge = false;
    let mut request_preview = false;
    let branches: Vec<String> = if snapshot.branches.is_empty() {
        vec![snapshot.active_branch.clone()]
    } else {
        snapshot.branches.iter().map(|b| b.name.clone()).collect()
    };

    let modal = egui::Modal::new(egui::Id::new("merge_dialog")).show(ctx, |ui| {
        ui.set_width(560.0);
        ui.label(RichText::new("Merge branches").size(17.0).strong());
        ui.add_space(4.0);
        egui::Grid::new("merge_pick").num_columns(2).spacing(vec2(10.0, 6.0)).show(ui, |ui| {
            ui.label("Bring changes from");
            let before = dlg.source.clone();
            egui::ComboBox::from_id_salt("merge_source").selected_text(if dlg.source.is_empty() { "Choose branch" } else { &dlg.source }).width(220.0).show_ui(ui, |ui| {
                for b in branches.iter().filter(|b| **b != dlg.target) {
                    ui.selectable_value(&mut dlg.source, b.clone(), b);
                }
            });
            if before != dlg.source {
                request_preview = true;
            }
            ui.end_row();
            ui.label("Into");
            let before = dlg.target.clone();
            egui::ComboBox::from_id_salt("merge_target").selected_text(&dlg.target).width(220.0).show_ui(ui, |ui| {
                for b in &branches {
                    ui.selectable_value(&mut dlg.target, b.clone(), b);
                }
            });
            if before != dlg.target {
                request_preview = true;
            }
            ui.end_row();
        });
        ui.separator();

        let preview = cloud
            .merge_preview
            .as_ref()
            .filter(|p| p.source_branch == dlg.source && p.target_branch == dlg.target);
        if dlg.source.is_empty() || dlg.source == dlg.target {
            ui.label(RichText::new("Choose two different branches to preview the merge.").color(MUTED));
        } else if dlg.awaiting || preview.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Computing merge preview...");
            });
        } else if let Some(p) = preview {
            if p.up_to_date {
                ui.label(RichText::new(format!("\"{}\" is already up to date with \"{}\".", p.target_branch, p.source_branch)).color(SUCCESS));
            } else {
                if p.fast_forward {
                    ui.label(RichText::new(format!("Fast-forward: \"{}\" will simply move to \"{}\".", p.target_branch, p.source_branch)).color(SUCCESS));
                }
                ui.label(RichText::new(format!("Incoming changes ({})", p.incoming.len())).strong());
                ScrollArea::vertical().id_salt("merge_incoming").max_height(150.0).show(ui, |ui| {
                    if p.incoming.is_empty() {
                        ui.label(RichText::new("No clean incoming changes.").color(MUTED));
                    }
                    for (i, c) in p.incoming.iter().enumerate() {
                        ui.push_id(i, |ui| {
                            ui.horizontal(|ui| {
                                let color = match c.kind {
                                    ChangeKind::Added => SUCCESS,
                                    ChangeKind::Modified => ACCENT,
                                    ChangeKind::Removed => DANGER,
                                };
                                ui.label(RichText::new(change_kind_label(c.kind)).color(color).size(11.5));
                                ui.label(&c.label);
                            });
                        });
                    }
                });
                if !p.conflicts.is_empty() {
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("Conflicts ({}) - choose which side to keep", p.conflicts.len())).strong().color(WARN));
                    ScrollArea::vertical().id_salt("merge_conflicts").max_height(200.0).show(ui, |ui| {
                        egui::Grid::new("merge_conflict_grid").striped(true).num_columns(4).spacing(vec2(10.0, 4.0)).show(ui, |ui| {
                            ui.label(RichText::new("Item").strong());
                            ui.label(RichText::new(format!("In {}", p.target_branch)).strong());
                            ui.label(RichText::new(format!("In {}", p.source_branch)).strong());
                            ui.label(RichText::new("Keep").strong());
                            ui.end_row();
                            for (i, c) in p.conflicts.iter().enumerate() {
                                ui.label(&c.label);
                                ui.label(change_kind_label(c.target_change));
                                ui.label(change_kind_label(c.source_change));
                                let side = dlg.resolutions.entry(c.key.clone()).or_insert(c.default_side);
                                ui.push_id(i, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.radio_value(side, MergeSide::Target, "Target");
                                        ui.radio_value(side, MergeSide::Source, "Source");
                                    });
                                });
                                ui.end_row();
                            }
                        });
                    });
                }
            }
        }

        ui.add_space(8.0);
        let ready = preview.is_some_and(|p| !p.up_to_date) && !dlg.awaiting;
        ui.horizontal(|ui| {
            if ui.add_enabled(ready, egui::Button::new(RichText::new("Merge").strong())).clicked() {
                do_merge = true;
            }
            if ui.button("Cancel").clicked() {
                keep = false;
            }
        });
    });
    if do_merge {
        cloud.send(
            rpc,
            CloudRequest::Merge {
                source_branch: dlg.source.clone(),
                target_branch: dlg.target.clone(),
                resolutions: dlg.resolutions.iter().map(|(k, v)| (k.clone(), *v)).collect(),
            },
        );
        keep = false;
    }
    if modal.should_close() {
        keep = false;
    }
    if request_preview && !dlg.source.is_empty() && dlg.source != dlg.target {
        dlg.awaiting = true;
        dlg.resolutions.clear();
        cloud.send(rpc, CloudRequest::PreviewMerge { source_branch: dlg.source.clone(), target_branch: dlg.target.clone() });
    }
    if keep {
        cloud.merge = Some(dlg);
    }
}

/// Top-bar sync status pill.
pub fn draw_sync_pill(ui: &mut egui::Ui, cloud: &mut CloudState, snapshot: &DocumentSnapshot, rpc: &RpcClientHandle) {
    let Some(doc) = cloud.open_doc.as_ref() else {
        return;
    };
    let state = cloud.sync_state.clone().or_else(|| snapshot.sync_state.clone()).unwrap_or_else(|| doc.sync.clone());
    let remote = cloud.sync_remote.clone().or_else(|| cloud.remote(&doc.remote_id).cloned());
    let is_local = doc.remote_id == LOCAL_REMOTE_ID || state == DocSyncState::LocalOnly;
    let remote_state = remote.as_ref().map(|r| r.state.clone());
    let online = is_local || remote_state == Some(RemoteConnState::SignedIn);
    let connecting = remote_state == Some(RemoteConnState::Connecting);

    let (text, color) = match &state {
        _ if is_local => ("Local".to_string(), MUTED),
        DocSyncState::Conflict { .. } => ("Conflict".to_string(), DANGER),
        DocSyncState::Error { .. } => ("Sync error".to_string(), DANGER),
        DocSyncState::PendingUpload { commits } if !online => (format!("Offline - {commits} pending"), WARN),
        _ if !online && connecting => ("Syncing...".to_string(), WARN),
        _ if !online => ("Offline".to_string(), MUTED),
        DocSyncState::PendingUpload { commits } => (format!("{commits} pending"), WARN),
        DocSyncState::UpdateAvailable => ("Syncing...".to_string(), ACCENT),
        DocSyncState::NotCached => ("Syncing...".to_string(), ACCENT),
        DocSyncState::Synced | DocSyncState::LocalOnly => ("Synced".to_string(), SUCCESS),
    };

    if let DocSyncState::Conflict { branch } = &state {
        let resp = ui
            .add(egui::Button::new(RichText::new(&text).strong().color(egui::Color32::WHITE)).fill(DANGER))
            .on_hover_text(format!(
                "Offline edits could not be merged automatically. They were kept on branch \"{branch}\". Click to review and merge."
            ));
        if resp.clicked() {
            let target = snapshot.active_branch.clone();
            cloud.version_panel_open = true;
            cloud.open_merge_dialog(rpc, branch.clone(), target);
        }
        return;
    }

    let hub = cloud.remote_name(&doc.remote_id);
    let doc_remote = doc.remote_id.clone();
    ui.menu_button(RichText::new(text).color(color).strong(), |ui| {
        ui.set_min_width(240.0);
        if is_local {
            ui.label("Stored only on this computer.");
            ui.label(RichText::new("Move the document to a server to share and sync it.").color(MUTED));
            return;
        }
        ui.label(RichText::new(format!("Server: {hub}")).strong());
        if let Some(r) = &remote {
            let (s, c) = util::remote_state_label(&r.state, &r.address);
            ui.label(RichText::new(s).color(c));
            if let Some(ms) = r.last_sync_ms {
                ui.label(RichText::new(format!("Last sync {}", util::relative_time(ms))).color(MUTED));
            }
        }
        if let DocSyncState::Error { message } = &state {
            ui.label(RichText::new(message).color(DANGER));
        }
        ui.separator();
        if ui.add_enabled(cloud.remote(&doc_remote).is_some(), egui::Button::new("Sync now")).clicked() {
            cloud.sync_now(rpc);
            ui.close_menu();
        }
    });
}

/// Collaborator avatars (from node presence). Click = follow their viewport.
pub fn draw_presence_chips(ui: &mut egui::Ui, cloud: &mut CloudState) {
    if cloud.presence.is_empty() {
        return;
    }
    let mut toggle: Option<String> = None;
    for p in cloud.presence.iter().take(8) {
        let following = cloud.following.as_deref() == Some(p.session_id.as_str());
        let resp = ui.push_id(&p.session_id, |ui| {
            util::avatar(ui, &util::initials(&p.display_name, &p.user_email), util::avatar_color(&p.user_email), 22.0, following)
        });
        let hover = format!(
            "{} <{}>\n{} on branch {}\n{}",
            p.display_name,
            p.user_email,
            p.tab_name,
            p.branch,
            if following { "Click to stop following" } else { "Click to follow their view" }
        );
        if resp.inner.on_hover_text(hover).clicked() {
            toggle = Some(p.session_id.clone());
        }
    }
    if cloud.presence.len() > 8 {
        ui.label(RichText::new(format!("+{}", cloud.presence.len() - 8)).color(MUTED));
    }
    if let Some(sid) = toggle {
        if cloud.following.as_deref() == Some(sid.as_str()) {
            cloud.following = None;
        } else {
            if let Some(p) = cloud.presence.iter().find(|p| p.session_id == sid) {
                cloud.effects.push(CloudEffect::FollowCamera(Box::new(p.clone())));
            }
            cloud.following = Some(sid);
        }
    }
}

/// Yellow banner across the top of the viewport when the workspace is read-only.
pub fn draw_read_only_banner(ctx: &egui::Context, cloud: &mut CloudState, snapshot: &DocumentSnapshot, rpc: &RpcClientHandle) {
    let perms = cloud.doc_permissions();
    let lacks_edit = cloud.open_doc.is_some() && !perms.can_edit();
    let viewing = match &cloud.open_target {
        Some(OpenTarget::Version(v)) => Some(format!("Viewing version {v} - read only")),
        Some(OpenTarget::Commit(c)) => Some(format!("Viewing past state {} - read only", util::short_hash(c))),
        _ if snapshot.read_only && !lacks_edit => {
            let label = snapshot
                .active_history_id
                .and_then(|id| snapshot.history_log.iter().find(|h| h.id == id))
                .map(|h| clean_label(&h.label).to_string());
            Some(match label {
                Some(l) => format!("Viewing history: \"{l}\" - read only"),
                None => "Viewing history - read only".to_string(),
            })
        }
        _ => None,
    };
    if viewing.is_none() && !lacks_edit {
        return;
    }
    egui::TopBottomPanel::top("read_only_banner")
        .frame(egui::Frame::new().fill(WARN).inner_margin(egui::Margin::symmetric(12, 5)))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                let dark = egui::Color32::from_rgb(40, 32, 0);
                match &viewing {
                    Some(text) => {
                        ui.label(RichText::new(text).strong().color(dark));
                        let back_branch = snapshot.active_branch.clone();
                        let btn = egui::Button::new(RichText::new(format!("Back to {back_branch}")).color(dark).strong())
                            .fill(egui::Color32::from_rgba_unmultiplied(255, 255, 255, 90));
                        if ui.add(btn).clicked() {
                            match cloud.open_doc_id().map(str::to_string) {
                                Some(doc_id) => cloud.open_document(rpc, &doc_id, OpenTarget::Branch(back_branch)),
                                None => rpc.send(ClientRequest::SwitchBranch { branch_name: back_branch }),
                            }
                        }
                    }
                    None => {
                        ui.label(RichText::new("View only - you do not have permission to edit this document").strong().color(dark));
                        if perms.contains(Permissions::COPY)
                            && let Some(doc) = cloud.open_doc.clone()
                        {
                            let btn = egui::Button::new(RichText::new("Make a copy").color(dark).strong())
                                .fill(egui::Color32::from_rgba_unmultiplied(255, 255, 255, 90));
                            if ui.add(btn).clicked() {
                                let name = format!("Copy of {}", doc.name);
                                cloud.dialog = Some(CloudDialog::Copy { doc, name, location: DocLocation::Local });
                            }
                        }
                    }
                }
            });
        });
}
