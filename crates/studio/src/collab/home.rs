#![forbid(unsafe_code)]

//! Home screen / document manager (replaces the old fake cloud list of the launcher).

use egui::{Align, Color32, Layout, RichText, ScrollArea, Sense, vec2};
use inventia_protocol::ClientRequest;
use inventia_protocol::cloud::{
    CloudRequest, DocScope, DocSyncState, DocumentInfo, DocumentPatch, OpenTarget, Permissions, LOCAL_REMOTE_ID,
};

use super::state::{CloudDialog, CloudState, DocLocation, DocView, HomeNav, NewDocDialog, ToastKind};
use super::util::{self, MUTED, WARN};
use crate::rpc_client::RpcClientHandle;

pub enum HomeAction {
    None,
    /// Leave the home screen and show the already-open document.
    ReturnToDocument,
}

enum DocAction {
    Select(String),
    Open(DocumentInfo),
    OpenVersion(DocumentInfo),
    Rename(DocumentInfo),
    Share(DocumentInfo),
    Copy(DocumentInfo),
    Move(DocumentInfo),
    ToggleOffline(DocumentInfo),
    Trash(DocumentInfo),
    Restore(DocumentInfo),
    Purge(DocumentInfo),
}

fn scope_title(scope: &DocScope, cloud: &CloudState) -> String {
    match scope {
        DocScope::Recent => "Recent".into(),
        DocScope::Mine => "My documents".into(),
        DocScope::SharedWithMe => "Shared with me".into(),
        DocScope::Team(id) => cloud
            .all_teams()
            .into_iter()
            .find(|(_, t)| &t.team_id == id)
            .map(|(_, t)| format!("Team {}", t.name))
            .unwrap_or_else(|| "Team".into()),
        DocScope::Public => "Public".into(),
        DocScope::Libraries => "Libraries".into(),
        DocScope::Trash => "Trash".into(),
        DocScope::All => "All documents".into(),
    }
}

fn empty_guidance(scope: &DocScope) -> (&'static str, &'static str) {
    match scope {
        DocScope::Recent => ("No recent documents", "Create a new document to get started."),
        DocScope::Mine => ("You have no documents yet", "Use \"New document\" to create one on this computer or on a server."),
        DocScope::SharedWithMe => ("Nothing shared with you", "Documents other people share with you on a server appear here."),
        DocScope::Team(_) => ("No team documents", "Create a document and choose this team as its location."),
        DocScope::Public => ("No public documents", "Documents made public on a server you are signed in to appear here."),
        DocScope::Libraries => ("No libraries", "Mark a document as a library in its Share dialog to reuse its parts."),
        DocScope::Trash => ("Trash is empty", "Documents moved to the trash can be restored from here."),
        DocScope::All => ("No documents", "Create a new document to get started."),
    }
}

fn nav_item(ui: &mut egui::Ui, selected: bool, text: impl Into<String>) -> bool {
    ui.with_layout(Layout::top_down_justified(Align::LEFT), |ui| {
        ui.selectable_label(selected, RichText::new(text.into()).size(13.5)).clicked()
    })
    .inner
}

fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(text).size(10.5).strong().color(MUTED));
    ui.add_space(2.0);
}

