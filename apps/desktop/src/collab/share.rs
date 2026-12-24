#![forbid(unsafe_code)]

//! Per-document share dialog (modal).

use egui::{RichText, vec2};
use inventia_protocol::cloud::{
    CloudRequest, DocumentPatch, Permissions, Principal, ShareRole, LOCAL_REMOTE_ID,
};

use super::state::{CloudDialog, CloudState, DocLocation, ToastKind};
use super::util::{self, MUTED, SHARE_ROLES};
use crate::rpc_client::RpcClientHandle;

/// Extra permission toggles shown next to the role preset.
const TOGGLES: [(Permissions, &str, &str); 3] = [
    (Permissions::COPY, "Copy", "Can make a copy of the document"),
    (Permissions::EXPORT, "Export", "Can export STEP / DXF"),
    (Permissions::LINK, "Link", "Can insert or derive parts into other documents"),
];

fn role_combo(ui: &mut egui::Ui, id: impl std::hash::Hash, role: &mut ShareRole, max: Permissions) {
    egui::ComboBox::from_id_salt(id).selected_text(role.label()).width(110.0).show_ui(ui, |ui| {
        for r in SHARE_ROLES {
            // Never offer more than the sharer has.
            let allowed = max.contains(r.base_permissions().intersection(Permissions(!(Permissions::COPY.0 | Permissions::EXPORT.0 | Permissions::LINK.0))));
            ui.add_enabled_ui(allowed, |ui| {
                ui.selectable_value(role, r, r.label());
            });
        }
    });
}

