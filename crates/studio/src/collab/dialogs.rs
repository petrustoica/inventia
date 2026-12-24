#![forbid(unsafe_code)]

//! Small modal dialogs of the collaboration UI (new document, rename, copy, move, confirms,
//! open version, name prompts) and the workspace "Servers & teams" window.

use egui::{RichText, vec2};
use inventia_protocol::cloud::{CloudRequest, DocumentPatch, OpenTarget};
use inventia_protocol::{ClientRequest, DocumentSnapshot};

use super::state::{CloudDialog, CloudState, DocLocation, NamePromptKind};
use super::util::{self, DANGER, MUTED};
use crate::rpc_client::RpcClientHandle;
use crate::widgets::WindowPlacement as _;

fn location_combo(ui: &mut egui::Ui, id: &str, cloud: &CloudState, location: &mut DocLocation, include_local: bool) {
    let options: Vec<(DocLocation, String)> =
        cloud.create_locations().into_iter().filter(|(l, _)| include_local || *l != DocLocation::Local).collect();
    let current = options.iter().find(|(l, _)| l == location).map(|(_, s)| s.clone()).unwrap_or_else(|| "Choose...".into());
    egui::ComboBox::from_id_salt(id).selected_text(current).width(280.0).show_ui(ui, |ui| {
        for (l, label) in options {
            ui.selectable_value(location, l, label);
        }
    });
}

fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(17.0).strong());
    ui.add_space(6.0);
}

pub fn draw_new_doc_dialog(ctx: &egui::Context, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = cloud.new_doc.take() else { return };
    let mut keep = true;
    let mut submit = false;
    let modal = egui::Modal::new(egui::Id::new("new_doc_dialog")).show(ctx, |ui| {
        ui.set_width(420.0);
        title(ui, "New document");
        egui::Grid::new("new_doc_grid").num_columns(2).spacing(vec2(10.0, 8.0)).show(ui, |ui| {
            ui.label("Name");
            let field = egui::Id::new("new_doc_name");
            crate::widgets::select_on_focus(ui, field, &dlg.name);
            let resp = ui.add(egui::TextEdit::singleline(&mut dlg.name).id(field).desired_width(280.0));
            if dlg.focus_once {
                resp.request_focus();
                dlg.focus_once = false;
            }
            if resp.lost_focus() && util::enter_pressed(ui) {
                submit = true;
            }
            ui.end_row();
            ui.label("Location");
            location_combo(ui, "new_doc_location", cloud, &mut dlg.location, true);
            ui.end_row();
        });
        if cloud.in_browser {
            ui.label(RichText::new("Saved on the server as you work.").size(11.5).color(MUTED));
        } else if dlg.location == DocLocation::Local {
            ui.label(RichText::new("Stored on this computer. You can move it to a server later to share it.").size(11.5).color(MUTED));
        } else {
            ui.label(RichText::new("Created on this computer first and uploaded when the server is reachable.").size(11.5).color(MUTED));
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.add_enabled(!dlg.name.trim().is_empty(), egui::Button::new(RichText::new("Create").strong())).clicked() {
                submit = true;
            }
            if ui.button("Cancel").clicked() {
                keep = false;
            }
        });
    });
    if modal.should_close() {
        keep = false;
    }
    if submit && !dlg.name.trim().is_empty() {
        let post = dlg.post_open.take();
        cloud.create_and_open(rpc, dlg.name.trim().to_string(), &dlg.location, post);
        keep = false;
    }
    if keep {
        cloud.new_doc = Some(dlg);
    }
}

/// Outcome of the generic dialog body.
enum Outcome {
    Keep,
    Close,
}

