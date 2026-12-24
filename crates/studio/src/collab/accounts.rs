#![forbid(unsafe_code)]

//! "Servers & accounts" and "Teams" pages (shown on the home screen and in the workspace
//! "Servers & teams" window).

use egui::{Align, Layout, RichText, ScrollArea, vec2};
use inventia_protocol::cloud::{CloudRequest, DocumentLink, RemoteConnState, TeamRole, DEFAULT_HUB_PORT};

use super::state::{AccountForm, CloudDialog, CloudState, SignInForm};
use super::util::{self, MUTED};
use crate::rpc_client::RpcClientHandle;

const TEAM_ROLES: [TeamRole; 3] = [TeamRole::Admin, TeamRole::Member, TeamRole::Guest];

fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color.gamma_multiply(1.6))
        .stroke(egui::Stroke::new(1.0_f32, ui.visuals().widgets.noninteractive.bg_stroke.color))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

pub fn draw_servers_page(ui: &mut egui::Ui, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    ui.label(RichText::new("Servers & accounts").size(20.0).strong());
    if cloud.in_browser {
        ui.label(RichText::new("The server this page belongs to. Your documents are saved there as you work.").color(MUTED));
        ui.add_space(10.0);
    } else {
        ui.label(RichText::new(
            "Documents are always saved on this computer first. Add a server (hub) to share documents, \
             join teams and sync between machines.",
        )
        .color(MUTED));
        ui.add_space(10.0);
    }

    draw_open_link_card(ui, cloud, rpc);
    ui.add_space(8.0);

    if !cloud.remotes_loaded
        && let Some(reason) = &cloud.node_link_error
    {
        card(ui, |ui| {
            ui.label(RichText::new("Not connected to this computer's node").strong());
            ui.label(RichText::new(reason).color(MUTED));
            ui.label(
                RichText::new("Servers and documents load once the node is running; the client keeps retrying.")
                    .color(MUTED),
            );
        });
    } else if !cloud.remotes_loaded {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Loading servers...");
        });
    } else if cloud.remotes.is_empty() {
        card(ui, |ui| {
            util::empty_state(
                ui,
                "No servers yet",
                "Add a server below, or host one on this computer so others on your network can join.",
            );
        });
    }

    let remotes = cloud.remotes.clone();
    for r in &remotes {
        ui.push_id(&r.remote_id, |ui| {
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    let title = if r.name.is_empty() { r.address.clone() } else { r.name.clone() };
                    ui.label(RichText::new(title).size(15.0).strong());
                    ui.label(RichText::new(&r.address).monospace().color(MUTED));
                    if !r.hub_name.is_empty() {
                        ui.label(RichText::new(format!("hub \"{}\"", r.hub_name)).color(MUTED));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !cloud.in_browser && ui.button("Remove").clicked() {
                            cloud.dialog = Some(CloudDialog::ConfirmRemoveRemote {
                                remote_id: r.remote_id.clone(),
                                name: if r.name.is_empty() { r.address.clone() } else { r.name.clone() },
                            });
                        }
                    });
                });
                let (state_text, color) = util::remote_state_label(&r.state, &r.address);
                ui.horizontal(|ui| {
                    util::badge(ui, state_text, color);
                    if let Some(ms) = r.last_sync_ms {
                        ui.label(RichText::new(format!("Last sync {}", util::relative_time(ms))).color(MUTED));
                    }
                });
                ui.add_space(4.0);
                match &r.user {
                    Some(u) => {
                        ui.horizontal(|ui| {
                            util::user_avatar(ui, u, 26.0);
                            ui.vertical(|ui| {
                                ui.label(RichText::new(&u.display_name).strong());
                                ui.label(RichText::new(&u.email).color(MUTED));
                            });
                            if u.is_server_admin {
                                util::badge(ui, "Server admin", util::ACCENT);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let signed_in = matches!(r.state, RemoteConnState::SignedIn);
                                if signed_in
                                    && cloud.accounts.account.as_ref().is_none_or(|f| f.remote_id != r.remote_id)
                                    && ui.button("Account...").on_hover_text("Name, picture and password").clicked()
                                {
                                    cloud.accounts.account = Some(AccountForm {
                                        remote_id: r.remote_id.clone(),
                                        display_name: u.display_name.clone(),
                                        ..Default::default()
                                    });
                                }
                                if ui.button("Sign out").clicked() {
                                    if cloud.in_browser {
                                        rpc.gateway_sign_out();
                                        return;
                                    }
                                    cloud.send_then(
                                        rpc,
                                        CloudRequest::Logout { remote_id: r.remote_id.clone() },
                                        vec![CloudRequest::ListRemotes],
                                    );
                                }
                                if !matches!(r.state, RemoteConnState::SignedIn | RemoteConnState::PasswordChangeRequired)
                                    && ui.button("Sign in again").on_hover_text("Your session expired or the server is offline").clicked()
                                {
                                    cloud.accounts.signin = Some(SignInForm {
                                        remote_id: r.remote_id.clone(),
                                        register: false,
                                        email: u.email.clone(),
                                        display_name: String::new(),
                                        password: String::new(),
                                    });
                                }
                            });
                        });
                    }
                    None => {
                        let open_form = cloud.accounts.signin.as_ref().is_some_and(|f| f.remote_id == r.remote_id);
                        if !open_form {
                            ui.horizontal(|ui| {
                                let reachable = !matches!(r.state, RemoteConnState::Unreachable { .. } | RemoteConnState::Disconnected);
                                if ui.add_enabled(reachable, egui::Button::new("Sign in")).clicked() {
                                    cloud.accounts.signin = Some(SignInForm {
                                        remote_id: r.remote_id.clone(),
                                        register: false,
                                        email: String::new(),
                                        display_name: String::new(),
                                        password: String::new(),
                                    });
                                }
                                if r.registration_open
                                    && ui.add_enabled(reachable, egui::Button::new("Create account")).clicked()
                                {
                                    cloud.accounts.signin = Some(SignInForm {
                                        remote_id: r.remote_id.clone(),
                                        register: true,
                                        email: String::new(),
                                        display_name: String::new(),
                                        password: String::new(),
                                    });
                                }
                                if !r.registration_open {
                                    ui.label(RichText::new("Registration is invite-only on this server").color(MUTED));
                                }
                            });
                        }
                    }
                }
                draw_signin_form(ui, cloud, rpc, &r.remote_id);
                draw_account_form(ui, cloud, rpc, r);
            });
        });
        ui.add_space(8.0);
    }

    // The page belongs to one server.
    if cloud.in_browser {
        return;
    }
    ui.add_space(6.0);
    card(ui, |ui| {
        ui.label(RichText::new("Add a server").strong());
        let mut submit = false;
        egui::Grid::new("add_server_grid").num_columns(2).spacing(vec2(10.0, 6.0)).show(ui, |ui| {
            ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut cloud.accounts.add_name).hint_text("Office hub").desired_width(240.0));
            ui.end_row();
            ui.label("Address");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut cloud.accounts.add_address)
                    .hint_text(format!("host or host:{DEFAULT_HUB_PORT}"))
                    .desired_width(240.0),
            );
            if resp.lost_focus() && util::enter_pressed(ui) {
                submit = true;
            }
            ui.end_row();
        });
        let addr = util::normalize_hub_address(&cloud.accounts.add_address, DEFAULT_HUB_PORT);
        ui.horizontal(|ui| {
            if ui.add_enabled(addr.is_some(), egui::Button::new("Add server")).clicked() {
                submit = true;
            }
            if !cloud.accounts.add_address.trim().is_empty() && addr.is_none() {
                ui.label(RichText::new("Enter host or host:port").color(util::DANGER));
            }
        });
        if submit && let Some(address) = addr {
            let name = if cloud.accounts.add_name.trim().is_empty() {
                address.clone()
            } else {
                cloud.accounts.add_name.trim().to_string()
            };
            cloud.send_then(rpc, CloudRequest::AddRemote { name, address }, vec![CloudRequest::ListRemotes]);
            cloud.accounts.add_name.clear();
            cloud.accounts.add_address.clear();
        }
    });

    ui.add_space(8.0);
    card(ui, |ui| {
        ui.label(RichText::new("Host a server on this computer").strong());
        ui.label(
            RichText::new("Runs a hub in the background so colleagues on your network can add this computer as a server. It keeps running after you close Inventia, until you press Stop hosting.")
                .color(MUTED),
        );
        ui.horizontal(|ui| {
            ui.label("Port");
            ui.add(egui::DragValue::new(&mut cloud.accounts.hub_port).range(1024..=65535));
            ui.checkbox(&mut cloud.accounts.hub_lan, "Visible on local network");
        });
        ui.horizontal(|ui| {
            if ui.button("Start hosting").clicked() {
                let port = cloud.accounts.hub_port;
                let lan = cloud.accounts.hub_lan;
                cloud.send_then(
                    rpc,
                    CloudRequest::StartLocalHub { port, data_dir: None, lan_visible: lan },
                    vec![CloudRequest::ListRemotes],
                );
            }
            if ui.button("Stop hosting").clicked() {
                cloud.send_then(rpc, CloudRequest::StopLocalHub, vec![CloudRequest::ListRemotes]);
            }
        });
        ui.label(
            RichText::new(
                "Note: traffic between computers is not encrypted. Use it on a trusted network; \
                 for access over the internet use a VPN or an SSH/TLS tunnel.",
            )
            .size(11.5)
            .color(util::WARN),
        );
    });
}