pub fn draw_home(
    ctx: &egui::Context,
    cloud: &mut CloudState,
    rpc: &RpcClientHandle,
    settings_open: &mut bool,
) -> HomeAction {
    let mut action = HomeAction::None;

    if cloud.home.needs_refresh && matches!(cloud.home.nav, HomeNav::Docs(_)) {
        cloud.request_home_docs(rpc);
    }

    // ---------------------------------------------------------------- left navigation
    egui::SidePanel::left("home_nav").exact_width(232.0).resizable(false).show(ctx, |ui| {
        ui.add_space(14.0);
        draw_title(ui);
        ui.add_space(12.0);
        ui.with_layout(Layout::top_down_justified(Align::Center), |ui| {
            let btn = egui::Button::new(RichText::new("New document").strong().color(Color32::WHITE))
                .fill(util::ACCENT)
                .min_size(vec2(0.0, 32.0));
            if ui.add(btn).clicked() {
                cloud.new_doc = Some(NewDocDialog {
                    name: "Untitled document".into(),
                    location: cloud.default_location(),
                    post_open: None,
                    focus_once: true,
                });
            }
        });

        ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            let mut new_nav: Option<(HomeNav, Option<String>)> = None;
            section_label(ui, "DOCUMENTS");
            for (scope, label) in [
                (DocScope::Recent, "Recent"),
                (DocScope::Mine, "My documents"),
                (DocScope::SharedWithMe, "Shared with me"),
            ] {
                let sel = cloud.home.nav == HomeNav::Docs(scope.clone());
                if nav_item(ui, sel, label) {
                    new_nav = Some((HomeNav::Docs(scope), None));
                }
            }
            let teams = cloud.all_teams();
            if !teams.is_empty() {
                section_label(ui, "TEAMS");
                let multi_hub = cloud.cached_accounts().count() > 1;
                for (rid, t) in teams {
                    let sel = cloud.home.nav == HomeNav::Docs(DocScope::Team(t.team_id.clone()));
                    let label = if multi_hub { format!("{} ({})", t.name, cloud.remote_name(rid)) } else { t.name.clone() };
                    let clicked = ui.push_id((rid, &t.team_id), |ui| nav_item(ui, sel, label)).inner;
                    if clicked {
                        new_nav = Some((HomeNav::Docs(DocScope::Team(t.team_id.clone())), Some(rid.to_string())));
                    }
                }
            }
            section_label(ui, "BROWSE");
            for (scope, label) in [
                (DocScope::Public, "Public"),
                (DocScope::Libraries, "Libraries"),
                (DocScope::Trash, "Trash"),
            ] {
                let sel = cloud.home.nav == HomeNav::Docs(scope.clone());
                if nav_item(ui, sel, label) {
                    new_nav = Some((HomeNav::Docs(scope), None));
                }
            }
            section_label(ui, "COLLABORATION");
            if nav_item(ui, cloud.home.nav == HomeNav::Servers, "Servers & accounts") {
                new_nav = Some((HomeNav::Servers, None));
            }
            if nav_item(ui, cloud.home.nav == HomeNav::Teams, "Teams") {
                new_nav = Some((HomeNav::Teams, None));
            }

            // A STEP import reads a file path: only where the node runs on this computer.
            if !cloud.in_browser {
                section_label(ui, "IMPORT");
            }
            if !cloud.in_browser
                && nav_item(ui, false, "Open STEP file...")
                && let Some(path) = crate::launcher::pick_open_step_dialog()
            {
                let name = std::path::Path::new(&path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Imported STEP")
                    .to_string();
                cloud.create_and_open(rpc, name, &DocLocation::Local, Some(ClientRequest::ImportStep { path }));
            }
            ui.add_space(10.0);
            ui.separator();
            if nav_item(ui, false, "Settings") {
                *settings_open = true;
            }

            if let Some((nav, team_remote)) = new_nav {
                if matches!(nav, HomeNav::Teams) && cloud.accounts.teams_remote.is_none() {
                    cloud.accounts.teams_remote = cloud.first_account_remote();
                }
                cloud.home.nav = nav;
                cloud.home.team_remote = team_remote;
                cloud.home.selected_doc = None;
                cloud.home.needs_refresh = true;
                if matches!(cloud.home.nav, HomeNav::Servers | HomeNav::Teams) {
                    cloud.request_remotes(rpc);
                }
            }
        });
    });

    // ---------------------------------------------------------------- main area
    egui::CentralPanel::default().show(ctx, |ui| {
        if let Some(doc) = &cloud.open_doc {
            let name = doc.name.clone();
            ui.horizontal(|ui| {
                ui.label(RichText::new("Open document:").color(MUTED));
                ui.label(RichText::new(&name).strong());
                if ui.button(format!("Return to {name}")).clicked() {
                    action = HomeAction::ReturnToDocument;
                }
            });
            ui.add_space(4.0);
        }
        if cloud.opening.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Opening document...");
            });
        }

        match cloud.home.nav.clone() {
            HomeNav::Servers => {
                ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    super::accounts::draw_servers_page(ui, cloud, rpc);
                });
            }
            HomeNav::Teams => {
                super::accounts::draw_teams_page(ui, cloud, rpc);
            }
            HomeNav::Docs(scope) => {
                if let Some(a) = draw_docs_area(ui, cloud, rpc, &scope) {
                    action = a;
                }
            }
        }
    });

    action
}

