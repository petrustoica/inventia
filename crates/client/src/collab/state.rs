#![forbid(unsafe_code)]

//! Client-side cache of everything the local node told us about remotes, accounts, teams,
//! documents and version control, plus the UI state of the collaboration screens.
//!
//! All node replies arrive through [`CloudState::apply_cloud_response`] (called from
//! `drain_network`). Requests go out through the helpers below, which set loading flags.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use inventia_protocol::cloud::{
    CloudRequest, CloudResponse, DocFilter, DocId, DocOwner, DocScope, DocSyncState, DocumentInfo,
    DocumentLink, DocumentOutline, DocumentPatch, MergeItemKey, MergePreview, MergeSide, OpenTarget, Permissions,
    PresenceInfo, ReferenceUpdate, RemoteConnState, RemoteId, RemoteInfo, ShareEntry, ShareRole,
    TeamId, TeamInfo, TeamRole, UserInfo, VersionInfo, DEFAULT_HUB_PORT, LOCAL_REMOTE_ID,
};
use inventia_protocol::{ClientRequest, DocumentSnapshot, HistoryEntry};

use crate::rpc::RpcClientHandle;
use web_time::Instant;

pub const HISTORY_PAGE: u32 = 60;
pub const SEARCH_DEBOUNCE: Duration = Duration::from_millis(300);

// ---------------------------------------------------------------------------------------------
// Toasts & effects
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub text: String,
    pub created: Instant,
    pub repeat: u32,
    /// A link shown under the text ("Download"); such a toast stays until clicked.
    pub link: Option<String>,
}

/// Things the app shell (main.rs) must do in response to node messages.
#[derive(Clone, Debug)]
pub enum CloudEffect {
    /// A document workspace is bound to this connection: leave the home screen.
    EnterWorkspace { name: String, doc_changed: bool },
    /// The workspace was closed by the node.
    DocumentClosed,
    /// Move the camera to a followed collaborator's viewport.
    FollowCamera(Box<PresenceInfo>),
}

// ---------------------------------------------------------------------------------------------
// UI sub-states
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HomeNav {
    Docs(DocScope),
    Servers,
    Teams,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocView {
    Grid,
    List,
}

pub struct HomeUi {
    pub nav: HomeNav,
    /// Remote of the team selected in the nav (team ids are per hub).
    pub team_remote: Option<RemoteId>,
    pub search: String,
    pub search_dirty_at: Option<Instant>,
    /// `None` = all servers + local.
    pub remote_filter: Option<RemoteId>,
    pub view: DocView,
    pub selected_doc: Option<DocId>,
    pub needs_refresh: bool,
}

impl Default for HomeUi {
    fn default() -> Self {
        Self {
            nav: HomeNav::Docs(DocScope::Recent),
            team_remote: None,
            search: String::new(),
            search_dirty_at: None,
            remote_filter: None,
            view: DocView::Grid,
            selected_doc: None,
            needs_refresh: true,
        }
    }
}

/// Where a new / copied / moved document should live.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocLocation {
    Local,
    Remote { remote_id: RemoteId },
    Team { remote_id: RemoteId, team_id: TeamId, team_name: String },
}

impl DocLocation {
    pub fn remote_id(&self) -> RemoteId {
        match self {
            DocLocation::Local => LOCAL_REMOTE_ID.to_string(),
            DocLocation::Remote { remote_id } | DocLocation::Team { remote_id, .. } => remote_id.clone(),
        }
    }

    pub fn owner(&self, cloud: &CloudState) -> Option<DocOwner> {
        match self {
            DocLocation::Local => None,
            DocLocation::Remote { remote_id } => cloud
                .remote_user(remote_id)
                .map(|u| DocOwner::User { user_id: u.user_id.clone(), email: u.email.clone() }),
            DocLocation::Team { team_id, team_name, .. } => {
                Some(DocOwner::Team { team_id: team_id.clone(), name: team_name.clone() })
            }
        }
    }
}

pub struct NewDocDialog {
    pub name: String,
    pub location: DocLocation,
    /// Engine request sent right after the new document is opened (demo, STEP import).
    pub post_open: Option<ClientRequest>,
    pub focus_once: bool,
}

#[derive(Clone, Debug)]
pub enum NamePromptKind {
    CreateVersionAt { entry_id: Option<u64> },
    BranchFrom { entry_id: Option<u64> },
}

/// Single small modal used across the collaboration screens.
pub enum CloudDialog {
    Rename { doc: DocumentInfo, name: String },
    Copy { doc: DocumentInfo, name: String, location: DocLocation },
    MoveToServer { doc: DocumentInfo, location: Option<DocLocation> },
    ConfirmPurge { doc: DocumentInfo },
    OpenVersion { doc: DocumentInfo },
    ConfirmRemoveRemote { remote_id: RemoteId, name: String },
    ConfirmDeleteTeam { remote_id: RemoteId, team_id: TeamId, name: String },
    ConfirmDeleteBranch { branch: String },
    ConfirmRestore { entry_id: u64, label: String },
    NamePrompt { kind: NamePromptKind, name: String, description: String },
}

pub struct ShareDialog {
    pub doc: DocumentInfo,
    pub query: String,
    pub query_dirty_at: Option<Instant>,
    pub add_role: ShareRole,
    pub picked: Option<inventia_protocol::cloud::Principal>,
    pub public_role: ShareRole,
}