/// "Open a document link": opens a shared link without an account (public documents, read-only).
fn draw_open_link_card(ui: &mut egui::Ui, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    card(ui, |ui| {
        ui.label(RichText::new("Open a document link").strong());
        ui.label(
            RichText::new("Public documents open read-only without an account; sign in to a server for anything else.")
                .color(MUTED),
        );
        let mut submit = false;
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut cloud.accounts.link_input)
                    .hint_text("inventia-link://host:port/document-id")
                    .desired_width(340.0),
            );
            if resp.lost_focus() && util::enter_pressed(ui) {
                submit = true;
            }
        });
        let valid = DocumentLink::parse(&cloud.accounts.link_input).is_some();
        ui.horizontal(|ui| {
            if ui.add_enabled(valid, egui::Button::new("Open link without signing in")).clicked() {
                submit = true;
            }
            if !cloud.accounts.link_input.trim().is_empty() && !valid {
                ui.label(RichText::new("Not a document link").color(util::DANGER));
            }
        });
        if submit && valid {
            let link = std::mem::take(&mut cloud.accounts.link_input);
            cloud.open_link(rpc, &link);
        }
    });
}

/// Why the sign-in / create-account form cannot be sent yet (`None` = it can). A new account's
/// password must pass the shared rule (`inventia_protocol::cloud::password_problem`, the same
/// one the hub and vault apply), so it is refused here before anything is sent.
pub fn signin_problem(form: &SignInForm) -> Option<String> {
    if !form.email.contains('@') {
        return Some("Enter an email address".into());
    }
    if form.register && form.display_name.trim().is_empty() {
        return Some("Enter a display name".into());
    }
    if form.password.is_empty() {
        return Some("Enter a password".into());
    }
    if form.register
        && let Some(problem) = inventia_protocol::cloud::password_problem(&form.password)
    {
        let mut c = problem.chars();
        return Some(c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default());
    }
    None
}