/// The logo left of the "INVENTIA" / "Parametric CAD" block, as tall as the block and
/// vertically centred on it.
fn draw_title(ui: &mut egui::Ui) {
    let (title_font, sub_font) = (egui::FontId::proportional(24.0), egui::FontId::proportional(11.0));
    let block_h = ui.fonts(|f| f.row_height(&title_font) + f.row_height(&sub_font)) + ui.spacing().item_spacing.y;
    ui.horizontal(|ui| {
        if let Some(tex) = crate::logo::egui_texture(ui.ctx(), block_h) {
            // The logo is drawn in light grey: on a light theme it takes the text colour.
            let tint = if ui.visuals().dark_mode { Color32::WHITE } else { ui.visuals().strong_text_color() };
            ui.add(egui::Image::new((tex.id(), vec2(block_h, block_h))).tint(tint));
        }
        ui.vertical(|ui| {
            ui.label(RichText::new("INVENTIA").font(title_font).strong());
            ui.label(RichText::new("Parametric CAD").font(sub_font).color(MUTED));
        });
    });
}

fn draw_docs_area(
    ui: &mut egui::Ui,
    cloud: &mut CloudState,
    rpc: &RpcClientHandle,
    scope: &DocScope,
) -> Option<HomeAction> {
    // Header: title, search, server filter, view toggle.
    ui.horizontal(|ui| {
        ui.label(RichText::new(scope_title(scope, cloud)).size(20.0).strong());
        ui.add_space(12.0);
        let search = ui.add(
            egui::TextEdit::singleline(&mut cloud.home.search).hint_text("Search documents").desired_width(220.0),
        );
        if search.changed() {
            cloud.home.search_dirty_at = Some(web_time::Instant::now());
        }
        if search.lost_focus() && util::enter_pressed(ui) {
            cloud.request_home_docs(rpc);
        }
        if !matches!(scope, DocScope::Team(_)) && !cloud.in_browser {
            let current = match &cloud.home.remote_filter {
                None => "All locations".to_string(),
                Some(r) => cloud.remote_name(r),
            };
            let mut new_filter = cloud.home.remote_filter.clone();
            egui::ComboBox::from_id_salt("home_remote_filter").selected_text(current).show_ui(ui, |ui| {
                ui.selectable_value(&mut new_filter, None, "All locations");
                if !cloud.in_browser {
                    ui.selectable_value(&mut new_filter, Some(LOCAL_REMOTE_ID.to_string()), "This computer");
                }
                for r in &cloud.remotes {
                    let name = if r.name.is_empty() { r.address.clone() } else { r.name.clone() };
                    ui.selectable_value(&mut new_filter, Some(r.remote_id.clone()), name);
                }
            });
            if new_filter != cloud.home.remote_filter {
                cloud.home.remote_filter = new_filter;
                cloud.home.needs_refresh = true;
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button("Refresh").clicked() {
                cloud.request_home_docs(rpc);
                cloud.request_remotes(rpc);
            }
            if ui.selectable_label(cloud.home.view == DocView::List, "List").clicked() {
                cloud.home.view = DocView::List;
            }
            if ui.selectable_label(cloud.home.view == DocView::Grid, "Grid").clicked() {
                cloud.home.view = DocView::Grid;
            }
            if cloud.docs_loading {
                ui.spinner();
            }
        });
    });
    ui.add_space(6.0);

    // Offline banner.
    if cloud.any_remote_unreachable() {
        let names: Vec<String> = cloud
            .remotes
            .iter()
            .filter(|r| {
                cloud.offline_remotes.contains(&r.remote_id)
                    || (r.user.is_some()
                        && matches!(
                            r.state,
                            inventia_protocol::cloud::RemoteConnState::Unreachable { .. }
                                | inventia_protocol::cloud::RemoteConnState::Disconnected
                        ))
            })
            .map(|r| if r.name.is_empty() { r.address.clone() } else { r.name.clone() })
            .collect();
        egui::Frame::new()
            .fill(WARN.gamma_multiply(0.15))
            .stroke(egui::Stroke::new(1.0_f32, WARN))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(format!(
                        "Offline: {} unreachable. Showing cached documents; your changes sync when the connection returns.",
                        if names.is_empty() { "a server is".to_string() } else { format!("{} is", names.join(", ")) }
                    ))
                    .color(ui.visuals().text_color()),
                );
            });
        ui.add_space(6.0);
    }
    ui.separator();

    if cloud.docs.is_empty() {
        if cloud.docs_loading || !cloud.docs_loaded {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.label(RichText::new("Loading documents...").color(MUTED));
            });
        } else if !cloud.home.search.trim().is_empty() {
            util::empty_state(ui, "No matches", "No document matches your search. Try a different name or clear the search.");
        } else {
            let (t, g) = empty_guidance(scope);
            util::empty_state(ui, t, g);
            if matches!(scope, DocScope::Recent | DocScope::Mine | DocScope::All) {
                ui.vertical_centered(|ui| {
                    if ui.button("New document").clicked() {
                        cloud.new_doc = Some(NewDocDialog {
                            name: "Untitled document".into(),
                            location: cloud.default_location(),
                            post_open: None,
                            focus_once: true,
                        });
                    }
                });
            }
            if matches!(scope, DocScope::SharedWithMe | DocScope::Public | DocScope::Libraries)
                && cloud.account_remotes().next().is_none()
            {
                ui.vertical_centered(|ui| {
                    if ui.button("Add a server and sign in").clicked() {
                        cloud.home.nav = HomeNav::Servers;
                    }
                });
            }
        }
        return None;
    }

    let mut act: Option<DocAction> = None;
    let open_id = cloud.open_doc_id().map(str::to_string);
    ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match cloud.home.view {
        DocView::Grid => {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
                for doc in &cloud.docs {
                    let selected = cloud.home.selected_doc.as_deref() == Some(doc.doc_id.as_str());
                    // No `push_id` scope here: a child scope is placed without wrapping, which
                    // put every card on one row. `doc_card` salts its ids itself.
                    let resp = doc_card(ui, cloud, doc, selected, open_id.as_deref() == Some(&doc.doc_id));
                    handle_item_response(&resp, doc, cloud, &mut act);
                }
            });
        }
        DocView::List => {
            egui::Grid::new("home_doc_list").striped(true).num_columns(5).spacing(vec2(16.0, 6.0)).show(ui, |ui| {
                ui.label(RichText::new("Name").strong());
                ui.label(RichText::new("Owner").strong());
                ui.label(RichText::new("Modified").strong());
                ui.label(RichText::new("Location").strong());
                ui.label(RichText::new("Status").strong());
                ui.end_row();
                for doc in &cloud.docs {
                    let selected = cloud.home.selected_doc.as_deref() == Some(doc.doc_id.as_str());
                    ui.push_id(&doc.doc_id, |ui| {
                        let resp = ui.selectable_label(selected, RichText::new(&doc.name).strong());
                        handle_item_response(&resp, doc, cloud, &mut act);
                    });
                    ui.label(util::owner_label(&doc.owner));
                    ui.label(format!("{} by {}", util::relative_time(doc.modified_at_ms), doc.modified_by));
                    ui.label(cloud.remote_name(&doc.remote_id));
                    ui.horizontal(|ui| doc_badges(ui, cloud, doc));
                    ui.end_row();
                }
            });
        }
    });

    act.and_then(|a| apply_doc_action(a, cloud, rpc))
}