pub struct SignInForm {
    pub remote_id: RemoteId,
    pub register: bool,
    pub email: String,
    pub display_name: String,
    /// Never persisted or logged; cleared as soon as the request is sent.
    pub password: String,
}

/// "Account" form of a signed-in server account (profile name / picture, password change). Passwords are never
/// persisted or logged and are cleared as soon as the request is sent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountForm {
    pub remote_id: RemoteId,
    /// Opened because the account has a temporary password (`PasswordChangeRequired`); closes
    /// itself once the remote leaves that state.
    pub forced: bool,
    pub current_password: String,
    pub new_password: String,
    pub confirm_password: String,
    /// Display-name field of the profile section (filled from the account when opened).
    pub display_name: String,
    /// Last problem with a chosen picture (shown under the profile section).
    pub picture_error: Option<String>,
}

pub struct AccountsUi {
    /// "Open a document link" field on the Servers & accounts page.
    pub link_input: String,
    pub add_name: String,
    pub add_address: String,
    pub signin: Option<SignInForm>,
    pub account: Option<AccountForm>,
    pub hub_port: u16,
    pub hub_lan: bool,
    pub teams_remote: Option<RemoteId>,
    pub selected_team: Option<TeamId>,
    pub new_team_name: String,
    pub new_team_desc: String,
    pub edit_team: Option<(TeamId, String, String)>,
    pub member_query: String,
    pub member_query_dirty_at: Option<Instant>,
    pub member_role: TeamRole,
    pub member_pick: Option<UserInfo>,
}

impl Default for AccountsUi {
    fn default() -> Self {
        Self {
            link_input: String::new(),
            add_name: String::new(),
            add_address: String::new(),
            signin: None,
            account: None,
            hub_port: DEFAULT_HUB_PORT,
            hub_lan: true,
            teams_remote: None,
            selected_team: None,
            new_team_name: String::new(),
            new_team_desc: String::new(),
            edit_team: None,
            member_query: String::new(),
            member_query_dirty_at: None,
            member_role: TeamRole::Member,
            member_pick: None,
        }
    }
}

#[derive(Default)]
pub struct VersionUi {
    pub new_branch: String,
    pub branch_from_selected: bool,
    pub selected_entry: Option<u64>,
    pub version_name: String,
    pub version_desc: String,
}

pub struct MergeDialog {
    pub source: String,
    pub target: String,
    pub awaiting: bool,
    pub resolutions: HashMap<MergeItemKey, MergeSide>,
}

#[derive(Default)]
pub struct HistoryState {
    pub branch: String,
    pub entries: Vec<HistoryEntry>,
    pub has_more: bool,
    pub loading: bool,
    pub appending: bool,
    pub loaded_for: Option<(DocId, String)>,
}

// ---------------------------------------------------------------------------------------------
// The state
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct CloudState {
    pub remotes: Vec<RemoteInfo>,
    pub remotes_loaded: bool,
    /// Why the client has no link to its node (set by the app on `Disconnected`, cleared on
    /// connect): shown instead of an endless "Loading servers..." spinner.
    pub node_link_error: Option<String>,
    /// The interface runs in a browser: everything lives on the one server it is signed in to,
    /// nothing on "this computer".
    pub in_browser: bool,
    pub teams: HashMap<RemoteId, Vec<TeamInfo>>,
    teams_requested: HashSet<RemoteId>,
    pub user_results: Vec<UserInfo>,
    pub user_results_remote: RemoteId,

    pub docs: Vec<DocumentInfo>,
    pub docs_filter: Option<DocFilter>,
    pub docs_loading: bool,
    pub docs_loaded: bool,
    pub offline_remotes: Vec<RemoteId>,
    pub picker_docs: Vec<DocumentInfo>,
    pub picker_filter: Option<DocFilter>,
    pub picker_loading: bool,

    pub open_doc: Option<DocumentInfo>,
    pub open_target: Option<OpenTarget>,
    pub open_read_only: bool,
    pub opening: Option<DocId>,
    /// Next DocumentOpened is a re-bind after reconnect: do not switch screens.
    silent_rebind: bool,
    open_on_create: bool,
    post_open: Option<ClientRequest>,

    pub shares: HashMap<DocId, (DocOwner, Vec<ShareEntry>)>,
    pub history: HistoryState,
    pub versions: Vec<VersionInfo>,
    pub merge_preview: Option<MergePreview>,
    pub outline: Option<DocumentOutline>,
    pub outline_loading: bool,
    /// Every outline received, by (document, evaluated commit): configuration editors of
    /// linked instances read source inputs from here.
    pub outline_cache: HashMap<(DocId, String), DocumentOutline>,
    /// Latest outline received per document (live-linked references).
    pub outline_latest: HashMap<DocId, DocumentOutline>,
    /// Documents with an outstanding [`CloudState::request_outline_quiet`].
    pub outline_pending: HashSet<DocId>,
    pub reference_updates: Vec<ReferenceUpdate>,
    pub presence: Vec<PresenceInfo>,
    pub following: Option<String>,
    pub sync_state: Option<DocSyncState>,
    pub sync_remote: Option<RemoteInfo>,

    pub toasts: Vec<Toast>,
    next_toast_id: u64,
    pub effects: Vec<CloudEffect>,
    pending_refresh: Vec<CloudRequest>,
    /// Documents sent to the trash whose reply is outstanding: (id, name). The "Moved ... to
    /// the trash" toast waits for the node's `DocumentChanged`.
    pending_trash: Vec<(DocId, String)>,

    // UI
    pub home: HomeUi,
    pub accounts: AccountsUi,
    pub accounts_window_open: bool,
    pub accounts_window_teams: bool,
    pub new_doc: Option<NewDocDialog>,
    pub dialog: Option<CloudDialog>,
    pub share: Option<ShareDialog>,
    pub version_panel_open: bool,
    pub version_ui: VersionUi,
    pub merge: Option<MergeDialog>,
    /// Sign-in form for a node on another computer (`node_sign_in.rs`).
    pub node_sign_in: Option<super::node_sign_in::NodeSignInForm>,
    last_history_head: Option<(String, Option<u64>, usize)>,
}