/// Why the account form cannot be sent yet (`None` = it can). The new password must pass the
/// shared rule (`inventia_protocol::cloud::password_problem`), match its confirmation and differ
/// from the current one.
pub fn account_form_problem(form: &AccountForm) -> Option<String> {
    if form.current_password.is_empty() {
        return Some("Enter your current password".into());
    }
    if form.new_password.is_empty() {
        return Some("Enter a new password".into());
    }
    if let Some(problem) = inventia_protocol::cloud::password_problem(&form.new_password) {
        let mut c = problem.chars();
        return Some(format!("New {}", c.next().map(|f| f.to_lowercase().chain(c).collect::<String>()).unwrap_or_default()));
    }
    if form.new_password == form.current_password {
        return Some("The new password must differ from the current one".into());
    }
    if form.new_password != form.confirm_password {
        return Some("The new passwords do not match".into());
    }
    None
}

/// The account has a temporary password: nothing works until it is changed, so the form comes up
/// by itself wherever the user is (except on the Servers page, which has it in its place).
pub fn draw_forced_password_change(ctx: &egui::Context, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    if cloud.home.nav == super::state::HomeNav::Servers || cloud.accounts_window_open {
        return;
    }
    let Some(remote) = cloud.remotes.iter().find(|r| r.state == RemoteConnState::PasswordChangeRequired).cloned() else {
        // Closes the form once the password was changed.
        if cloud.accounts.account.as_ref().is_some_and(|f| f.forced) {
            cloud.accounts.account = None;
            cloud.home.needs_refresh = true;
        }
        return;
    };
    egui::Modal::new(egui::Id::new("forced_password_change")).show(ctx, |ui| {
        ui.set_width(460.0);
        ui.label(RichText::new("Choose your password").size(17.0).strong());
        draw_account_form(ui, cloud, rpc, &remote);
    });
}

/// "Account" form under a signed-in account: password change. Opens by itself (and cannot be
/// cancelled) while the account has a temporary password (`PasswordChangeRequired`).
fn draw_account_form(
    ui: &mut egui::Ui,
    cloud: &mut CloudState,
    rpc: &RpcClientHandle,
    remote: &inventia_protocol::cloud::RemoteInfo,
) {
    let forced = remote.state == RemoteConnState::PasswordChangeRequired;
    let mine = cloud.accounts.account.as_ref().is_some_and(|f| f.remote_id == remote.remote_id);
    if forced && !mine {
        cloud.accounts.account = Some(AccountForm { remote_id: remote.remote_id.clone(), forced: true, ..Default::default() });
    } else if mine && !forced && cloud.accounts.account.as_ref().is_some_and(|f| f.forced) {
        // The temporary password was changed: the forced form has done its job.
        cloud.accounts.account = None;
    }
    let Some(form) = cloud.accounts.account.as_mut() else { return };
    if form.remote_id != remote.remote_id {
        return;
    }
    ui.separator();
    if forced {
        ui.label(
            RichText::new("Your administrator gave you a temporary password. Choose your own password to continue.")
                .color(util::WARN),
        );
    } else {
        let user = remote.user.clone().unwrap_or_default();
        if let Some(req) = draw_profile_section(ui, form, &user) {
            cloud.send_then(rpc, req, vec![CloudRequest::ListRemotes]);
            return;
        }
        ui.add_space(6.0);
    }
    ui.label(RichText::new("Change password").strong());
    let mut submit = false;
    let mut cancel = false;
    egui::Grid::new("account_password_grid").num_columns(2).spacing(vec2(10.0, 6.0)).show(ui, |ui| {
        ui.label(if forced { "Temporary password" } else { "Current password" });
        ui.add(egui::TextEdit::singleline(&mut form.current_password).password(true).desired_width(240.0));
        ui.end_row();
        ui.label("New password");
        ui.add(egui::TextEdit::singleline(&mut form.new_password).password(true).desired_width(240.0));
        ui.end_row();
        ui.label("Repeat new password");
        let pw = ui.add(egui::TextEdit::singleline(&mut form.confirm_password).password(true).desired_width(240.0));
        if pw.lost_focus() && util::enter_pressed(ui) {
            submit = true;
        }
        ui.end_row();
        ui.label("");
        ui.label(
            RichText::new(format!(
                "At least {} characters. You stay signed in here; other computers are signed out.",
                inventia_protocol::cloud::MIN_PASSWORD_LEN
            ))
            .size(11.0)
            .color(MUTED),
        );
        ui.end_row();
    });
    let problem = account_form_problem(form);
    if !form.new_password.is_empty()
        && let Some(p) = problem.as_deref()
    {
        ui.label(RichText::new(p).color(util::DANGER));
    }
    ui.horizontal(|ui| {
        if ui.add_enabled(problem.is_none(), egui::Button::new("Change password")).clicked() {
            submit = true;
        }
        if !forced && ui.button("Cancel").clicked() {
            cancel = true;
        }
    });
    if !forced && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        cancel = true;
    }
    if submit && problem.is_none() {
        let req = CloudRequest::ChangePassword {
            remote_id: remote.remote_id.clone(),
            current_password: std::mem::take(&mut form.current_password),
            new_password: std::mem::take(&mut form.new_password),
        };
        form.confirm_password.clear();
        if !forced {
            cloud.accounts.account = None;
        }
        cloud.send_then(rpc, req, vec![CloudRequest::ListRemotes]);
    } else if cancel {
        cloud.accounts.account = None;
    }
}