pub fn draw_cloud_dialog(ctx: &egui::Context, cloud: &mut CloudState, snapshot: &DocumentSnapshot, rpc: &RpcClientHandle) {
    let Some(mut dlg) = cloud.dialog.take() else { return };
    let mut outcome = Outcome::Keep;

    let modal = egui::Modal::new(egui::Id::new("cloud_dialog")).show(ctx, |ui| {
        ui.set_width(420.0);
        let enter = util::enter_pressed(ui);
        match &mut dlg {
            CloudDialog::Rename { doc, name } => {
                title(ui, "Rename document");
                let resp = ui.add(egui::TextEdit::singleline(name).desired_width(380.0));
                if !resp.has_focus() && name == &doc.name {
                    resp.request_focus();
                }
                let ok = !name.trim().is_empty() && name.trim() != doc.name;
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(ok, egui::Button::new("Rename")).clicked() || (ok && enter) {
                        let patch = DocumentPatch { name: Some(name.trim().to_string()), ..Default::default() };
                        cloud.update_document(rpc, &doc.doc_id, patch);
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::Copy { doc, name, location } => {
                title(ui, &format!("Copy \"{}\"", doc.name));
                egui::Grid::new("copy_grid").num_columns(2).spacing(vec2(10.0, 8.0)).show(ui, |ui| {
                    ui.label("New name");
                    ui.add(egui::TextEdit::singleline(name).desired_width(280.0));
                    ui.end_row();
                    ui.label("Location");
                    location_combo(ui, "copy_location", cloud, location, true);
                    ui.end_row();
                });
                let ok = !name.trim().is_empty();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(ok, egui::Button::new("Copy")).clicked() || (ok && enter) {
                        let req = CloudRequest::CopyDocument {
                            doc_id: doc.doc_id.clone(),
                            new_name: name.trim().to_string(),
                            remote_id: location.remote_id(),
                            owner: location.owner(cloud),
                        };
                        let refresh = cloud.home_refresh_req();
                        cloud.send_then(rpc, req, refresh);
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::MoveToServer { doc, location } => {
                title(ui, &format!("Move \"{}\" to a server", doc.name));
                ui.label(RichText::new("The document keeps its full history and is shared according to the server's rules.").color(MUTED));
                ui.add_space(6.0);
                let mut loc = location.clone().unwrap_or(DocLocation::Local);
                location_combo(ui, "move_location", cloud, &mut loc, false);
                if loc != DocLocation::Local {
                    *location = Some(loc);
                }
                let owner = location.as_ref().and_then(|l| l.owner(cloud));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(owner.is_some(), egui::Button::new("Move")).clicked() || (owner.is_some() && enter) {
                        if let (Some(l), Some(owner)) = (location.as_ref(), owner) {
                            let req = CloudRequest::MoveDocumentToRemote { doc_id: doc.doc_id.clone(), remote_id: l.remote_id(), owner };
                            let refresh = cloud.home_refresh_req();
                            cloud.send_then(rpc, req, refresh);
                        }
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::ConfirmPurge { doc } => {
                title(ui, "Delete forever?");
                ui.label(format!("\"{}\" and its entire history will be deleted permanently. This cannot be undone.", doc.name));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new("Delete forever").color(egui::Color32::WHITE)).fill(DANGER)).clicked() {
                        let refresh = cloud.home_refresh_req();
                        cloud.send_then(rpc, CloudRequest::PurgeDocument { doc_id: doc.doc_id.clone() }, refresh);
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::OpenVersion { doc } => {
                title(ui, &format!("Open \"{}\"", doc.name));
                let outline = cloud.outline.as_ref().filter(|o| o.info.doc_id == doc.doc_id);
                match outline {
                    None if cloud.outline_loading => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Loading branches and versions...");
                        });
                    }
                    None => {
                        ui.label(RichText::new("Could not load the document's versions.").color(MUTED));
                    }
                    Some(o) => {
                        let mut target: Option<OpenTarget> = None;
                        ui.label(RichText::new("Branches (editable)").strong());
                        for (b, _) in &o.branches {
                            if ui.push_id(("b", b), |ui| ui.selectable_label(false, b)).inner.clicked() {
                                target = Some(OpenTarget::Branch(b.clone()));
                            }
                        }
                        ui.add_space(6.0);
                        ui.label(RichText::new("Versions (read only)").strong());
                        if o.versions.is_empty() {
                            ui.label(RichText::new("No versions have been created yet.").color(MUTED));
                        }
                        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                            let mut versions: Vec<_> = o.versions.iter().collect();
                            versions.sort_by_key(|v| std::cmp::Reverse(v.created_at_ms));
                            for v in versions {
                                let label = format!("{}  -  {} by {}", v.name, util::relative_time(v.created_at_ms), v.created_by);
                                if ui.push_id(("v", &v.name), |ui| ui.selectable_label(false, label)).inner.on_hover_text(&v.description).clicked() {
                                    target = Some(OpenTarget::Version(v.name.clone()));
                                }
                            }
                        });
                        if let Some(t) = target {
                            let id = doc.doc_id.clone();
                            cloud.open_document(rpc, &id, t);
                            outcome = Outcome::Close;
                        }
                    }
                }
                ui.add_space(8.0);
                if ui.button("Cancel").clicked() {
                    outcome = Outcome::Close;
                }
            }
            CloudDialog::ConfirmRemoveRemote { remote_id, name } => {
                title(ui, &format!("Remove server \"{name}\"?"));
                ui.label("You will be signed out. Documents cached from this server stay on this computer until you remove them.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new("Remove").color(egui::Color32::WHITE)).fill(DANGER)).clicked() {
                        cloud.send_then(rpc, CloudRequest::RemoveRemote { remote_id: remote_id.clone() }, vec![CloudRequest::ListRemotes]);
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::ConfirmDeleteTeam { remote_id, team_id, name } => {
                title(ui, &format!("Delete team \"{name}\"?"));
                ui.label("Members lose access granted through this team. Team documents must be moved or deleted first if the server requires it. This cannot be undone.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new("Delete team").color(egui::Color32::WHITE)).fill(DANGER)).clicked() {
                        cloud.send_then(
                            rpc,
                            CloudRequest::DeleteTeam { remote_id: remote_id.clone(), team_id: team_id.clone() },
                            vec![CloudRequest::ListTeams { remote_id: remote_id.clone() }],
                        );
                        cloud.accounts.selected_team = None;
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::ConfirmDeleteBranch { branch } => {
                title(ui, &format!("Delete branch \"{branch}\"?"));
                ui.label("Changes that exist only on this branch are lost unless they were merged or versioned.");
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add(egui::Button::new(RichText::new("Delete branch").color(egui::Color32::WHITE)).fill(DANGER)).clicked() {
                        let fallback = cloud.open_doc.as_ref().map(|d| d.default_branch.clone()).unwrap_or_else(|| "main".into());
                        if snapshot.active_branch == *branch {
                            rpc.send(ClientRequest::SwitchBranch { branch_name: fallback });
                        }
                        cloud.send(rpc, CloudRequest::DeleteBranch { branch_name: branch.clone() });
                        rpc.send(ClientRequest::GetSnapshot);
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::ConfirmRestore { entry_id, label } => {
                title(ui, "Restore this state?");
                ui.label(format!(
                    "The branch \"{}\" will be reset to \"{label}\". This is recorded as a new change, so the current state stays in the history.",
                    snapshot.active_branch
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Restore").strong()).clicked() || enter {
                        rpc.send(ClientRequest::RestoreHistoryEntry { entry_id: *entry_id });
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
            CloudDialog::NamePrompt { kind, name, description } => {
                let (heading, button) = match kind {
                    NamePromptKind::CreateVersionAt { .. } => ("Create version", "Create version"),
                    NamePromptKind::BranchFrom { .. } => ("Create branch", "Create branch"),
                };
                title(ui, heading);
                egui::Grid::new("name_prompt_grid").num_columns(2).spacing(vec2(10.0, 8.0)).show(ui, |ui| {
                    ui.label("Name");
                    ui.add(egui::TextEdit::singleline(name).desired_width(280.0));
                    ui.end_row();
                    if matches!(kind, NamePromptKind::CreateVersionAt { .. }) {
                        ui.label("Description");
                        ui.add(egui::TextEdit::singleline(description).desired_width(280.0));
                        ui.end_row();
                    }
                });
                let ok = !name.trim().is_empty();
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(ok, egui::Button::new(button)).clicked() || (ok && enter) {
                        match kind {
                            NamePromptKind::CreateVersionAt { entry_id } => {
                                cloud.send_then(
                                    rpc,
                                    CloudRequest::CreateVersionAt {
                                        name: name.trim().to_string(),
                                        description: description.trim().to_string(),
                                        entry_id: *entry_id,
                                    },
                                    vec![CloudRequest::ListVersions],
                                );
                            }
                            NamePromptKind::BranchFrom { entry_id } => {
                                rpc.send(ClientRequest::CreateBranch { branch_name: name.trim().to_string(), from_entry_id: *entry_id });
                            }
                        }
                        outcome = Outcome::Close;
                    }
                    if ui.button("Cancel").clicked() {
                        outcome = Outcome::Close;
                    }
                });
            }
        }
    });
    if modal.should_close() {
        outcome = Outcome::Close;
    }
    // A dialog action may have opened another dialog (e.g. share -> move); keep that one.
    if matches!(outcome, Outcome::Keep) && cloud.dialog.is_none() {
        cloud.dialog = Some(dlg);
    }
}

/// Workspace window hosting the Servers & accounts and Teams pages.
pub fn draw_accounts_window(ctx: &egui::Context, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    if !cloud.accounts_window_open {
        return;
    }
    let mut open = true;
    egui::Window::new("Servers & teams")
        .id(egui::Id::new("accounts_window"))
        .open(&mut open)
        .default_size(vec2(760.0, 560.0))
        .default_pos(egui::pos2(ctx.screen_rect().center().x - 380.0, 70.0))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(false)
        .show_dialog(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.selectable_label(!cloud.accounts_window_teams, "Servers & accounts").clicked() {
                    cloud.accounts_window_teams = false;
                }
                if ui.selectable_label(cloud.accounts_window_teams, "Teams").clicked() {
                    cloud.accounts_window_teams = true;
                    if cloud.accounts.teams_remote.is_none() {
                        cloud.accounts.teams_remote = cloud.first_account_remote();
                    }
                }
            });
            ui.separator();
            if cloud.accounts_window_teams {
                super::accounts::draw_teams_page(ui, cloud, rpc);
            } else {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    super::accounts::draw_servers_page(ui, cloud, rpc);
                });
            }
        });
    if !open {
        cloud.accounts_window_open = false;
    }
}