impl CloudState {
    pub fn new() -> Self {
        Self::default()
    }

    // ----------------------------------------------------------------------------- queries

    pub fn remote(&self, remote_id: &str) -> Option<&RemoteInfo> {
        self.remotes.iter().find(|r| r.remote_id == remote_id)
    }

    pub fn remote_name(&self, remote_id: &str) -> String {
        if remote_id == LOCAL_REMOTE_ID {
            return "This computer".to_string();
        }
        self.remote(remote_id)
            .map(|r| if r.name.is_empty() { r.address.clone() } else { r.name.clone() })
            .unwrap_or_else(|| remote_id.to_string())
    }

    pub fn remote_online(&self, remote_id: &str) -> bool {
        remote_id == LOCAL_REMOTE_ID
            || self.remote(remote_id).is_some_and(|r| r.state == RemoteConnState::SignedIn)
    }

    pub fn remote_user(&self, remote_id: &str) -> Option<&UserInfo> {
        self.remote(remote_id).and_then(|r| r.user.as_ref())
    }

    /// Remotes signed in right now (a cached profile of an offline / signed-out hub is
    /// not an account to act with). Gates "Move to server", new-document locations, teams.
    pub fn account_remotes(&self) -> impl Iterator<Item = &RemoteInfo> {
        self.remotes.iter().filter(|r| r.user.is_some() && r.state == RemoteConnState::SignedIn)
    }

    /// Remotes with a cached account profile, signed in or not (display only, e.g. labels).
    pub fn cached_accounts(&self) -> impl Iterator<Item = &RemoteInfo> {
        self.remotes.iter().filter(|r| r.user.is_some())
    }

    pub fn first_account_remote(&self) -> Option<RemoteId> {
        self.account_remotes().next().map(|r| r.remote_id.clone())
    }

    pub fn any_remote_unreachable(&self) -> bool {
        // A server waiting for a new password answers no lists, but it is there.
        let waits = |id: &RemoteId| self.remotes.iter().any(|r| &r.remote_id == id && r.state == RemoteConnState::PasswordChangeRequired);
        self.offline_remotes.iter().any(|id| !waits(id))
            || self.remotes.iter().any(|r| {
                r.user.is_some() && matches!(r.state, RemoteConnState::Unreachable { .. } | RemoteConnState::Disconnected)
            })
    }

    /// All teams across hubs: (remote_id, team).
    pub fn all_teams(&self) -> Vec<(&RemoteId, &TeamInfo)> {
        let mut out = Vec::new();
        for r in &self.remotes {
            if let Some(ts) = self.teams.get(&r.remote_id) {
                out.extend(ts.iter().map(|t| (&r.remote_id, t)));
            }
        }
        out
    }

    /// Effective permissions on the open document (ALL in legacy single-document mode).
    pub fn doc_permissions(&self) -> Permissions {
        self.open_doc.as_ref().map(|d| d.my_permissions).unwrap_or(Permissions::ALL)
    }

    pub fn open_doc_id(&self) -> Option<&str> {
        self.open_doc.as_ref().map(|d| d.doc_id.as_str())
    }

    /// Where a new document goes unless the user picks another place.
    pub fn default_location(&self) -> DocLocation {
        self.create_locations().into_iter().next().map_or(DocLocation::Local, |(l, _)| l)
    }

    /// Locations a new document can be created in (local + my accounts + my teams).
    pub fn create_locations(&self) -> Vec<(DocLocation, String)> {
        let mut out = Vec::new();
        if !self.in_browser {
            out.push((DocLocation::Local, "Local only (this computer)".to_string()));
        }
        for r in self.account_remotes() {
            let email = r.user.as_ref().map(|u| u.email.as_str()).unwrap_or("");
            let hub = self.remote_name(&r.remote_id);
            let own = if self.in_browser { "My documents".to_string() } else { format!("{hub} - as {email}") };
            out.push((DocLocation::Remote { remote_id: r.remote_id.clone() }, own));
            for t in self.teams.get(&r.remote_id).into_iter().flatten() {
                if matches!(t.my_role, Some(TeamRole::Admin | TeamRole::Member)) {
                    out.push((
                        DocLocation::Team {
                            remote_id: r.remote_id.clone(),
                            team_id: t.team_id.clone(),
                            team_name: t.name.clone(),
                        },
                        format!("{hub} - team {}", t.name),
                    ));
                }
            }
        }
        out
    }

    // ----------------------------------------------------------------------------- toasts