pub fn draw_share_dialog(ctx: &egui::Context, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    let Some(mut dlg) = cloud.share.take() else { return };
    let mut keep = true;
    let doc = dlg.doc.clone();
    let my = doc.my_permissions;
    let can_share = my.contains(Permissions::SHARE);
    let can_manage = my.contains(Permissions::MANAGE);
    let online = cloud.remote_online(&doc.remote_id);
    let hub = cloud.remote_name(&doc.remote_id);

    let modal = egui::Modal::new(egui::Id::new("share_dialog")).show(ctx, |ui| {
        ui.set_width(520.0);
        ui.label(RichText::new(format!("Share \"{}\"", doc.name)).size(17.0).strong());
        ui.add_space(4.0);

        if doc.remote_id == LOCAL_REMOTE_ID {
            ui.label("This document is stored only on this computer.");
            ui.label(RichText::new("Move it to a server to share it with people or teams.").color(MUTED));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let has_account = cloud.account_remotes().next().is_some();
                if ui
                    .add_enabled(has_account && can_manage, egui::Button::new("Move to a server..."))
                    .on_disabled_hover_text("Sign in to a server first (Home > Servers & accounts)")
                    .clicked()
                {
                    let location =
                        cloud.create_locations().into_iter().map(|(l, _)| l).find(|l| *l != DocLocation::Local);
                    cloud.dialog = Some(CloudDialog::MoveToServer { doc: doc.clone(), location });
                    keep = false;
                }
                if ui.button("Close").clicked() {
                    keep = false;
                }
            });
            return;
        }

        let shares = cloud.shares.get(&doc.doc_id).cloned();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Owner:").color(MUTED));
            let owner = shares.as_ref().map(|(o, _)| o.clone()).unwrap_or_else(|| doc.owner.clone());
            ui.label(RichText::new(util::owner_label(&owner)).strong());
            ui.label(RichText::new(format!("on {hub}")).color(MUTED));
        });
        if !online {
            ui.label(RichText::new("The server is offline; sharing changes are unavailable.").color(util::WARN));
        } else if !can_share {
            ui.label(RichText::new("Only people who can share this document see who has access.").color(MUTED));
        }
        let editable = can_share && online;
        ui.separator();

        // ---------------------------------------------------------- existing entries
        let mut set: Option<(Principal, Permissions)> = None;
        let mut public_entry = None;
        match &shares {
            None if !can_share => {}
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading access list...");
                });
            }
            Some((_, entries)) => {
                let visible: Vec<_> = entries
                    .iter()
                    .filter(|e| {
                        if e.principal == Principal::Public {
                            public_entry = Some(e.permissions);
                            false
                        } else {
                            true
                        }
                    })
                    .collect();
                if visible.is_empty() {
                    ui.label(RichText::new("Not shared with anyone yet.").color(MUTED));
                }
                egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    egui::Grid::new("share_entries").num_columns(3).spacing(vec2(10.0, 6.0)).striped(true).show(ui, |ui| {
                        for (i, e) in visible.iter().enumerate() {
                            ui.push_id(i, |ui| {
                                ui.label(util::principal_label(&e.principal));
                            });
                            ui.add_enabled_ui(editable, |ui| {
                                ui.horizontal(|ui| {
                                    let old_role = ShareRole::from_permissions(e.permissions);
                                    let mut role = old_role;
                                    role_combo(ui, ("share_role", i), &mut role, my);
                                    let mut perms = e.permissions;
                                    if role != old_role {
                                        // Keep only toggles the old preset did not imply, so e.g.
                                        // "Can view & import" -> "Can view" really drops import.
                                        let toggles = Permissions::COPY.0 | Permissions::EXPORT.0 | Permissions::LINK.0;
                                        let extras = Permissions(perms.0 & toggles & !old_role.base_permissions().0);
                                        perms = role.base_permissions() | extras;
                                    }
                                    for (bit, label, hint) in TOGGLES {
                                        let mut on = perms.contains(bit);
                                        if ui
                                            .add_enabled(my.contains(bit), egui::Checkbox::new(&mut on, label))
                                            .on_hover_text(hint)
                                            .changed()
                                        {
                                            perms = if on { perms | bit } else { Permissions(perms.0 & !bit.0) };
                                        }
                                    }
                                    if perms != e.permissions {
                                        set = Some((e.principal.clone(), perms));
                                    }
                                });
                            });
                            if ui.add_enabled(editable, egui::Button::new("Remove")).clicked() {
                                set = Some((e.principal.clone(), Permissions::NONE));
                            }
                            ui.end_row();
                        }
                    });
                });
            }
        }

        // ---------------------------------------------------------- add people / teams
        ui.separator();
        ui.add_enabled_ui(editable, |ui| {
            ui.label(RichText::new("Add people or teams").strong());
            ui.horizontal(|ui| {
                let q = ui.add(egui::TextEdit::singleline(&mut dlg.query).hint_text("Exact email, or team name").desired_width(220.0));
                if q.changed() {
                    dlg.query_dirty_at = Some(std::time::Instant::now());
                    dlg.picked = None;
                }
                role_combo(ui, "share_add_role", &mut dlg.add_role, my);
                let can_add = dlg.picked.is_some();
                if ui.add_enabled(can_add, egui::Button::new("Share")).clicked()
                    && let Some(p) = dlg.picked.take()
                {
                    let perms = Permissions(dlg.add_role.base_permissions().0 & my.0);
                    set = Some((p, perms));
                    dlg.query.clear();
                }
            });
            if let Some(p) = &dlg.picked {
                ui.label(RichText::new(format!("Selected: {}", util::principal_label(p))).color(util::ACCENT));
            } else {
                let q = dlg.query.trim().to_lowercase();
                if !q.is_empty() {
                    let mut pick = None;
                    if cloud.user_results_remote == doc.remote_id {
                        for u in cloud.user_results.iter().take(6) {
                            if ui
                                .push_id(("u", &u.user_id), |ui| ui.selectable_label(false, format!("{}  <{}>", u.display_name, u.email)))
                                .inner
                                .clicked()
                            {
                                pick = Some(Principal::User { user_id: u.user_id.clone(), email: u.email.clone() });
                            }
                        }
                    }
                    for t in cloud.teams.get(&doc.remote_id).into_iter().flatten().filter(|t| t.name.to_lowercase().contains(&q)).take(4) {
                        if ui.push_id(("t", &t.team_id), |ui| ui.selectable_label(false, format!("Team {}", t.name))).inner.clicked() {
                            pick = Some(Principal::Team { team_id: t.team_id.clone(), name: t.name.clone() });
                        }
                    }
                    if let Some(p) = pick {
                        dlg.query = util::principal_label(&p);
                        dlg.picked = Some(p);
                    }
                }
            }
        });

        // ---------------------------------------------------------- public / library
        ui.separator();
        // Without the list (no SHARE right) the document's own flag tells.
        let mut is_public = public_entry.is_some() || (shares.is_none() && doc.is_public);
        if let Some(p) = public_entry {
            dlg.public_role = ShareRole::from_permissions(p);
        }
        ui.horizontal(|ui| {
            let resp = ui.add_enabled(
                editable && can_manage,
                egui::Checkbox::new(&mut is_public, format!("Public (everyone on {hub})")),
            );
            let before_role = dlg.public_role;
            ui.add_enabled_ui(editable && can_manage, |ui| role_combo(ui, "public_role", &mut dlg.public_role, my));
            if resp.changed() {
                let perms = if is_public { Permissions(dlg.public_role.base_permissions().0 & my.0) } else { Permissions::NONE };
                set = Some((Principal::Public, perms));
            } else if is_public && before_role != dlg.public_role {
                set = Some((Principal::Public, Permissions(dlg.public_role.base_permissions().0 & my.0)));
            }
        });
        // ---------------------------------------------------------- link
        if let Some(link) = cloud.document_link(&doc) {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Link:").color(MUTED));
                ui.label(RichText::new(&link).monospace());
                if ui.button("Copy link").clicked() {
                    ui.ctx().copy_text(link.clone());
                    cloud.toast(ToastKind::Success, "Link copied");
                }
            });
            let hint = if is_public {
                "Anyone with the link can open it read-only, even without an account."
            } else {
                "Only people with access can open the link (make it public to allow anyone)."
            };
            ui.label(RichText::new(hint).size(11.0).color(MUTED));
        }
        let mut is_library = doc.is_library;
        if ui
            .add_enabled(editable && can_manage, egui::Checkbox::new(&mut is_library, "Library (others can insert its parts)"))
            .changed()
        {
            cloud.update_document(rpc, &doc.doc_id, DocumentPatch { is_library: Some(is_library), ..Default::default() });
        }

        if let Some((principal, permissions)) = set {
            cloud.send(rpc, CloudRequest::SetShare { doc_id: doc.doc_id.clone(), principal, permissions });
        }

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Done").clicked() {
                keep = false;
            }
        });
    });
    if modal.should_close() {
        keep = false;
    }
    if keep {
        cloud.share = Some(dlg);
    }
}