fn handle_item_response(resp: &egui::Response, doc: &DocumentInfo, cloud: &CloudState, act: &mut Option<DocAction>) {
    if resp.double_clicked() {
        *act = Some(DocAction::Open(doc.clone()));
    } else if resp.clicked() {
        *act = Some(DocAction::Select(doc.doc_id.clone()));
    }
    resp.context_menu(|ui| {
        if let Some(a) = doc_context_menu(ui, cloud, doc) {
            *act = Some(a);
            ui.close_menu();
        }
    });
}

fn doc_badges(ui: &mut egui::Ui, cloud: &CloudState, doc: &DocumentInfo) {
    let (text, color) = util::sync_badge(&doc.sync, &doc.remote_id, cloud.remote_online(&doc.remote_id));
    util::badge(ui, text, color).on_hover_text(match &doc.sync {
        DocSyncState::Error { message } => message.clone(),
        DocSyncState::Conflict { .. } => "Offline edits conflicted; they were kept on this branch. Open the document and merge it.".into(),
        DocSyncState::NotCached => "Not downloaded to this computer; needs a connection to open.".into(),
        _ => "Sync status".into(),
    });
    if doc.is_public {
        util::badge(ui, "Public", util::ACCENT);
    }
    if doc.is_library {
        util::badge(ui, "Library", util::SUCCESS);
    }
    if doc.available_offline && !cloud.in_browser {
        util::badge(ui, "Available offline", MUTED).on_hover_text("Kept available for offline use");
    }
    if !doc.my_permissions.can_edit() {
        util::badge(ui, util::permission_hint(doc.my_permissions), MUTED);
    }
}