    pub fn toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        let text = text.into();
        if let Some(last) = self.toasts.iter_mut().rev().find(|t| t.text == text && t.kind == kind) {
            last.repeat += 1;
            last.created = Instant::now();
            return;
        }
        self.next_toast_id += 1;
        self.toasts.push(Toast { id: self.next_toast_id, kind, text, created: Instant::now(), repeat: 1, link: None });
        if self.toasts.len() > 6 {
            self.toasts.remove(0);
        }
    }

    /// A toast with a "Download" link under its text (update notice).
    pub fn toast_link(&mut self, kind: ToastKind, text: impl Into<String>, link: impl Into<String>) {
        let text = text.into();
        self.toast(kind, text.clone());
        if let Some(t) = self.toasts.iter_mut().rev().find(|t| t.text == text && t.kind == kind) {
            t.link = Some(link.into());
        }
    }

    // ----------------------------------------------------------------------------- requests

    pub fn send(&mut self, rpc: &RpcClientHandle, req: CloudRequest) {
        rpc.send(ClientRequest::Cloud(req));
    }

    /// Sends `req` and queues `refresh` to be sent once the node answered it.
    pub fn send_then(&mut self, rpc: &RpcClientHandle, req: CloudRequest, refresh: Vec<CloudRequest>) {
        rpc.send(ClientRequest::Cloud(req));
        for r in refresh {
            if !self.pending_refresh.contains(&r) {
                self.pending_refresh.push(r);
            }
        }
    }

    pub fn request_remotes(&mut self, rpc: &RpcClientHandle) {
        self.send(rpc, CloudRequest::ListRemotes);
    }

    pub fn request_teams(&mut self, rpc: &RpcClientHandle, remote_id: &str) {
        self.teams_requested.insert(remote_id.to_string());
        self.send(rpc, CloudRequest::ListTeams { remote_id: remote_id.to_string() });
    }

    pub fn search_users(&mut self, rpc: &RpcClientHandle, remote_id: &str, query: &str) {
        self.send(rpc, CloudRequest::SearchUsers { remote_id: remote_id.to_string(), query: query.to_string() });
    }

    pub fn home_filter(&self) -> Option<DocFilter> {
        let HomeNav::Docs(scope) = &self.home.nav else { return None };
        let remote_id = match scope {
            DocScope::Team(_) => self.home.team_remote.clone(),
            _ => self.home.remote_filter.clone(),
        };
        Some(DocFilter { scope: scope.clone(), search: self.home.search.trim().to_string(), remote_id })
    }

    pub fn request_home_docs(&mut self, rpc: &RpcClientHandle) {
        self.home.needs_refresh = false;
        self.home.search_dirty_at = None;
        let Some(filter) = self.home_filter() else { return };
        self.docs_loading = true;
        self.docs_filter = Some(filter.clone());
        self.send(rpc, CloudRequest::ListDocuments { filter });
    }

    pub fn request_picker_docs(&mut self, rpc: &RpcClientHandle, filter: DocFilter) {
        self.picker_loading = true;
        self.picker_filter = Some(filter.clone());
        self.send(rpc, CloudRequest::ListDocuments { filter });
    }

    pub fn request_outline(&mut self, rpc: &RpcClientHandle, doc_id: &str, target: OpenTarget) {
        self.outline_loading = true;
        self.outline = None;
        self.send(rpc, CloudRequest::GetDocumentOutline { doc_id: doc_id.to_string(), target });
    }

    /// Requests an outline for the cache only (does not reset the picker's `outline`).
    pub fn request_outline_quiet(&mut self, rpc: &RpcClientHandle, doc_id: &str, target: OpenTarget) {
        self.outline_pending.insert(doc_id.to_string());
        self.send(rpc, CloudRequest::GetDocumentOutline { doc_id: doc_id.to_string(), target });
    }

    /// Cached outline of `doc_id` at `commit` (`None` = latest received).
    pub fn cached_outline(&self, doc_id: &str, commit: Option<&str>) -> Option<&DocumentOutline> {
        match commit {
            Some(c) => self.outline_cache.get(&(doc_id.to_string(), c.to_string())),
            None => self.outline_latest.get(doc_id),
        }
    }

    /// Shareable [`DocumentLink`] URL of a hub document (`None` for local-only documents or an
    /// unknown remote). Opens without an account only while the document is public.
    pub fn document_link(&self, doc: &DocumentInfo) -> Option<String> {
        if doc.remote_id == LOCAL_REMOTE_ID {
            return None;
        }
        let address = self.remote(&doc.remote_id)?.address.clone();
        Some(DocumentLink { address, doc_id: doc.doc_id.clone() }.to_url())
    }

    /// Opens a document link through the node (adds the hub when needed; works without
    /// signing in for public documents, read-only). Returns `false` for a malformed link.
    pub fn open_link(&mut self, rpc: &RpcClientHandle, link: &str) -> bool {
        let Some(parsed) = DocumentLink::parse(link) else { return false };
        self.opening = Some(parsed.doc_id.clone());
        self.send_then(rpc, CloudRequest::OpenDocumentLink { link: parsed.to_url() }, vec![CloudRequest::ListRemotes]);
        true
    }

    pub fn open_document(&mut self, rpc: &RpcClientHandle, doc_id: &str, target: OpenTarget) {
        self.opening = Some(doc_id.to_string());
        self.send(rpc, CloudRequest::OpenDocument { doc_id: doc_id.to_string(), target });
    }

    /// Creates a document and opens it as soon as the node confirms it.
    pub fn create_and_open(
        &mut self,
        rpc: &RpcClientHandle,
        name: String,
        location: &DocLocation,
        post_open: Option<ClientRequest>,
    ) {
        self.open_on_create = true;
        self.post_open = post_open;
        let owner = location.owner(self);
        self.send(
            rpc,
            CloudRequest::CreateDocument { name, description: String::new(), remote_id: location.remote_id(), owner },
        );
    }

    pub fn update_document(&mut self, rpc: &RpcClientHandle, doc_id: &str, patch: DocumentPatch) {
        let refresh = self.home_refresh_req();
        self.send_then(rpc, CloudRequest::UpdateDocument { doc_id: doc_id.to_string(), patch }, refresh);
    }

    /// Moves `doc` to the trash. The confirmation toast is shown only once the node confirmed
    /// it (`DocumentChanged`); a refusal shows only its error and refreshes the list.
    pub fn trash_document(&mut self, rpc: &RpcClientHandle, doc: &DocumentInfo) {
        self.pending_trash.retain(|(id, _)| id != &doc.doc_id);
        self.pending_trash.push((doc.doc_id.clone(), doc.name.clone()));
        self.update_document(rpc, &doc.doc_id, DocumentPatch { trashed: Some(true), ..Default::default() });
    }

    pub fn home_refresh_req(&self) -> Vec<CloudRequest> {
        self.home_filter().map(|filter| vec![CloudRequest::ListDocuments { filter }]).unwrap_or_default()
    }

    pub fn request_history(&mut self, rpc: &RpcClientHandle, branch: &str, before: Option<u64>) {
        self.history.loading = true;
        self.history.appending = before.is_some();
        if let Some(doc) = self.open_doc_id() {
            self.history.loaded_for = Some((doc.to_string(), branch.to_string()));
        }
        self.send(
            rpc,
            CloudRequest::GetHistory { branch: Some(branch.to_string()), before_entry_id: before, limit: HISTORY_PAGE },
        );
    }

    pub fn refresh_version_panel(&mut self, rpc: &RpcClientHandle, branch: &str) {
        self.request_history(rpc, branch, None);
        self.send(rpc, CloudRequest::ListVersions);
    }

    pub fn sync_now(&mut self, rpc: &RpcClientHandle) {
        let doc_id = self.open_doc.as_ref().map(|d| d.doc_id.clone());
        self.send(rpc, CloudRequest::SyncNow { doc_id });
    }

    pub fn open_share_dialog(&mut self, rpc: &RpcClientHandle, doc: DocumentInfo) {
        if doc.remote_id != LOCAL_REMOTE_ID {
            // The hub shows the access list only to people who can share.
            if doc.my_permissions.contains(Permissions::SHARE) {
                self.send(rpc, CloudRequest::GetShares { doc_id: doc.doc_id.clone() });
            }
            if !self.teams.contains_key(&doc.remote_id) {
                let rid = doc.remote_id.clone();
                self.request_teams(rpc, &rid);
            }
        }
        self.user_results.clear();
        self.share = Some(ShareDialog {
            doc,
            query: String::new(),
            query_dirty_at: None,
            add_role: ShareRole::Editor,
            picked: None,
            public_role: ShareRole::Viewer,
        });
    }

    pub fn open_merge_dialog(&mut self, rpc: &RpcClientHandle, source: String, target: String) {
        self.merge_preview = None;
        let mut dlg = MergeDialog { source, target, awaiting: false, resolutions: HashMap::new() };
        if !dlg.source.is_empty() && dlg.source != dlg.target {
            dlg.awaiting = true;
            self.send(
                rpc,
                CloudRequest::PreviewMerge { source_branch: dlg.source.clone(), target_branch: dlg.target.clone() },
            );
        }
        self.merge = Some(dlg);
    }

    // ----------------------------------------------------------------------------- inbound

    /// Called when the TCP connection to the local node is (re)established.
    pub fn on_connected(&mut self, rpc: &RpcClientHandle) {
        self.node_link_error = None;
        self.request_remotes(rpc);
        self.teams_requested.clear();
        self.home.needs_refresh = true;
        // Workspace bindings are per connection: re-bind the open document.
        if let Some(doc) = self.open_doc.clone() {
            let target = self.open_target.clone().unwrap_or(OpenTarget::Branch(doc.default_branch.clone()));
            self.silent_rebind = true;
            self.open_document(rpc, &doc.doc_id, target);
        }
    }

    pub fn on_disconnected(&mut self) {
        self.docs_loading = false;
        self.picker_loading = false;
        self.outline_loading = false;
        self.outline_pending.clear();
        self.pending_trash.clear();
        self.history.loading = false;
        self.opening = None;
        self.presence.clear();
        self.following = None;
    }

    /// Keeps the cached document info / sync state in step with engine snapshots.
    pub fn on_snapshot(&mut self, snap: &DocumentSnapshot, rpc: &RpcClientHandle) {
        if let Some(info) = &snap.document {
            let changed = self.open_doc.as_ref().is_none_or(|d| d.doc_id != info.doc_id);
            self.open_doc = Some(info.clone());
            if changed {
                self.reset_doc_scoped();
                self.open_target = Some(OpenTarget::Branch(snap.active_branch.clone()));
            }
        }
        if let Some(s) = &snap.sync_state {
            self.sync_state = Some(s.clone());
        }
        self.open_read_only = snap.read_only;
        if !snap.read_only && self.open_doc.is_some() {
            // Editable workspace = a branch head (legacy SwitchBranch also lands here).
            self.open_target = Some(OpenTarget::Branch(snap.active_branch.clone()));
        }

        // Keep the version panel fresh while it is open.
        let head = (snap.active_branch.clone(), snap.history_log.last().map(|h| h.id), snap.history_log.len());
        if self.last_history_head.as_ref() != Some(&head) {
            self.last_history_head = Some(head);
            if self.version_panel_open && self.open_doc.is_some() {
                let branch = snap.active_branch.clone();
                self.refresh_version_panel(rpc, &branch);
            }
        }
    }

    fn reset_doc_scoped(&mut self) {
        self.history = HistoryState::default();
        self.versions.clear();
        self.merge_preview = None;
        self.merge = None;
        self.reference_updates.clear();
        self.presence.clear();
        self.following = None;
        self.sync_state = None;
        self.sync_remote = None;
        self.last_history_head = None;
    }

    pub fn on_server_error(&mut self, message: &str) {
        self.opening = None;
        self.outline_loading = false;
        self.toast(ToastKind::Error, message.to_string());
    }

    fn upsert_doc_everywhere(&mut self, info: &DocumentInfo) {
        let in_trash_view = matches!(self.home.nav, HomeNav::Docs(DocScope::Trash));
        if let Some(pos) = self.docs.iter().position(|d| d.doc_id == info.doc_id) {
            if info.trashed != in_trash_view {
                self.docs.remove(pos);
            } else {
                self.docs[pos] = info.clone();
            }
        }
        for d in self.picker_docs.iter_mut().filter(|d| d.doc_id == info.doc_id) {
            *d = info.clone();
        }
        if let Some(open) = &mut self.open_doc
            && open.doc_id == info.doc_id
        {
            *open = info.clone();
        }
        if let Some(share) = &mut self.share
            && share.doc.doc_id == info.doc_id
        {
            share.doc = info.clone();
        }
    }

    pub fn apply_cloud_response(&mut self, resp: CloudResponse, rpc: &RpcClientHandle) {
        let is_push = matches!(
            resp,
            CloudResponse::SyncStatus { .. } | CloudResponse::ReferenceUpdates(_) | CloudResponse::Presence(_)
        );
        match resp {
            CloudResponse::Remotes(list) => {
                let before: HashSet<RemoteId> = self
                    .remotes
                    .iter()
                    .filter(|r| r.state == RemoteConnState::SignedIn)
                    .map(|r| r.remote_id.clone())
                    .collect();
                self.remotes = list;
                self.remotes_loaded = true;
                let after: HashSet<RemoteId> = self
                    .remotes
                    .iter()
                    .filter(|r| r.state == RemoteConnState::SignedIn)
                    .map(|r| r.remote_id.clone())
                    .collect();
                if before != after {
                    self.home.needs_refresh = true;
                }
                // Forget teams of removed / signed-out remotes, fetch teams of new accounts.
                let known: HashSet<RemoteId> =
                    self.remotes.iter().filter(|r| r.user.is_some()).map(|r| r.remote_id.clone()).collect();
                self.teams.retain(|k, _| known.contains(k));
                self.teams_requested.retain(|k| known.contains(k));
                let to_fetch: Vec<RemoteId> = after.iter().filter(|r| !self.teams_requested.contains(*r)).cloned().collect();
                for rid in to_fetch {
                    self.request_teams(rpc, &rid);
                }
                if let Some(form) = &self.accounts.signin
                    && after.contains(&form.remote_id)
                {
                    self.accounts.signin = None;
                }
            }
            CloudResponse::Teams { remote_id, teams } => {
                if self.accounts.teams_remote.as_deref() == Some(remote_id.as_str())
                    && let Some(sel) = &self.accounts.selected_team
                    && !teams.iter().any(|t| &t.team_id == sel)
                {
                    self.accounts.selected_team = None;
                }
                self.teams.insert(remote_id, teams);
            }
            CloudResponse::Users { remote_id, users } => {
                self.user_results_remote = remote_id;
                self.user_results = users;
            }
            CloudResponse::Documents { filter, docs, offline_remotes } => {
                let mut used = false;
                if self.picker_filter.as_ref() == Some(&filter) {
                    self.picker_docs = docs.clone();
                    self.picker_loading = false;
                    used = true;
                }
                // Fallback for a node that normalizes the echoed filter: accept it while a
                // home listing is outstanding.
                if self.docs_filter.as_ref() == Some(&filter) || (!used && self.docs_loading) {
                    self.docs = docs;
                    self.docs_loading = false;
                    self.docs_loaded = true;
                    self.offline_remotes = offline_remotes;
                    if let Some(sel) = &self.home.selected_doc
                        && !self.docs.iter().any(|d| &d.doc_id == sel)
                    {
                        self.home.selected_doc = None;
                    }
                }
            }
            CloudResponse::DocumentCreated(info) => {
                self.home.needs_refresh = true;
                if self.open_on_create {
                    self.open_on_create = false;
                    let target = OpenTarget::Branch(info.default_branch.clone());
                    self.open_document(rpc, &info.doc_id, target);
                } else {
                    self.toast(ToastKind::Success, format!("Created \"{}\"", info.name));
                }
            }
            CloudResponse::DocumentOpened { info, target, read_only } => {
                self.opening = None;
                let doc_changed = self.open_doc.as_ref().is_none_or(|d| d.doc_id != info.doc_id);
                if doc_changed {
                    self.reset_doc_scoped();
                }
                self.history.loaded_for = None;
                let name = info.name.clone();
                self.sync_state = Some(info.sync.clone());
                self.open_doc = Some(info);
                self.open_target = Some(target);
                self.open_read_only = read_only;
                if let Some(req) = self.post_open.take() {
                    rpc.send(req);
                }
                if std::mem::take(&mut self.silent_rebind) && !doc_changed {
                    // Re-bound after a reconnect: stay on the current screen.
                } else {
                    self.effects.push(CloudEffect::EnterWorkspace { name, doc_changed });
                }
            }
            CloudResponse::DocumentClosed => {
                self.open_doc = None;
                self.open_target = None;
                self.reset_doc_scoped();
                self.effects.push(CloudEffect::DocumentClosed);
            }
            CloudResponse::DocumentChanged(info) => {
                if let Some(pos) = self.pending_trash.iter().position(|(id, _)| id == &info.doc_id) {
                    let (_, name) = self.pending_trash.remove(pos);
                    self.toast(ToastKind::Info, format!("Moved \"{name}\" to the trash"));
                }
                self.upsert_doc_everywhere(&info);
            }
            CloudResponse::Shares { doc_id, owner, entries } => {
                self.shares.insert(doc_id, (owner, entries));
            }
            CloudResponse::History { branch, entries, has_more } => {
                if self.history.appending && self.history.branch == branch {
                    self.history.entries.extend(entries);
                } else {
                    self.history.entries = entries;
                }
                // Newest first regardless of the node's page order.
                self.history.entries.sort_by_key(|e| std::cmp::Reverse(e.id));
                self.history.entries.dedup_by_key(|e| e.id);
                self.history.branch = branch;
                self.history.has_more = has_more;
                self.history.loading = false;
                self.history.appending = false;
            }
            CloudResponse::Versions(v) => {
                self.versions = v;
            }
            CloudResponse::MergePreview(p) => {
                if let Some(dlg) = &mut self.merge {
                    dlg.awaiting = false;
                    dlg.resolutions = p.conflicts.iter().map(|c| (c.key.clone(), c.default_side)).collect();
                }
                self.merge_preview = Some(p);
            }
            CloudResponse::Outline(o) => {
                let quiet = self.outline_pending.remove(&o.info.doc_id);
                self.outline_cache.insert((o.info.doc_id.clone(), o.commit.clone()), o.clone());
                self.outline_latest.insert(o.info.doc_id.clone(), o.clone());
                // A quiet (cache-only) request must not disturb a picker waiting for its own.
                if !quiet || self.outline_loading {
                    self.outline_loading = false;
                    self.outline = Some(o);
                }
            }
            CloudResponse::SyncStatus { doc_id, state, remote } => {
                if let Some(r) = &remote
                    && let Some(slot) = self.remotes.iter_mut().find(|x| x.remote_id == r.remote_id)
                {
                    *slot = r.clone();
                }
                for d in self.docs.iter_mut().filter(|d| d.doc_id == doc_id) {
                    d.sync = state.clone();
                }
                if self.open_doc_id() == Some(doc_id.as_str()) {
                    if let Some(open) = &mut self.open_doc {
                        open.sync = state.clone();
                    }
                    self.sync_state = Some(state);
                    self.sync_remote = remote;
                }
            }
            CloudResponse::ReferenceUpdates(v) => {
                self.reference_updates = v;
            }
            CloudResponse::Presence(v) => {
                self.presence = v.into_iter().filter(|p| !p.left).collect();
                if let Some(sid) = self.following.clone() {
                    match self.presence.iter().find(|p| p.session_id == sid) {
                        Some(p) => self.effects.push(CloudEffect::FollowCamera(Box::new(p.clone()))),
                        None => {
                            self.following = None;
                            self.toast(ToastKind::Info, "Stopped following: collaborator left");
                        }
                    }
                }
            }
            CloudResponse::Ack { message } => {
                if !message.is_empty() {
                    self.toast(ToastKind::Success, message);
                }
            }
            CloudResponse::Error { message } => {
                self.docs_loading = false;
                self.picker_loading = false;
                self.outline_loading = false;
                self.outline_pending.clear();
                self.history.loading = false;
                self.opening = None;
                self.silent_rebind = false;
                self.open_on_create = false;
                self.post_open = None;
                if let Some(m) = &mut self.merge {
                    m.awaiting = false;
                }
                if !self.pending_trash.is_empty() {
                    // The trash was refused: show what the list really holds.
                    self.pending_trash.clear();
                    for req in self.home_refresh_req() {
                        if !self.pending_refresh.contains(&req) {
                            self.pending_refresh.push(req);
                        }
                    }
                }
                self.toast(ToastKind::Error, message);
            }
        }
        if !is_push && !self.pending_refresh.is_empty() {
            for req in std::mem::take(&mut self.pending_refresh) {
                if let CloudRequest::ListDocuments { filter } = &req {
                    self.docs_loading = true;
                    self.docs_filter = Some(filter.clone());
                }
                rpc.send(ClientRequest::Cloud(req));
            }
        }
    }

    /// Per-frame housekeeping: debounced searches and lazy refreshes. Cheap when idle.
    pub fn tick(&mut self, ctx: &egui::Context, rpc: &RpcClientHandle) {
        if let Some(t) = self.home.search_dirty_at {
            if t.elapsed() >= SEARCH_DEBOUNCE {
                self.request_home_docs(rpc);
            } else {
                ctx.request_repaint_after(SEARCH_DEBOUNCE);
            }
        }
        let share_query = self.share.as_mut().and_then(|s| {
            let t = s.query_dirty_at?;
            if t.elapsed() >= SEARCH_DEBOUNCE {
                s.query_dirty_at = None;
                Some((s.doc.remote_id.clone(), s.query.trim().to_string()))
            } else {
                None
            }
        });
        if let Some((rid, q)) = share_query
            && !q.is_empty()
        {
            self.search_users(rpc, &rid, &q);
        }
        if let Some(t) = self.accounts.member_query_dirty_at {
            if t.elapsed() >= SEARCH_DEBOUNCE {
                self.accounts.member_query_dirty_at = None;
                let q = self.accounts.member_query.trim().to_string();
                if let Some(rid) = self.accounts.teams_remote.clone()
                    && !q.is_empty()
                {
                    self.search_users(rpc, &rid, &q);
                }
            } else {
                ctx.request_repaint_after(SEARCH_DEBOUNCE);
            }
        }
        if self.share.as_ref().is_some_and(|s| s.query_dirty_at.is_some()) {
            ctx.request_repaint_after(SEARCH_DEBOUNCE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::cloud::{DocOwner, MergeChange, MergeConflict, ChangeKind};

    fn doc(id: &str) -> DocumentInfo {
        DocumentInfo {
            doc_id: id.into(),
            name: format!("Doc {id}"),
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

    #[test]
    fn locations_include_local_first() {
        let c = CloudState::new();
        let locs = c.create_locations();
        assert_eq!(locs[0].0, DocLocation::Local);
        assert_eq!(locs.len(), 1);
    }

    /// A browser has no documents on "this computer".
    #[test]
    fn in_a_browser_nothing_is_local() {
        let mut c = CloudState::new();
        c.in_browser = true;
        assert!(c.create_locations().is_empty());
    }

    #[test]
    fn toasts_dedupe_and_cap() {
        let mut c = CloudState::new();
        c.toast(ToastKind::Error, "boom");
        c.toast(ToastKind::Error, "boom");
        assert_eq!(c.toasts.len(), 1);
        assert_eq!(c.toasts[0].repeat, 2);
        for i in 0..10 {
            c.toast(ToastKind::Info, format!("t{i}"));
        }
        assert!(c.toasts.len() <= 6);
    }

    fn queued_list_documents(rpc: &RpcClientHandle) -> usize {
        rpc.take_queued()
            .0
            .iter()
            .filter(|r| matches!(r, ClientRequest::Cloud(CloudRequest::ListDocuments { .. })))
            .count()
    }

    #[test]
    fn trash_toast_waits_for_the_node_reply() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut c = CloudState::new();
        let d = doc("a");
        c.docs = vec![d.clone()];
        c.trash_document(&rpc, &d);
        let (sent, _) = rpc.take_queued();
        assert!(sent.iter().any(|r| matches!(
            r,
            ClientRequest::Cloud(CloudRequest::UpdateDocument { doc_id, patch }) if doc_id == "a" && patch.trashed == Some(true)
        )));
        assert!(c.toasts.is_empty(), "no optimistic toast");

        let mut trashed = d.clone();
        trashed.trashed = true;
        c.apply_cloud_response(CloudResponse::DocumentChanged(trashed), &rpc);
        assert_eq!(c.toasts.len(), 1);
        assert_eq!(c.toasts[0].kind, ToastKind::Info);
        assert_eq!(c.toasts[0].text, "Moved \"Doc a\" to the trash");
        assert!(c.docs.is_empty(), "gone from the Recent list");
        assert_eq!(queued_list_documents(&rpc), 1, "the list is refreshed after the reply");
    }

    #[test]
    fn refused_trash_shows_only_the_error_and_refreshes_the_list() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut c = CloudState::new();
        let d = doc("a");
        c.docs = vec![d.clone()];
        c.trash_document(&rpc, &d);
        let _ = rpc.take_queued();
        c.apply_cloud_response(CloudResponse::Error { message: "Document not found".into() }, &rpc);
        assert_eq!(c.toasts.len(), 1);
        assert_eq!(c.toasts[0].kind, ToastKind::Error);
        assert_eq!(c.toasts[0].text, "Document not found");
        assert_eq!(queued_list_documents(&rpc), 1, "the list is refreshed");
        // A later change of that document is not reported as trashed.
        c.apply_cloud_response(CloudResponse::DocumentChanged(d), &rpc);
        assert_eq!(c.toasts.len(), 1);
    }

    #[test]
    fn merge_types_construct() {
        let p = MergePreview {
            source_branch: "a".into(),
            target_branch: "main".into(),
            base_commit: None,
            incoming: vec![MergeChange { key: MergeItemKey::Tab { tab_id: 1 }, kind: ChangeKind::Added, label: "x".into() }],
            conflicts: vec![MergeConflict {
                key: MergeItemKey::Tab { tab_id: 2 },
                label: "y".into(),
                target_change: ChangeKind::Modified,
                source_change: ChangeKind::Removed,
                default_side: MergeSide::Source,
            }],
            up_to_date: false,
            fast_forward: false,
        };
        assert_eq!(p.conflicts[0].default_side, MergeSide::Source);
    }
}