#[cfg(test)]
mod tests {
    use inventia_protocol::ClientRequest;
    use inventia_protocol::cloud::{
        DocOwner, DocSyncState, DocumentInfo, RemoteConnState, RemoteInfo, ShareEntry, UserInfo,
    };

    use super::*;
    use crate::collab::state::ShareDialog;
    use crate::test_ui::UiHarness;

    fn shared_doc_state(entry_perms: Permissions) -> CloudState {
        let owner = DocOwner::User { user_id: "u-me".into(), email: "me@x.io".into() };
        let mut cloud = CloudState::new();
        cloud.remotes = vec![RemoteInfo {
            remote_id: "hub1".into(),
            name: "Hub".into(),
            address: "hub.example:7979".into(),
            state: RemoteConnState::SignedIn,
            user: Some(UserInfo {
                user_id: "u-me".into(),
                email: "me@x.io".into(),
                display_name: "Me".into(),
                is_server_admin: false,
                ..Default::default()
            }),
            registration_open: true,
            last_sync_ms: None,
            hub_name: "Hub".into(),
        }];
        let doc = DocumentInfo {
            doc_id: "d1".into(),
            name: "Bracket".into(),
            description: String::new(),
            owner: owner.clone(),
            remote_id: "hub1".into(),
            created_at_ms: 0,
            modified_at_ms: 0,
            modified_by: String::new(),
            is_public: false,
            is_library: true,
            trashed: false,
            default_branch: "main".into(),
            my_permissions: Permissions::ALL,
            sync: DocSyncState::Synced,
            available_offline: false,
            tab_count: 1,
            latest_version: None,
        };
        let entry = ShareEntry {
            principal: Principal::User { user_id: "u-bob".into(), email: "bob@x.io".into() },
            permissions: entry_perms,
            granted_by: "u-me".into(),
            granted_at_ms: 0,
        };
        cloud.shares.insert("d1".into(), (owner, vec![entry]));
        cloud.share = Some(ShareDialog {
            doc,
            query: String::new(),
            query_dirty_at: None,
            add_role: ShareRole::Editor,
            picked: None,
            // Keeps "Can view" off the main layer, so only the role popup paints it.
            public_role: ShareRole::Editor,
        });
        cloud
    }