/// Size of a Grid view document card (points).
pub const CARD_SIZE: egui::Vec2 = vec2(250.0, 118.0);

fn doc_card(
    ui: &mut egui::Ui,
    cloud: &CloudState,
    doc: &DocumentInfo,
    selected: bool,
    is_open: bool,
) -> egui::Response {
    // Fixed card rect with its own top-down layout: inheriting the wrapped horizontal layout
    // of the grid stretched every frame vertically.
    let (rect, _) = ui.allocate_exact_size(CARD_SIZE, Sense::hover());
    let visuals = ui.visuals().clone();
    let stroke = if selected {
        egui::Stroke::new(1.5_f32, util::ACCENT)
    } else {
        egui::Stroke::new(1.0_f32, visuals.widgets.noninteractive.bg_stroke.color)
    };
    ui.painter().rect(rect, 8.0, visuals.faint_bg_color.gamma_multiply(1.6), stroke, egui::StrokeKind::Inside);
    let mut content = ui.new_child(
        egui::UiBuilder::new().id_salt(&doc.doc_id).max_rect(rect.shrink(10.0)).layout(Layout::top_down(Align::LEFT)),
    );
    content.set_clip_rect(rect.intersect(ui.clip_rect()));
    {
        let ui = &mut content;
        ui.spacing_mut().item_spacing.y = 3.0;
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(RichText::new(&doc.name).strong().size(14.0)).truncate());
            if is_open {
                ui.label(RichText::new("open").size(10.5).color(util::ACCENT));
            }
        });
        ui.add(egui::Label::new(RichText::new(util::owner_label(&doc.owner)).size(11.5).color(MUTED)).truncate());
        let modified = if doc.modified_by.is_empty() {
            format!("Modified {}", util::relative_time(doc.modified_at_ms))
        } else {
            format!("Modified {} by {}", util::relative_time(doc.modified_at_ms), doc.modified_by)
        };
        ui.add(egui::Label::new(RichText::new(modified).size(11.5).color(MUTED)).truncate());
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "{}{}",
                    cloud.remote_name(&doc.remote_id),
                    doc.latest_version.as_ref().map(|v| format!("  |  {v}")).unwrap_or_default()
                ))
                .size(11.0)
                .color(MUTED),
            )
            .truncate(),
        );
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            doc_badges(ui, cloud, doc);
        });
    }
    let resp = ui.interact(rect, ui.id().with(("card", &doc.doc_id)), Sense::click());
    if resp.hovered() && !selected {
        ui.painter().rect_stroke(rect, 8.0, egui::Stroke::new(1.0_f32, util::ACCENT.gamma_multiply(0.6)), egui::StrokeKind::Inside);
    }
    resp.on_hover_text("Double-click to open, right-click for more")
}

