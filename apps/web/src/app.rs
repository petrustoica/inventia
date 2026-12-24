//! The browser UI (wasm32 only): sign-in, document list, document view.
//!
//! One `WebApp` per browser tab (each tab loads its own wasm instance): its own gateway
//! connection, its own node registration, its own open document. The session token is kept in
//! `sessionStorage` (this tab, survives reloads); "Keep me signed in" also puts it in
//! `localStorage` so new tabs of this browser resume without the password.

#![forbid(unsafe_code)]

use std::sync::Arc;

use eframe::egui_wgpu::RenderState;
use egui::{Align, Color32, Layout, RichText};
use inventia_client_core::mesh_store;
use inventia_client_core::rpc::NetEvent;
use inventia_protocol::cloud::{
    CloudRequest, CloudResponse, DocFilter, DocScope, DocumentInfo, OpenTarget, RemoteConnState, RemoteId, UserInfo,
};
use inventia_protocol::drawing::StudioTabKind;
use inventia_protocol::gateway::{DEFAULT_GATEWAY_PORT, GatewayAuth};
use inventia_protocol::{ClientRequest, DocumentSnapshot, ServerResponse};

use crate::client::{GatewayClient, SessionEvent};
use crate::viewport::Viewport;
use crate::wire::Phase;
use crate::ws::{BrowserSocket, Inbox, SocketEvent};

const TOKEN_KEY: &str = "inventia.gateway.token";
const GATEWAY_URL_KEY: &str = "inventia.gateway.url";

struct Connection {
    client: GatewayClient<BrowserSocket>,
    inbox: Inbox,
}

struct OpenDoc {
    info: DocumentInfo,
    read_only: bool,
    snapshot: Option<Box<DocumentSnapshot>>,
}

pub struct WebApp {
    render_state: Option<RenderState>,
    gateway_url: String,
    email: String,
    password: String,
    remember: bool,
    conn: Option<Connection>,
    user: Option<UserInfo>,
    remote_id: Option<RemoteId>,
    must_change_password: bool,
    new_password: String,
    new_password_again: String,
    message: Option<(String, bool)>,
    docs: Vec<DocumentInfo>,
    docs_loading: bool,
    doc_scope: DocScope,
    doc_search: String,
    open_doc: Option<OpenDoc>,
    viewport: Option<Viewport>,
}

// ---------------------------------------------------------------------------------------------
// Browser storage
// ---------------------------------------------------------------------------------------------

fn session_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok()?
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

fn stored_token() -> Option<String> {
    let get = |s: Option<web_sys::Storage>| s.and_then(|s| s.get_item(TOKEN_KEY).ok().flatten()).filter(|t| !t.is_empty());
    get(session_storage()).or_else(|| get(local_storage()))
}

fn store_token(token: &str, remember: bool) {
    if let Some(s) = session_storage() {
        let _ = s.set_item(TOKEN_KEY, token);
    }
    if remember && let Some(s) = local_storage() {
        let _ = s.set_item(TOKEN_KEY, token);
    }
}

fn forget_token() {
    for s in [session_storage(), local_storage()].into_iter().flatten() {
        let _ = s.remove_item(TOKEN_KEY);
    }
}

/// `?gateway=wss://host:port/` > the last URL used in this browser > `wss://<page host>:7880/`
/// (`ws://` when the page itself is plain http, i.e. served from this machine).
fn default_gateway_url() -> String {
    let Some(window) = web_sys::window() else { return format!("ws://127.0.0.1:{DEFAULT_GATEWAY_PORT}/") };
    let location = window.location();
    if let Ok(search) = location.search()
        && let Some(v) = search.trim_start_matches('?').split('&').find_map(|kv| kv.strip_prefix("gateway="))
        && let Ok(decoded) = js_sys::decode_uri_component(v)
        && let Some(url) = decoded.as_string()
        && !url.is_empty()
    {
        return url;
    }
    if let Some(url) = local_storage().and_then(|s| s.get_item(GATEWAY_URL_KEY).ok().flatten()).filter(|u| !u.is_empty()) {
        return url;
    }
    let secure = location.protocol().map(|p| p == "https:").unwrap_or(true);
    let host = location.hostname().ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "127.0.0.1".into());
    format!("{}://{host}:{DEFAULT_GATEWAY_PORT}/", if secure { "wss" } else { "ws" })
}