/// Profile part of the Account form: display name (shared `display_name_problem` rule) and
/// picture (PNG / JPEG up to `MAX_AVATAR_UPLOAD_BYTES`, sent as soon as it is chosen). Returns
/// the request to send.
fn draw_profile_section(
    ui: &mut egui::Ui,
    form: &mut AccountForm,
    user: &inventia_protocol::cloud::UserInfo,
) -> Option<CloudRequest> {
    use inventia_protocol::cloud::{AvatarChange, ProfilePatch};
    let mut out = None;
    let patch = |display_name: Option<String>, avatar: AvatarChange| CloudRequest::UpdateProfile {
        remote_id: form.remote_id.clone(),
        patch: ProfilePatch { display_name, avatar },
    };
    ui.label(RichText::new("Profile").strong());
    ui.horizontal(|ui| {
        util::user_avatar(ui, user, 48.0);
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label("Display name");
                ui.add(egui::TextEdit::singleline(&mut form.display_name).desired_width(200.0));
                let problem = inventia_protocol::cloud::display_name_problem(&form.display_name);
                let changed = form.display_name.trim() != user.display_name;
                if ui.add_enabled(problem.is_none() && changed, egui::Button::new("Save name")).clicked() {
                    out = Some(patch(Some(form.display_name.trim().to_string()), AvatarChange::Keep));
                }
                if let Some(p) = problem {
                    let mut c = p.chars();
                    let p: String = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
                    ui.label(RichText::new(p).color(util::DANGER));
                }
            });
            ui.horizontal(|ui| {
                if ui
                    .button("Choose picture...")
                    .on_hover_text(format!(
                        "PNG or JPEG, up to {} KiB; shown as {} x {} px",
                        inventia_protocol::cloud::MAX_AVATAR_UPLOAD_BYTES / 1024,
                        inventia_protocol::cloud::AVATAR_SIZE_PX,
                        inventia_protocol::cloud::AVATAR_SIZE_PX
                    ))
                    .clicked()
                {
                    crate::platform::request_picture();
                }
                if let Some(picture) = crate::platform::take_picture() {
                    match picture {
                        Ok(bytes) => match util::avatar_upload_problem(&bytes) {
                            Some(p) => form.picture_error = Some(p),
                            None => {
                                form.picture_error = None;
                                out = Some(patch(None, AvatarChange::Set(bytes)));
                            }
                        },
                        Err(e) => form.picture_error = Some(e),
                    }
                }
                if user.avatar_png.is_some() && ui.button("Remove picture").clicked() {
                    out = Some(patch(None, AvatarChange::Remove));
                }
            });
            if let Some(e) = &form.picture_error {
                ui.label(RichText::new(e).color(util::DANGER));
            }
        });
    });
    out
}

fn draw_signin_form(ui: &mut egui::Ui, cloud: &mut CloudState, rpc: &RpcClientHandle, remote_id: &str) {
    let Some(form) = cloud.accounts.signin.as_mut() else { return };
    if form.remote_id != remote_id {
        return;
    }
    ui.separator();
    let mut submit = false;
    let mut cancel = false;
    ui.label(RichText::new(if form.register { "Create account" } else { "Sign in" }).strong());
    egui::Grid::new("signin_grid").num_columns(2).spacing(vec2(10.0, 6.0)).show(ui, |ui| {
        ui.label("Email");
        ui.add(egui::TextEdit::singleline(&mut form.email).desired_width(240.0));
        ui.end_row();
        if form.register {
            ui.label("Display name");
            ui.add(egui::TextEdit::singleline(&mut form.display_name).desired_width(240.0));
            ui.end_row();
        }
        ui.label("Password");
        let pw = ui.add(egui::TextEdit::singleline(&mut form.password).password(true).desired_width(240.0));
        if pw.lost_focus() && util::enter_pressed(ui) {
            submit = true;
        }
        ui.end_row();
        if form.register {
            ui.label("");
            ui.label(
                RichText::new(format!("At least {} characters", inventia_protocol::cloud::MIN_PASSWORD_LEN))
                    .size(11.0)
                    .color(MUTED),
            );
            ui.end_row();
        }
    });
    let problem = signin_problem(form);
    let valid = problem.is_none();
    // Only rules the user cannot guess are shown in red (the empty-field ones are obvious).
    if form.register
        && !form.password.is_empty()
        && let Some(p) = problem.as_deref().filter(|p| p.contains("characters"))
    {
        ui.label(RichText::new(p).color(util::DANGER));
    }
    ui.horizontal(|ui| {
        let label = if form.register { "Create account" } else { "Sign in" };
        if ui.add_enabled(valid, egui::Button::new(label)).clicked() {
            submit = true;
        }
        if ui.button("Cancel").clicked() {
            cancel = true;
        }
        if form.register {
            ui.label(RichText::new("The first account on a server becomes its administrator.").size(11.0).color(MUTED));
        }
    });
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        cancel = true;
    }
    if submit && valid {
        let email = form.email.trim().to_string();
        // Move the password out so it is not kept in UI state after sending.
        let password = std::mem::take(&mut form.password);
        let req = if form.register {
            CloudRequest::Register {
                remote_id: remote_id.to_string(),
                email,
                display_name: form.display_name.trim().to_string(),
                password,
            }
        } else {
            CloudRequest::Login { remote_id: remote_id.to_string(), email, password }
        };
        cloud.send_then(rpc, req, vec![CloudRequest::ListRemotes]);
    } else if cancel {
        cloud.accounts.signin = None;
    }
}