fn doc_context_menu(ui: &mut egui::Ui, cloud: &CloudState, doc: &DocumentInfo) -> Option<DocAction> {
    let p = doc.my_permissions;
    let is_local = doc.remote_id == LOCAL_REMOTE_ID;
    let mut out = None;
    ui.set_min_width(180.0);
    if doc.trashed {
        if ui.add_enabled(p.contains(Permissions::MANAGE), egui::Button::new("Restore")).clicked() {
            out = Some(DocAction::Restore(doc.clone()));
        }
        if ui
            .add_enabled(p.contains(Permissions::MANAGE), egui::Button::new(RichText::new("Delete forever...").color(util::DANGER)))
            .clicked()
        {
            out = Some(DocAction::Purge(doc.clone()));
        }
        return out;
    }
    let openable = !(doc.sync == DocSyncState::NotCached && !cloud.remote_online(&doc.remote_id));
    if ui.add_enabled(openable, egui::Button::new(RichText::new("Open").strong())).clicked() {
        out = Some(DocAction::Open(doc.clone()));
    }
    if ui.add_enabled(openable, egui::Button::new("Open version...")).clicked() {
        out = Some(DocAction::OpenVersion(doc.clone()));
    }
    ui.separator();
    if ui.add_enabled(p.contains(Permissions::MANAGE), egui::Button::new("Rename...")).clicked() {
        out = Some(DocAction::Rename(doc.clone()));
    }
    // Hub documents need SHARE; a local document's dialog explains moving it to a server.
    if ui
        .add_enabled(is_local || p.contains(Permissions::SHARE), egui::Button::new("Share..."))
        .on_disabled_hover_text("You cannot share this document (no Share permission)")
        .clicked()
    {
        out = Some(DocAction::Share(doc.clone()));
    }
    if ui.add_enabled(p.contains(Permissions::COPY), egui::Button::new("Copy...")).clicked() {
        out = Some(DocAction::Copy(doc.clone()));
    }
    if is_local && ui.add_enabled(cloud.account_remotes().next().is_some(), egui::Button::new("Move to server...")).clicked() {
        out = Some(DocAction::Move(doc.clone()));
    }
    if !is_local {
        let mut offline = doc.available_offline;
        if ui.checkbox(&mut offline, "Available offline").clicked() {
            out = Some(DocAction::ToggleOffline(doc.clone()));
        }
    }
    ui.separator();
    if ui.add_enabled(p.contains(Permissions::MANAGE), egui::Button::new("Move to trash")).clicked() {
        out = Some(DocAction::Trash(doc.clone()));
    }
    out
}