fn all_docs_filter(scope: DocScope, search: &str) -> DocFilter {
    DocFilter { scope, search: search.trim().to_string(), remote_id: None }
}

impl WebApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut app = Self {
            render_state: cc.wgpu_render_state.clone(),
            gateway_url: default_gateway_url(),
            email: String::new(),
            password: String::new(),
            remember: false,
            conn: None,
            user: None,
            remote_id: None,
            must_change_password: false,
            new_password: String::new(),
            new_password_again: String::new(),
            message: None,
            docs: Vec::new(),
            docs_loading: false,
            doc_scope: DocScope::Recent,
            doc_search: String::new(),
            open_doc: None,
            viewport: None,
        };
        if app.render_state.is_none() {
            app.message = Some(("This browser offers neither WebGPU nor WebGL2: the 3D view is unavailable.".into(), true));
        }
        if let Some(token) = stored_token() {
            app.connect(&cc.egui_ctx, GatewayAuth::Token { token });
        }
        app
    }

    fn signed_in(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| matches!(c.client.phase(), Phase::SignedIn { .. }))
    }

    fn send(&mut self, req: ClientRequest) {
        if let Some(c) = &mut self.conn {
            c.client.rpc().send(req);
            c.client.flush();
        }
    }

    fn connect(&mut self, ctx: &egui::Context, auth: GatewayAuth) {
        self.close_document_locally();
        self.conn = None;
        let url = self.gateway_url.trim().to_string();
        if let Some(s) = local_storage() {
            let _ = s.set_item(GATEWAY_URL_KEY, &url);
        }
        let wake_ctx = ctx.clone();
        match BrowserSocket::open(&url, move || wake_ctx.request_repaint()) {
            Ok((socket, inbox)) => {
                let client = GatewayClient::new(socket, url, auth);
                let waker_ctx = ctx.clone();
                client.rpc().set_waker(Arc::new(move || waker_ctx.request_repaint()));
                self.conn = Some(Connection { client, inbox });
                self.message = None;
            }
            Err(e) => self.message = Some((format!("Cannot open {url}: {e}"), true)),
        }
    }

    fn sign_out(&mut self) {
        forget_token();
        if let Some(c) = &mut self.conn {
            c.client.sign_out();
        }
        self.conn = None;
        self.user = None;
        self.docs.clear();
        self.close_document_locally();
    }

    fn close_document_locally(&mut self) {
        self.open_doc = None;
        if let (Some(vp), Some(rs)) = (self.viewport.take(), &self.render_state) {
            vp.destroy(rs);
        }
    }

    fn refresh_documents(&mut self) {
        self.docs_loading = true;
        let filter = all_docs_filter(self.doc_scope.clone(), &self.doc_search);
        self.send(ClientRequest::Cloud(CloudRequest::ListDocuments { filter }));
    }

    // -----------------------------------------------------------------------------------------
    // Network pump (once per frame)
    // -----------------------------------------------------------------------------------------

    fn pump(&mut self) {
        let Some(conn) = &mut self.conn else { return };
        let events: Vec<SocketEvent> = conn.inbox.borrow_mut().drain(..).collect();
        for ev in events {
            match ev {
                SocketEvent::Open => conn.client.on_open(),
                SocketEvent::Binary(bytes) => conn.client.on_binary(&bytes),
                SocketEvent::Text => conn.client.on_text(),
                SocketEvent::Closed(reason) => conn.client.on_closed(reason),
            }
        }
        for ev in conn.client.take_session_events() {
            match ev {
                SessionEvent::SignedIn { token, user } => {
                    store_token(&token, self.remember);
                    self.password.clear();
                    self.email = user.email.clone();
                    self.must_change_password = user.must_change_password;
                    self.user = Some(user);
                }
                SessionEvent::Failed { error, token_refused } => {
                    if token_refused {
                        forget_token();
                    }
                    self.message = Some((error, true));
                }
            }
        }
        conn.client.flush();
        let mut net = Vec::new();
        while let Some(ev) = conn.client.rpc().try_recv() {
            net.push(ev);
        }
        for ev in net {
            self.on_net_event(ev);
        }
        // Responses may have queued requests (missing meshes).
        if let Some(conn) = &mut self.conn {
            conn.client.flush();
        }
    }

    fn on_net_event(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::Connected { .. } => {
                self.send(ClientRequest::Cloud(CloudRequest::ListRemotes));
                self.refresh_documents();
            }
            NetEvent::Disconnected { reason } => {
                self.close_document_locally();
                self.message = Some((format!("Connection lost: {reason}"), true));
            }
            NetEvent::Response(resp) => self.on_response(resp),
            // Desktop-only (remote node sign-in through the core); the gateway handshake is ours.
            NetEvent::SignInRequired { .. } | NetEvent::NodeSignedIn { .. } => {}
        }
    }

    fn on_response(&mut self, resp: ServerResponse) {
        match resp {
            ServerResponse::Snapshot(snap) => {
                if let Some(doc) = &mut self.open_doc {
                    let tab_changed = doc.snapshot.as_ref().is_none_or(|s| s.active_tab_id != snap.active_tab_id);
                    doc.snapshot = Some(snap);
                    if let Some(vp) = &mut self.viewport {
                        vp.on_snapshot_replaced();
                        if tab_changed {
                            vp.request_fit();
                        }
                    }
                }
            }
            ServerResponse::Meshes { meshes } => {
                if let Some(snap) = self.open_doc.as_mut().and_then(|d| d.snapshot.as_mut())
                    && mesh_store::patch_stubs(snap, &meshes)
                    && let Some(vp) = &mut self.viewport
                {
                    vp.on_snapshot_replaced();
                }
            }
            ServerResponse::InstancePosesUpdated { tab_id, poses, .. } => {
                if let Some(snap) = self.open_doc.as_mut().and_then(|d| d.snapshot.as_mut())
                    && mesh_store::apply_instance_poses(snap, tab_id, &poses)
                    && let Some(vp) = &mut self.viewport
                {
                    vp.on_snapshot_replaced();
                }
            }
            ServerResponse::PartAppearanceUpdated { parts, .. } => {
                if let Some(snap) = self.open_doc.as_mut().and_then(|d| d.snapshot.as_mut()) {
                    for a in parts {
                        if let Some(p) = snap.parts.iter_mut().find(|p| p.part_id == a.part_id) {
                            p.color_rgba = a.color_rgba;
                            p.transparent = a.transparent;
                            p.visible = a.visible;
                            p.name = a.name;
                        }
                    }
                    if let Some(vp) = &mut self.viewport {
                        vp.on_snapshot_replaced();
                    }
                }
            }
            ServerResponse::Error { message } => self.message = Some((message, true)),
            ServerResponse::Cloud(c) => self.on_cloud(c),
            _ => {}
        }
    }

    fn on_cloud(&mut self, resp: CloudResponse) {
        match resp {
            CloudResponse::Remotes(remotes) => {
                if let Some(r) = remotes.first() {
                    self.remote_id = Some(r.remote_id.clone());
                    self.must_change_password = r.state == RemoteConnState::PasswordChangeRequired;
                }
            }
            CloudResponse::Documents { docs, .. } => {
                self.docs = docs;
                self.docs_loading = false;
            }
            CloudResponse::DocumentOpened { info, read_only, .. } => {
                if let Some(c) = &self.conn {
                    c.client.rpc().set_view_only(read_only);
                }
                self.close_document_locally();
                self.open_doc = Some(OpenDoc { info, read_only, snapshot: None });
                if let Some(rs) = &self.render_state {
                    self.viewport = Some(Viewport::new(rs));
                }
                self.send(ClientRequest::GetSnapshot);
            }
            CloudResponse::DocumentClosed => self.close_document_locally(),
            CloudResponse::DocumentChanged(info) => {
                if let Some(doc) = &mut self.open_doc
                    && doc.info.doc_id == info.doc_id
                {
                    doc.info = info.clone();
                }
                if let Some(d) = self.docs.iter_mut().find(|d| d.doc_id == info.doc_id) {
                    *d = info;
                }
            }
            CloudResponse::Ack { message } => self.message = Some((message, false)),
            CloudResponse::Error { message } => {
                self.docs_loading = false;
                self.message = Some((message, true));
            }
            _ => {}
        }
    }

    // -----------------------------------------------------------------------------------------
    // Screens
    // -----------------------------------------------------------------------------------------

    fn message_bar(&mut self, ui: &mut egui::Ui) {
        if let Some((text, is_error)) = &self.message {
            let color = if *is_error { Color32::from_rgb(230, 110, 100) } else { Color32::from_rgb(120, 200, 140) };
            let mut dismiss = false;
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(color, text);
                dismiss = ui.small_button("x").clicked();
            });
            if dismiss {
                self.message = None;
            }
        }
    }

    fn sign_in_screen(&mut self, ctx: &egui::Context) {
        let connecting = self.conn.as_ref().map(|c| c.client.phase().clone()).filter(|p| !matches!(p, Phase::Ended { .. }));
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(48.0);
                ui.heading("Inventia");
                ui.label("Sign in with your hub account");
                ui.horizontal(|ui| {
                    ui.weak(inventia_protocol::APP_VERSION_LABEL);
                    ui.hyperlink_to("Source code (AGPL)", inventia_protocol::SOURCE_URL);
                });
                ui.add_space(16.0);
            });
            ui.allocate_ui_with_layout(egui::vec2(360.0, 0.0).min(ui.available_size()), Layout::top_down(Align::Min), |ui| {
                egui::Grid::new("sign_in").num_columns(2).spacing([8.0, 8.0]).show(ui, |ui| {
                    ui.label("Server");
                    ui.add(egui::TextEdit::singleline(&mut self.gateway_url).hint_text("wss://hub.example.com:7880/"));
                    ui.end_row();
                    ui.label("Email");
                    ui.add(egui::TextEdit::singleline(&mut self.email));
                    ui.end_row();
                    ui.label("Password");
                    let pw = ui.add(egui::TextEdit::singleline(&mut self.password).password(true));
                    ui.end_row();
                    if pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) && connecting.is_none() {
                        self.submit_sign_in(ctx);
                    }
                });
                ui.checkbox(&mut self.remember, "Keep me signed in on this browser (new tabs sign in without the password)");
                ui.add_space(8.0);
                match &connecting {
                    Some(phase) => {
                        let what = match phase {
                            Phase::Connecting => "Connecting...",
                            Phase::CheckingVersion => "Checking the server version...",
                            _ => "Signing in...",
                        };
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(what);
                        });
                    }
                    None => {
                        let ready = !self.email.trim().is_empty() && !self.password.is_empty() && !self.gateway_url.trim().is_empty();
                        if ui.add_enabled(ready, egui::Button::new("Sign in")).clicked() {
                            self.submit_sign_in(ctx);
                        }
                        if let Some(token) = stored_token()
                            && ui.button("Resume the saved session").clicked()
                        {
                            self.connect(ctx, GatewayAuth::Token { token });
                        }
                    }
                }
                ui.add_space(8.0);
                self.message_bar(ui);
            });
        });
    }

    fn submit_sign_in(&mut self, ctx: &egui::Context) {
        let auth = GatewayAuth::Password { email: self.email.trim().to_string(), password: self.password.clone() };
        self.password.clear();
        self.connect(ctx, auth);
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Inventia");
                ui.separator();
                if let Some(doc) = &self.open_doc {
                    ui.label(&doc.info.name);
                    if doc.read_only {
                        ui.label(RichText::new("view only").color(Color32::from_rgb(230, 180, 90)));
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Sign out").clicked() {
                        self.sign_out();
                    }
                    if let Some(u) = &self.user {
                        let name = if u.display_name.is_empty() { &u.email } else { &u.display_name };
                        ui.label(name.as_str());
                    }
                });
            });
            self.message_bar(ui);
        });
    }

    fn change_password_screen(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Choose a new password");
            ui.label("Your account has a temporary password. Choose your own before you continue.");
            egui::Grid::new("change_pw").num_columns(2).show(ui, |ui| {
                ui.label("Temporary password");
                ui.add(egui::TextEdit::singleline(&mut self.password).password(true));
                ui.end_row();
                ui.label("New password");
                ui.add(egui::TextEdit::singleline(&mut self.new_password).password(true));
                ui.end_row();
                ui.label("Repeat");
                ui.add(egui::TextEdit::singleline(&mut self.new_password_again).password(true));
                ui.end_row();
            });
            let ok = !self.password.is_empty() && !self.new_password.is_empty() && self.new_password == self.new_password_again;
            if ui.add_enabled(ok && self.remote_id.is_some(), egui::Button::new("Change password")).clicked()
                && let Some(remote_id) = self.remote_id.clone()
            {
                let req = CloudRequest::ChangePassword {
                    remote_id,
                    current_password: std::mem::take(&mut self.password),
                    new_password: std::mem::take(&mut self.new_password),
                };
                self.new_password_again.clear();
                self.send(ClientRequest::Cloud(req));
                // The node answers with `Remotes` (state no longer PasswordChangeRequired) or an error.
                self.send(ClientRequest::Cloud(CloudRequest::ListRemotes));
            }
        });
    }

    fn documents_screen(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Documents");
                let mut changed = false;
                for (scope, label) in [(DocScope::Recent, "Recent"), (DocScope::Mine, "Mine"), (DocScope::SharedWithMe, "Shared with me"), (DocScope::Public, "Public"), (DocScope::All, "All")] {
                    changed |= ui.selectable_value(&mut self.doc_scope, scope, label).changed();
                }
                let search = ui.add(egui::TextEdit::singleline(&mut self.doc_search).hint_text("Search").desired_width(180.0));
                changed |= search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Refresh").clicked() || changed {
                    self.refresh_documents();
                }
                if self.docs_loading {
                    ui.spinner();
                }
            });
            ui.separator();
            if self.docs.is_empty() && !self.docs_loading {
                ui.label("No documents here. Documents are created in the desktop app (or shared with you).");
            }
            let mut open = None;
            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Grid::new("docs").striped(true).num_columns(4).spacing([16.0, 6.0]).show(ui, |ui| {
                    ui.strong("Name");
                    ui.strong("Owner");
                    ui.strong("Modified by");
                    ui.label("");
                    ui.end_row();
                    for d in self.docs.iter().filter(|d| !d.trashed) {
                        ui.label(&d.name).on_hover_text(&d.description);
                        let owner = match &d.owner {
                            inventia_protocol::cloud::DocOwner::User { email, .. } => email.as_str(),
                            inventia_protocol::cloud::DocOwner::Team { name, .. } => name.as_str(),
                        };
                        ui.label(owner);
                        ui.label(&d.modified_by);
                        if ui.button("Open").clicked() {
                            open = Some(d.clone());
                        }
                        ui.end_row();
                    }
                });
            });
            if let Some(d) = open {
                self.send(ClientRequest::Cloud(CloudRequest::OpenDocument {
                    doc_id: d.doc_id.clone(),
                    target: OpenTarget::Branch(d.default_branch.clone()),
                }));
            }
        });
    }

    fn document_screen(&mut self, ctx: &egui::Context) {
        let mut select_tab = None;
        let mut close = false;
        let mut fit = false;
        let mut toggle_ortho = false;
        egui::SidePanel::left("doc_side").resizable(true).default_width(220.0).show(ctx, |ui| {
            if ui.button("< Documents").clicked() {
                close = true;
            }
            ui.separator();
            let Some(snap) = self.open_doc.as_ref().and_then(|d| d.snapshot.as_ref()) else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading the document...");
                });
                return;
            };
            ui.strong("Tabs");
            for t in &snap.tabs {
                let kind = match t.kind {
                    StudioTabKind::PartStudio => "Part Studio",
                    StudioTabKind::Assembly => "Assembly",
                    StudioTabKind::Drawing => "Drawing",
                    StudioTabKind::Simulation => "Simulation",
                };
                if ui.selectable_label(t.id == snap.active_tab_id, format!("{} ({kind})", t.name)).clicked() && t.id != snap.active_tab_id {
                    select_tab = Some(t.id);
                }
            }
            ui.separator();
            ui.horizontal(|ui| {
                fit = ui.button("Fit").clicked();
                let ortho = self.viewport.as_ref().is_some_and(|v| v.camera.orthographic);
                toggle_ortho = ui.selectable_label(!ortho, "Perspective").clicked();
            });
            ui.separator();
            if snap.assembly_instances.is_empty() {
                ui.strong(format!("Parts ({})", snap.parts.len()));
                egui::ScrollArea::vertical().id_salt("parts").show(ui, |ui| {
                    for p in &snap.parts {
                        let text = if p.visible { RichText::new(&p.name) } else { RichText::new(&p.name).weak() };
                        ui.label(text);
                    }
                });
            } else {
                ui.strong(format!("Instances ({})", snap.assembly_instances.len()));
                egui::ScrollArea::vertical().id_salt("instances").show(ui, |ui| {
                    for i in &snap.assembly_instances {
                        let text = if i.visible { RichText::new(&i.name) } else { RichText::new(&i.name).weak() };
                        ui.label(text);
                    }
                });
            }
            if let Some(err) = &snap.last_error {
                ui.separator();
                ui.colored_label(Color32::from_rgb(230, 110, 100), err);
            }
            ui.separator();
            ui.small("Viewing only: editing tools are not in the browser app yet. Drag to orbit, Shift / middle drag to pan, wheel to zoom, double-click to fit.");
        });
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
            let (Some(rs), Some(vp)) = (&self.render_state, &mut self.viewport) else {
                ui.centered_and_justified(|ui| ui.label("No 3D view: this browser has neither WebGPU nor WebGL2."));
                return;
            };
            if fit {
                vp.request_fit();
            }
            if toggle_ortho {
                vp.camera.orthographic = !vp.camera.orthographic;
            }
            match self.open_doc.as_ref().and_then(|d| d.snapshot.as_deref()) {
                Some(snap) if matches!(snap.tabs.iter().find(|t| t.id == snap.active_tab_id).map(|t| t.kind), Some(StudioTabKind::Drawing)) => {
                    ui.centered_and_justified(|ui| ui.label("Drawings are not shown in the browser app yet."));
                }
                Some(snap) => vp.show(ui, rs, snap),
                None => {}
            }
        });
        if let Some(tab_id) = select_tab {
            self.send(ClientRequest::SelectTab { tab_id });
        }
        if close {
            self.send(ClientRequest::Cloud(CloudRequest::CloseDocument));
            self.close_document_locally();
            self.refresh_documents();
        }
    }
}

impl eframe::App for WebApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pump();
        if !self.signed_in() {
            if self.user.is_some() && self.conn.as_ref().is_none_or(|c| matches!(c.client.phase(), Phase::Ended { .. })) {
                // Lost after sign-in: back to the sign-in screen (the saved token can resume).
                self.user = None;
                self.docs.clear();
                self.close_document_locally();
            }
            self.sign_in_screen(ctx);
            return;
        }
        self.top_bar(ctx);
        if self.must_change_password {
            self.change_password_screen(ctx);
        } else if self.open_doc.is_some() {
            self.document_screen(ctx);
        } else {
            self.documents_screen(ctx);
        }
        // Keep the queue moving for anything the UI sent this frame.
        if let Some(c) = &mut self.conn {
            c.client.flush();
        }
    }
}