pub fn draw_teams_page(ui: &mut egui::Ui, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("Teams").size(20.0).strong());
        let accounts: Vec<(String, String)> =
            cloud.account_remotes().map(|r| (r.remote_id.clone(), cloud.remote_name(&r.remote_id))).collect();
        if accounts.len() > 1 {
            ui.add_space(12.0);
            ui.label("Server");
            let current = cloud.accounts.teams_remote.as_deref().map(|r| cloud.remote_name(r)).unwrap_or_default();
            let mut sel = cloud.accounts.teams_remote.clone();
            egui::ComboBox::from_id_salt("teams_remote_combo").selected_text(current).show_ui(ui, |ui| {
                for (rid, name) in &accounts {
                    ui.selectable_value(&mut sel, Some(rid.clone()), name);
                }
            });
            if sel != cloud.accounts.teams_remote {
                cloud.accounts.teams_remote = sel;
                cloud.accounts.selected_team = None;
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some(rid) = cloud.accounts.teams_remote.clone()
                && ui.button("Refresh").clicked()
            {
                cloud.request_teams(rpc, &rid);
            }
        });
    });
    ui.add_space(6.0);

    if cloud.accounts.teams_remote.as_ref().is_none_or(|r| cloud.remote_user(r).is_none()) {
        cloud.accounts.teams_remote = cloud.first_account_remote();
    }
    let Some(remote_id) = cloud.accounts.teams_remote.clone() else {
        util::empty_state(ui, "Not signed in", "Sign in to a server to create teams and invite colleagues.");
        ui.vertical_centered(|ui| {
            if ui.button("Go to Servers & accounts").clicked() {
                cloud.home.nav = super::state::HomeNav::Servers;
                cloud.accounts_window_teams = false;
            }
        });
        return;
    };
    let online = cloud.remote_online(&remote_id);
    if !online {
        ui.label(RichText::new("This server is offline; team changes are unavailable until it reconnects.").color(util::WARN));
    }
    let my_user_id = cloud.remote_user(&remote_id).map(|u| u.user_id.clone()).unwrap_or_default();
    let teams = cloud.teams.get(&remote_id).cloned().unwrap_or_default();

    ui.columns(2, |cols| {
        // ---------------- team list + create
        let ui = &mut cols[0];
        ScrollArea::vertical().id_salt("teams_list_scroll").max_height(320.0).show(ui, |ui| {
            if teams.is_empty() {
                ui.label(RichText::new("You are not a member of any team yet.").color(MUTED));
            }
            ui.with_layout(Layout::top_down_justified(Align::LEFT), |ui| {
                for t in &teams {
                    let sel = cloud.accounts.selected_team.as_deref() == Some(t.team_id.as_str());
                    let role = t.my_role.map(|r| r.label()).unwrap_or("Not a member");
                    let label = format!("{}   ({} members, {})", t.name, t.members.len(), role);
                    if ui.push_id(&t.team_id, |ui| ui.selectable_label(sel, label)).inner.clicked() {
                        cloud.accounts.selected_team = Some(t.team_id.clone());
                        cloud.accounts.edit_team = Some((t.team_id.clone(), t.name.clone(), t.description.clone()));
                        cloud.accounts.member_pick = None;
                        cloud.accounts.member_query.clear();
                    }
                }
            });
        });
        ui.separator();
        ui.label(RichText::new("Create a team").strong());
        ui.add(egui::TextEdit::singleline(&mut cloud.accounts.new_team_name).hint_text("Team name"));
        let desc = ui.add(egui::TextEdit::singleline(&mut cloud.accounts.new_team_desc).hint_text("Description (optional)"));
        let can_create = online && !cloud.accounts.new_team_name.trim().is_empty();
        if (ui.add_enabled(can_create, egui::Button::new("Create team")).clicked()
            || (can_create && desc.lost_focus() && util::enter_pressed(ui)))
            && can_create
        {
            let name = cloud.accounts.new_team_name.trim().to_string();
            let description = cloud.accounts.new_team_desc.trim().to_string();
            cloud.send_then(
                rpc,
                CloudRequest::CreateTeam { remote_id: remote_id.clone(), name, description },
                vec![CloudRequest::ListTeams { remote_id: remote_id.clone() }],
            );
            cloud.accounts.new_team_name.clear();
            cloud.accounts.new_team_desc.clear();
        }

        // ---------------- team detail
        let ui = &mut cols[1];
        let Some(team) = cloud.accounts.selected_team.as_ref().and_then(|id| teams.iter().find(|t| &t.team_id == id)) else {
            ui.label(RichText::new("Select a team to see its members.").color(MUTED));
            return;
        };
        let is_admin = team.my_role == Some(TeamRole::Admin)
            || cloud.remote_user(&remote_id).is_some_and(|u| u.is_server_admin);
        let can_admin = is_admin && online;

        if let Some((tid, name, description)) = cloud.accounts.edit_team.as_mut()
            && *tid == team.team_id
        {
            ui.add_enabled(can_admin, egui::TextEdit::singleline(name).hint_text("Team name"));
            ui.add_enabled(can_admin, egui::TextEdit::singleline(description).hint_text("Description"));
            let dirty = *name != team.name || *description != team.description;
            if can_admin && dirty && ui.button("Save changes").clicked() {
                let req = CloudRequest::UpdateTeam {
                    remote_id: remote_id.clone(),
                    team_id: team.team_id.clone(),
                    name: name.trim().to_string(),
                    description: description.trim().to_string(),
                };
                cloud.send_then(rpc, req, vec![CloudRequest::ListTeams { remote_id: remote_id.clone() }]);
            }
        }
        ui.add_space(6.0);
        ui.label(RichText::new("Members").strong());
        let mut role_change: Option<(String, TeamRole)> = None;
        let mut remove: Option<String> = None;
        egui::Grid::new(("team_members", &team.team_id)).striped(true).num_columns(3).spacing(vec2(10.0, 4.0)).show(ui, |ui| {
            for m in &team.members {
                ui.push_id(&m.user_id, |ui| {
                    ui.horizontal(|ui| {
                        util::avatar(ui, &util::initials(&m.display_name, &m.email), util::avatar_color(&m.email), 20.0, false);
                        ui.label(&m.display_name).on_hover_text(&m.email);
                        if m.user_id == my_user_id {
                            ui.label(RichText::new("(you)").color(MUTED));
                        }
                    });
                });
                let mut role = m.role;
                ui.add_enabled_ui(can_admin, |ui| {
                    egui::ComboBox::from_id_salt(("member_role", &m.user_id)).selected_text(role.label()).width(90.0).show_ui(ui, |ui| {
                        for r in TEAM_ROLES {
                            ui.selectable_value(&mut role, r, r.label());
                        }
                    });
                });
                if role != m.role {
                    role_change = Some((m.user_id.clone(), role));
                }
                if m.user_id == my_user_id {
                    if ui.add_enabled(online, egui::Button::new("Leave")).clicked() {
                        remove = Some(m.user_id.clone());
                    }
                } else if ui.add_enabled(can_admin, egui::Button::new("Remove")).clicked() {
                    remove = Some(m.user_id.clone());
                }
                ui.end_row();
            }
        });
        if let Some((user_id, role)) = role_change {
            cloud.send_then(
                rpc,
                CloudRequest::SetTeamMemberRole { remote_id: remote_id.clone(), team_id: team.team_id.clone(), user_id, role },
                vec![CloudRequest::ListTeams { remote_id: remote_id.clone() }],
            );
        }
        if let Some(user_id) = remove {
            cloud.send_then(
                rpc,
                CloudRequest::RemoveTeamMember { remote_id: remote_id.clone(), team_id: team.team_id.clone(), user_id },
                vec![CloudRequest::ListTeams { remote_id: remote_id.clone() }],
            );
        }

        if can_admin {
            ui.add_space(8.0);
            ui.label(RichText::new("Add member").strong());
            ui.horizontal(|ui| {
                let q = ui.add(
                    egui::TextEdit::singleline(&mut cloud.accounts.member_query).hint_text("Exact email").desired_width(170.0),
                );
                if q.changed() {
                    cloud.accounts.member_query_dirty_at = Some(web_time::Instant::now());
                    cloud.accounts.member_pick = None;
                }
                let mut role = cloud.accounts.member_role;
                egui::ComboBox::from_id_salt("add_member_role").selected_text(role.label()).width(80.0).show_ui(ui, |ui| {
                    for r in TEAM_ROLES {
                        ui.selectable_value(&mut role, r, r.label());
                    }
                });
                cloud.accounts.member_role = role;
                let email = cloud
                    .accounts
                    .member_pick
                    .as_ref()
                    .map(|u| u.email.clone())
                    .or_else(|| {
                        let q = cloud.accounts.member_query.trim();
                        q.contains('@').then(|| q.to_string())
                    });
                if ui.add_enabled(email.is_some(), egui::Button::new("Add")).clicked()
                    && let Some(email) = email
                {
                    cloud.send_then(
                        rpc,
                        CloudRequest::AddTeamMember { remote_id: remote_id.clone(), team_id: team.team_id.clone(), email, role },
                        vec![CloudRequest::ListTeams { remote_id: remote_id.clone() }],
                    );
                    cloud.accounts.member_query.clear();
                    cloud.accounts.member_pick = None;
                }
            });
            // Autocomplete suggestions.
            if !cloud.accounts.member_query.trim().is_empty()
                && cloud.accounts.member_pick.is_none()
                && cloud.user_results_remote == remote_id
            {
                let mut pick = None;
                for u in cloud.user_results.iter().filter(|u| !team.members.iter().any(|m| m.user_id == u.user_id)).take(6) {
                    if ui.push_id(&u.user_id, |ui| ui.selectable_label(false, format!("{}  <{}>", u.display_name, u.email))).inner.clicked() {
                        pick = Some(u.clone());
                    }
                }
                if let Some(u) = pick {
                    cloud.accounts.member_query = u.email.clone();
                    cloud.accounts.member_pick = Some(u);
                }
            }

            ui.add_space(12.0);
            if ui.button(RichText::new("Delete team...").color(util::DANGER)).clicked() {
                cloud.dialog = Some(CloudDialog::ConfirmDeleteTeam {
                    remote_id: remote_id.clone(),
                    team_id: team.team_id.clone(),
                    name: team.name.clone(),
                });
            }
        } else if team.my_role.is_some() {
            ui.add_space(6.0);
            ui.label(RichText::new("Only team admins can add members or change roles.").color(MUTED));
        }
    });
}