fn apply_doc_action(a: DocAction, cloud: &mut CloudState, rpc: &RpcClientHandle) -> Option<HomeAction> {
    match a {
        DocAction::Select(id) => cloud.home.selected_doc = Some(id),
        DocAction::Open(doc) => {
            cloud.home.selected_doc = Some(doc.doc_id.clone());
            if doc.trashed {
                cloud.toast(ToastKind::Info, "Restore the document from the trash to open it.");
            } else if doc.sync == DocSyncState::NotCached && !cloud.remote_online(&doc.remote_id) {
                cloud.toast(ToastKind::Error, format!("\"{}\" is not available offline. Connect to its server to open it.", doc.name));
            } else if cloud.open_doc_id() == Some(doc.doc_id.as_str())
                && matches!(cloud.open_target, Some(OpenTarget::Branch(_)))
            {
                return Some(HomeAction::ReturnToDocument);
            } else {
                cloud.open_document(rpc, &doc.doc_id, OpenTarget::Branch(doc.default_branch.clone()));
            }
        }
        DocAction::OpenVersion(doc) => {
            cloud.request_outline(rpc, &doc.doc_id, OpenTarget::Branch(doc.default_branch.clone()));
            cloud.dialog = Some(CloudDialog::OpenVersion { doc });
        }
        DocAction::Rename(doc) => {
            let name = doc.name.clone();
            cloud.dialog = Some(CloudDialog::Rename { doc, name });
        }
        DocAction::Share(doc) => cloud.open_share_dialog(rpc, doc),
        DocAction::Copy(doc) => {
            let name = format!("Copy of {}", doc.name);
            cloud.dialog = Some(CloudDialog::Copy { doc, name, location: cloud.default_location() });
        }
        DocAction::Move(doc) => {
            let location = cloud.create_locations().into_iter().map(|(l, _)| l).find(|l| *l != DocLocation::Local);
            cloud.dialog = Some(CloudDialog::MoveToServer { doc, location });
        }
        DocAction::ToggleOffline(doc) => {
            let refresh = cloud.home_refresh_req();
            cloud.send_then(
                rpc,
                CloudRequest::SetAvailableOffline { doc_id: doc.doc_id.clone(), available: !doc.available_offline },
                refresh,
            );
        }
        DocAction::Trash(doc) => cloud.trash_document(rpc, &doc),
        DocAction::Restore(doc) => {
            cloud.update_document(rpc, &doc.doc_id, DocumentPatch { trashed: Some(false), ..Default::default() });
        }
        DocAction::Purge(doc) => cloud.dialog = Some(CloudDialog::ConfirmPurge { doc }),
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;
    use inventia_protocol::cloud::{DocOwner, RemoteConnState, RemoteInfo, UserInfo};

    fn doc(i: usize) -> DocumentInfo {
        DocumentInfo {
            doc_id: format!("d{i}"),
            name: format!("Document {i}"),
            description: String::new(),
            owner: DocOwner::User { user_id: "u".into(), email: "u@x".into() },
            remote_id: LOCAL_REMOTE_ID.into(),
            created_at_ms: 0,
            modified_at_ms: 0,
            modified_by: String::new(),
            is_public: false,
            is_library: false,
            trashed: false,
            default_branch: "main".into(),
            my_permissions: Permissions::ALL,
            sync: DocSyncState::LocalOnly,
            available_offline: false,
            tab_count: 1,
            latest_version: None,
        }
    }

    fn cloud_with_docs(n: usize) -> CloudState {
        let mut cloud = CloudState::new();
        cloud.docs = (0..n).map(doc).collect();
        cloud.docs_loaded = true;
        cloud.home.needs_refresh = false;
        cloud
    }

    /// Card frames: painted rects that contain a document name.
    fn card_rects(h: &UiHarness, n: usize) -> Vec<egui::Rect> {
        (0..n)
            .map(|i| {
                let name = h.find_exact(&format!("Document {i}")).expect("card name painted");
                h.painted_rects()
                    .into_iter()
                    .filter(|r| r.contains_rect(name) && r.width() < 400.0)
                    .min_by(|a, b| a.area().total_cmp(&b.area()))
                    .expect("card frame around the name")
            })
            .collect()
    }

    #[test]
    fn grid_cards_have_a_bounded_size_and_wrap_into_rows() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = cloud_with_docs(7);
        let mut settings = false;
        let mut h = UiHarness::with_size(1280.0, 800.0);
        h.settle(|ctx| {
            draw_home(ctx, &mut cloud, &rpc, &mut settings);
        });
        let cards = card_rects(&h, 7);
        for r in &cards {
            assert!((r.width() - 250.0).abs() <= 2.0, "card width {r:?}");
            assert!((r.height() - 118.0).abs() <= 2.0, "card height {r:?}");
        }
        // Content runs top-down from the card's top: the name is in its upper part.
        let name0 = h.find_exact("Document 0").unwrap();
        assert!(name0.top() - cards[0].top() < 20.0);
        // Several cards per row, more than one row.
        let rows: std::collections::BTreeSet<i32> = cards.iter().map(|r| r.top().round() as i32).collect();
        assert!(rows.len() >= 2, "cards wrap into rows: {cards:?}");
        assert!(cards.iter().filter(|r| (r.top() - cards[0].top()).abs() < 1.0).count() >= 3);
        // Rows are one card height (plus spacing) apart.
        let tops: Vec<i32> = rows.into_iter().collect();
        assert!(((tops[1] - tops[0]) as f32) < 118.0 + 30.0, "row pitch {tops:?}");
    }

    #[test]
    fn home_title_shows_the_logo_left_of_the_title_block() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = cloud_with_docs(1);
        let mut settings = false;
        let mut h = UiHarness::new();
        h.settle(|ctx| {
            draw_home(ctx, &mut cloud, &rpc, &mut settings);
        });
        let title = h.find_exact("INVENTIA").expect("title");
        let sub = h.find_exact("Parametric CAD").expect("subtitle");
        let block = title.union(sub);
        let images = h.image_rects();
        let logo = images
            .iter()
            .find(|r| r.right() <= block.left() + 0.5 && r.center().y > block.top() - 30.0 && r.center().y < block.bottom() + 30.0)
            .unwrap_or_else(|| panic!("a logo image left of the title: {images:?}, block {block:?}"));
        assert!(block.left() - logo.right() < 16.0, "next to the title");
        assert!((logo.center().y - block.center().y).abs() <= 4.0, "vertically centred: {logo:?} vs {block:?}");
        assert!((logo.height() - block.height()).abs() <= 0.3 * block.height(), "about the block height: {logo:?} vs {block:?}");
        assert!((logo.width() - logo.height()).abs() < 0.5, "square");
        assert!(logo.left() >= 0.0 && logo.right() <= 232.0, "inside the side panel");
    }

    #[test]
    fn list_view_shows_one_row_per_document() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = cloud_with_docs(3);
        cloud.home.view = DocView::List;
        let mut settings = false;
        let mut h = UiHarness::new();
        h.settle(|ctx| {
            draw_home(ctx, &mut cloud, &rpc, &mut settings);
        });
        let names: Vec<egui::Rect> = (0..3).map(|i| h.find_exact(&format!("Document {i}")).unwrap()).collect();
        assert!(h.has_text("Owner") && h.has_text("Modified"));
        assert!(names.windows(2).all(|w| w[1].top() > w[0].top() && (w[1].left() - w[0].left()).abs() < 1.0));
    }

    fn remote(id: &str, state: RemoteConnState) -> RemoteInfo {
        RemoteInfo {
            remote_id: id.into(),
            name: id.into(),
            address: "10.0.0.5:7979".into(),
            state,
            user: Some(UserInfo { user_id: "u1".into(), email: "a@x".into(), ..Default::default() }),
            registration_open: false,
            last_sync_ms: None,
            hub_name: id.into(),
        }
    }

    /// "Share..." on a hub document needs SHARE; a cached offline profile is not a
    /// signed-in account (no "Move to server", no server location for new documents).
    #[test]
    fn share_needs_share_permission_and_offline_profiles_are_not_signed_in() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = cloud_with_docs(1);
        cloud.docs[0].remote_id = "hub".into();
        cloud.docs[0].sync = DocSyncState::Synced;
        cloud.docs[0].my_permissions = Permissions::VIEW | Permissions::COPY | Permissions::EXPORT;
        cloud.remotes = vec![remote("hub", RemoteConnState::SignedIn)];
        let mut settings = false;
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| {
            draw_home(ctx, &mut cloud, &rpc, &mut settings);
        };
        h.settle(&mut draw);
        h.secondary_click_text("Document 0", &mut draw);
        h.click_exact_text("Share...", &mut draw);
        drop(draw);
        assert!(cloud.share.is_none(), "Share is disabled without SHARE");

        // Cached profiles of hubs that are not signed in right now.
        cloud.remotes = vec![
            remote("off", RemoteConnState::Unreachable { message: "down".into() }),
            remote("out", RemoteConnState::Disconnected),
            remote("bad", RemoteConnState::AuthFailed { message: "expired".into() }),
        ];
        assert_eq!(cloud.account_remotes().count(), 0, "offline cached profiles are not signed in");
        assert_eq!(cloud.create_locations().len(), 1, "only Local");
        cloud.remotes.push(remote("on", RemoteConnState::SignedIn));
        let ids: Vec<&str> = cloud.account_remotes().map(|r| r.remote_id.as_str()).collect();
        assert_eq!(ids, vec!["on"]);
    }
}