    fn sent_share(rpc: &RpcClientHandle) -> Option<Permissions> {
        rpc.take_queued().0.iter().find_map(|r| match r {
            ClientRequest::Cloud(CloudRequest::SetShare { permissions, .. }) => Some(*permissions),
            _ => None,
        })
    }

    #[test]
    fn share_dialog_offers_view_only_and_view_and_import_presets() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = shared_doc_state(ShareRole::ViewerImport.base_permissions());
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_share_dialog(ctx, &mut cloud, &rpc);
        h.settle(&mut draw);
        assert!(h.find_exact("Can view & import").is_some(), "the import grant shows its preset");
        assert!(h.find_exact("Can view").is_none());
        h.click_exact_text("Can view & import", &mut draw);
        assert!(h.find_exact("Can view").is_some(), "view-only preset offered");
        assert!(h.find_exact("Can comment").is_some());
        h.click_exact_text("Can view", &mut draw);
        drop(draw);
        assert_eq!(sent_share(&rpc), Some(Permissions::VIEW), "view only drops copy / link / export");
    }

    #[test]
    fn share_dialog_copies_the_document_link() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = shared_doc_state(Permissions::VIEW);
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_share_dialog(ctx, &mut cloud, &rpc);
        h.settle(&mut draw);
        assert!(h.has_text("inventia-link://hub.example:7979/d1"), "the link is shown");
        h.click_exact_text("Copy link", &mut draw);
        drop(draw);
        assert!(cloud.toasts.iter().any(|t| t.text == "Link copied"));
        let doc = cloud.share.as_ref().unwrap().doc.clone();
        assert_eq!(cloud.document_link(&doc).as_deref(), Some("inventia-link://hub.example:7979/d1"));
        let local = DocumentInfo { remote_id: LOCAL_REMOTE_ID.into(), ..doc };
        assert_eq!(cloud.document_link(&local), None, "local documents have no link");
    }

    #[test]
    fn share_dialog_switches_view_only_to_view_and_import() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = shared_doc_state(Permissions::VIEW);
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_share_dialog(ctx, &mut cloud, &rpc);
        h.settle(&mut draw);
        h.click_exact_text("Can view", &mut draw);
        h.click_exact_text("Can view & import", &mut draw);
        drop(draw);
        assert_eq!(sent_share(&rpc), Some(ShareRole::ViewerImport.base_permissions()));
    }

    /// The hub shows the access list only to SHARE holders, so a viewer's dialog neither
    /// asks for it nor waits for it.
    #[test]
    fn share_dialog_of_a_viewer_does_not_request_the_access_list() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = shared_doc_state(Permissions::VIEW);
        let doc = cloud.share.take().unwrap().doc;
        cloud.shares.clear();
        let viewer = DocumentInfo { my_permissions: Permissions::VIEW, is_public: true, ..doc.clone() };
        cloud.open_share_dialog(&rpc, viewer);
        let sent = rpc.take_queued().0;
        assert!(!sent.iter().any(|r| matches!(r, ClientRequest::Cloud(CloudRequest::GetShares { .. }))), "{sent:?}");
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_share_dialog(ctx, &mut cloud, &rpc);
        h.settle(&mut draw);
        assert!(h.has_text("Only people who can share this document see who has access."));
        assert!(!h.has_text("Loading access list..."));
        drop(draw);
        cloud.share = None;
        cloud.open_share_dialog(&rpc, doc);
        assert!(rpc.take_queued().0.iter().any(|r| matches!(r, ClientRequest::Cloud(CloudRequest::GetShares { .. }))), "a sharer asks");
    }
}