#[cfg(test)]
mod tests {
    use inventia_protocol::ClientRequest;

    use super::*;
    use crate::test_ui::UiHarness;

    fn draw(ctx: &egui::Context, cloud: &mut CloudState, rpc: &RpcClientHandle) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ScrollArea::vertical().show(ui, |ui| draw_servers_page(ui, cloud, rpc));
        });
    }

    fn sent_links(rpc: &RpcClientHandle) -> Vec<String> {
        rpc.take_queued()
            .0
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::Cloud(CloudRequest::OpenDocumentLink { link }) => Some(link),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn sign_in_page_opens_a_link_without_signing_in() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.remotes_loaded = true;
        let mut h = UiHarness::new();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Open link without signing in"));

        // Garbage is not sent.
        cloud.accounts.link_input = "https://example.com/doc".into();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Not a document link"));
        h.click_text("Open link without signing in", |ctx| draw(ctx, &mut cloud, &rpc));
        assert!(sent_links(&rpc).is_empty());

        cloud.accounts.link_input = " inventia-link://hub.example:7979/abc123 ".into();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(!h.has_text("Not a document link"));
        h.click_text("Open link without signing in", |ctx| draw(ctx, &mut cloud, &rpc));
        assert_eq!(sent_links(&rpc), vec!["inventia-link://hub.example:7979/abc123".to_string()]);
        assert_eq!(cloud.opening.as_deref(), Some("abc123"));
        assert!(cloud.accounts.link_input.is_empty());
    }

    /// The Create account form shows the shared password rule and refuses a 7-character
    /// password before sending; 8 characters are sent.
    #[test]
    fn create_account_form_applies_the_password_rule_before_sending() {
        use inventia_protocol::cloud::{RemoteConnState, RemoteInfo};
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.remotes_loaded = true;
        cloud.remotes = vec![RemoteInfo {
            remote_id: "r1".into(),
            name: "Hub".into(),
            address: "hub:7979".into(),
            state: RemoteConnState::Connected,
            user: None,
            registration_open: true,
            last_sync_ms: None,
            hub_name: "Hub".into(),
        }];
        cloud.accounts.signin = Some(SignInForm {
            remote_id: "r1".into(),
            register: true,
            email: "new@example.com".into(),
            display_name: "New".into(),
            password: "1234567".into(),
        });
        let registers = |rpc: &RpcClientHandle| {
            rpc.take_queued()
                .0
                .into_iter()
                .filter(|r| matches!(r, ClientRequest::Cloud(CloudRequest::Register { .. })))
                .count()
        };
        // The "Create account" button is the lowest text of that name (the heading is above it).
        let click_create = |h: &mut UiHarness, cloud: &mut CloudState| {
            let pos = h
                .texts_with_rects()
                .into_iter()
                .filter(|(t, _)| t == "Create account")
                .map(|(_, r)| r)
                .max_by(|a, b| a.center().y.total_cmp(&b.center().y))
                .expect("Create account button")
                .center();
            h.click_at(pos, |ctx| draw(ctx, cloud, &rpc));
        };

        let mut h = UiHarness::new();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(h.has_text("At least 8 characters"), "the rule is shown up front");
        assert!(h.has_text("Password must be at least 8 characters"));
        assert_eq!(signin_problem(cloud.accounts.signin.as_ref().unwrap()).as_deref(), Some("Password must be at least 8 characters"));
        click_create(&mut h, &mut cloud);
        assert_eq!(registers(&rpc), 0, "a 7-character password is not sent");

        cloud.accounts.signin.as_mut().unwrap().password = "12345678".into();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(!h.has_text("Password must be at least 8 characters"));
        click_create(&mut h, &mut cloud);
        assert_eq!(registers(&rpc), 1, "8 characters are sent");

        // Signing in to an existing account is not blocked by the new-password rule.
        let login = SignInForm { remote_id: "r1".into(), register: false, email: "a@b.c".into(), display_name: String::new(), password: "x".into() };
        assert_eq!(signin_problem(&login), None);
    }

    fn signed_in_remote(state: inventia_protocol::cloud::RemoteConnState) -> inventia_protocol::cloud::RemoteInfo {
        inventia_protocol::cloud::RemoteInfo {
            remote_id: "r1".into(),
            name: "Hub".into(),
            address: "hub:7979".into(),
            state,
            user: Some(inventia_protocol::cloud::UserInfo {
                user_id: "u1".into(),
                email: "me@example.com".into(),
                display_name: "Me".into(),
                ..Default::default()
            }),
            registration_open: true,
            last_sync_ms: None,
            hub_name: "Hub".into(),
        }
    }

    fn password_changes(rpc: &RpcClientHandle) -> Vec<(String, String)> {
        rpc.take_queued()
            .0
            .into_iter()
            .filter_map(|r| match r {
                ClientRequest::Cloud(CloudRequest::ChangePassword { current_password, new_password, .. }) => {
                    Some((current_password, new_password))
                }
                _ => None,
            })
            .collect()
    }

    /// The lowest text `label` on screen (buttons sit below the headings of the same name).
    fn click_lowest(h: &mut UiHarness, label: &str, cloud: &mut CloudState, rpc: &RpcClientHandle) {
        let pos = h
            .texts_with_rects()
            .into_iter()
            .filter(|(t, _)| t == label)
            .map(|(_, r)| r)
            .max_by(|a, b| a.center().y.total_cmp(&b.center().y))
            .unwrap_or_else(|| panic!("{label} button"))
            .center();
        h.click_at(pos, |ctx| draw(ctx, cloud, rpc));
    }

    /// The Account form sends `ChangePassword` once the new password passes the shared
    /// rule and its confirmation; passwords are cleared after sending.
    #[test]
    fn account_form_sends_a_password_change() {
        use inventia_protocol::cloud::RemoteConnState;
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.remotes_loaded = true;
        cloud.remotes = vec![signed_in_remote(RemoteConnState::SignedIn)];
        let mut h = UiHarness::new();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        h.click_text("Account...", |ctx| draw(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Change password"));
        assert!(cloud.accounts.account.as_ref().is_some_and(|f| !f.forced));

        {
            let f = cloud.accounts.account.as_mut().unwrap();
            f.current_password = "old-password".into();
            f.new_password = "1234567".into();
            f.confirm_password = "1234567".into();
        }
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(h.has_text("New password must be at least 8 characters"));
        click_lowest(&mut h, "Change password", &mut cloud, &rpc);
        assert!(password_changes(&rpc).is_empty(), "a 7-character password is not sent");

        cloud.accounts.account.as_mut().unwrap().new_password = "new-password".into();
        assert_eq!(
            account_form_problem(cloud.accounts.account.as_ref().unwrap()).as_deref(),
            Some("The new passwords do not match")
        );
        cloud.accounts.account.as_mut().unwrap().confirm_password = "new-password".into();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        click_lowest(&mut h, "Change password", &mut cloud, &rpc);
        assert_eq!(password_changes(&rpc), vec![("old-password".to_string(), "new-password".to_string())]);
        assert!(cloud.accounts.account.is_none(), "the form closes after sending");
    }

    /// A temporary-password account gets the form without asking, and it cannot
    /// be cancelled; it closes once the remote is signed in normally.
    #[test]
    fn temporary_password_opens_the_account_form() {
        use inventia_protocol::cloud::RemoteConnState;
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.remotes_loaded = true;
        cloud.remotes = vec![signed_in_remote(RemoteConnState::PasswordChangeRequired)];
        let mut h = UiHarness::new();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Temporary password"));
        assert!(!h.has_text("Cancel"));
        assert!(cloud.accounts.account.as_ref().is_some_and(|f| f.forced));

        cloud.remotes = vec![signed_in_remote(RemoteConnState::SignedIn)];
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(cloud.accounts.account.is_none());
        assert!(!h.has_text("Repeat new password"));
    }

    /// The Account form edits the display name (shared rule, sent as `UpdateProfile`) and
    /// shows the picture controls; picture uploads are checked before sending.
    #[test]
    fn account_form_updates_the_display_name() {
        use inventia_protocol::cloud::{AvatarChange, ProfilePatch, RemoteConnState};
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.remotes_loaded = true;
        cloud.remotes = vec![signed_in_remote(RemoteConnState::SignedIn)];
        let mut h = UiHarness::new();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        h.click_text("Account...", |ctx| draw(ctx, &mut cloud, &rpc));
        assert_eq!(cloud.accounts.account.as_ref().unwrap().display_name, "Me");
        assert!(h.has_text("Choose picture..."));
        assert!(!h.has_text("Remove picture"), "no picture to remove");

        cloud.accounts.account.as_mut().unwrap().display_name = "x".repeat(65);
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Display name must be at most 64 characters"));
        h.click_text("Save name", |ctx| draw(ctx, &mut cloud, &rpc));
        let updates = |rpc: &RpcClientHandle| -> Vec<ProfilePatch> {
            rpc.take_queued()
                .0
                .into_iter()
                .filter_map(|r| match r {
                    ClientRequest::Cloud(CloudRequest::UpdateProfile { patch, .. }) => Some(patch),
                    _ => None,
                })
                .collect()
        };
        assert!(updates(&rpc).is_empty(), "an invalid name is not sent");

        cloud.accounts.account.as_mut().unwrap().display_name = " Alice Liddell ".into();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        h.click_text("Save name", |ctx| draw(ctx, &mut cloud, &rpc));
        assert_eq!(
            updates(&rpc),
            vec![ProfilePatch { display_name: Some("Alice Liddell".into()), avatar: AvatarChange::Keep }]
        );

        // Upload check (the hub checks again and re-encodes).
        assert_eq!(util::avatar_upload_problem(b"\x89PNG\r\n\x1a\nrest"), None);
        assert_eq!(util::avatar_upload_problem(&[0xFF, 0xD8, 0xFF, 0xE0]), None);
        assert!(util::avatar_upload_problem(b"GIF89a").is_some());
        let mut big = vec![0x89, b'P', b'N', b'G'];
        big.resize(inventia_protocol::cloud::MAX_AVATAR_UPLOAD_BYTES + 1, 0);
        assert!(util::avatar_upload_problem(&big).unwrap().contains("larger than 1024 KiB"));
    }

    /// An account with a picture shows it (decoded texture) and offers "Remove picture".
    #[test]
    fn account_picture_is_drawn_and_removable() {
        use inventia_protocol::cloud::{AvatarChange, RemoteConnState};
        let png = {
            let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255]));
            let mut out = std::io::Cursor::new(Vec::new());
            img.write_to(&mut out, image::ImageFormat::Png).unwrap();
            out.into_inner()
        };
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.remotes_loaded = true;
        let mut remote = signed_in_remote(RemoteConnState::SignedIn);
        remote.user.as_mut().unwrap().avatar_png = Some(png.clone());
        cloud.remotes = vec![remote];
        let mut h = UiHarness::new();
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        h.click_text("Account...", |ctx| draw(ctx, &mut cloud, &rpc));
        h.click_text("Remove picture", |ctx| draw(ctx, &mut cloud, &rpc));
        let removed = rpc.take_queued().0.into_iter().any(|r| {
            matches!(r, ClientRequest::Cloud(CloudRequest::UpdateProfile { patch, .. }) if patch.avatar == AvatarChange::Remove)
        });
        assert!(removed);
        let ctx = egui::Context::default();
        assert!(util::avatar_texture(&ctx, &png).is_some());
        assert!(util::avatar_texture(&ctx, b"not a png").is_none());
    }

    /// The temporary password's form comes up on the start page, not only under "Servers".
    #[test]
    fn a_temporary_password_asks_for_a_new_one_anywhere() {
        use inventia_protocol::cloud::RemoteConnState;
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.remotes = vec![signed_in_remote(RemoteConnState::PasswordChangeRequired)];
        cloud.offline_remotes = vec!["r1".into()];
        assert!(!cloud.any_remote_unreachable(), "it is there, it only waits");
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_forced_password_change(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Choose your password") && h.has_text("Repeat new password"));

        cloud.remotes = vec![signed_in_remote(RemoteConnState::SignedIn)];
        h.settle(|ctx| draw_forced_password_change(ctx, &mut cloud, &rpc));
        assert!(!h.has_text("Repeat new password") && cloud.accounts.account.is_none());
    }

    /// A browser page belongs to one server: nothing to add, host or remove.
    #[test]
    fn a_browser_has_no_server_management() {
        use inventia_protocol::cloud::RemoteConnState;
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.in_browser = true;
        cloud.remotes_loaded = true;
        cloud.remotes = vec![signed_in_remote(RemoteConnState::SignedIn)];
        let mut h = UiHarness::with_size(1000.0, 1600.0);
        h.settle(|ctx| draw(ctx, &mut cloud, &rpc));
        for gone in ["Add a server", "Host a server", "Remove"] {
            assert!(!h.has_text(gone), "{gone}");
        }
        h.click_text("Sign out", |ctx| draw(ctx, &mut cloud, &rpc));
        assert!(rpc.take_queued().0.is_empty(), "the page's connection ends, the server is not asked");
    }
}
