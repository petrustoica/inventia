//! Node-side sync manager: one background worker per configured hub ("remote").
//!
//! Worker loop: connect (exponential backoff 1 s -> 30 s) -> `Hello` -> `ResumeSession(token)` ->
//! full sync of relevant documents -> wait for work (local commits debounced 150 ms, hub
//! `RefsChanged` events, `SyncNow`, background fetches) + 15 s pings.
//!
//! Transport: plaintext when the hub address is loopback, otherwise TLS verified by
//! [`SyncManager`]'s `ClientTls` (webpki roots for a Let's Encrypt hub, else the hub
//! certificate is pinned on first use in `known_hubs.json`; a changed pin is refused and shown
//! as `RemoteConnState::Unreachable` with the mismatch message).
//!
//! A [`HubConn`] multiplexes requests over one connection: a reader thread routes
//! `SyncResponse::Reply{req_id}` to the waiting caller (correlation map with timeouts) and hub
//! events to the manager. Requests are never issued while a document session lock is held.
//!
//! Per-document sync (`sync_doc`, serialized per document): pull (GetRefs -> FetchCommits ->
//! missing closure via FetchObjects -> remote-tracking refs) then reconcile every branch:
//! equal -> nothing; local behind -> fast-forward (sessions reload); local ahead -> push
//! (PutObjects closure + CAS UpdateRefs); diverged -> 3-way merge (live collaboration: remote wins
//! conflicts, local kept as merge parent; offline with conflicts: local work pushed to
//! `<branch>-offline-<user>-<yyyymmdd-hhmm>` and the doc enters `DocSyncState::Conflict`).
//!
//! Live public links: without a session on a remote, a document opened through a link
//! is subscribed anonymously (the hub caps this per connection, per IP and per minute); its
//! `RefsChanged` events schedule a read-only pull (`pull_doc`) on the worker, open documents of
//! the remote are re-subscribed after a reconnect, and closing the document unsubscribes it.
#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use inventia_protocol::cloud::{
    CLOUD_PROTOCOL_VERSION, CommitKind, DocId, DocOwner, DocSyncState, DocumentInfo, LOCAL_BRANCH_PREFIX, LOCAL_REMOTE_ID,
    MergeSide, ObjectHash,
    Permissions, PresenceInfo, RefOp, RefsSnapshot, RemoteConnState, RemoteId, RemoteInfo, SyncErrorCode, SyncEvent,
    SyncReplyBody, SyncRequest, SyncRequestBody, SyncResponse, UserInfo, WireObject, AvatarChange, ProfilePatch,
    MAX_AVATAR_UPLOAD_BYTES,
};
use inventia_protocol::transport::{self, ClientTls, NetStream};
use inventia_protocol::{ClientRequest, ServerResponse, WireError, read_frame, write_frame};
use inventia_vault::{CommitMeta, DocRecord, Vault, merge_states, preview_merge};
use log::{info, warn};
use serde::{Deserialize, Serialize};

use crate::util;

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const PUSH_DEBOUNCE: Duration = Duration::from_millis(150);
const PING_EVERY: Duration = Duration::from_secs(15);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const PUT_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const FETCH_CHUNK: usize = 2000;

const KV_REMOTES: &str = "remotes";

fn kv_pending_upload(doc: &str) -> String {
    format!("sync.pending_upload.{doc}")
}
fn kv_conflict(doc: &str) -> String {
    format!("sync.conflict.{doc}")
}
fn kv_error(doc: &str) -> String {
    format!("sync.error.{doc}")
}
fn kv_pending_ops(doc: &str) -> String {
    format!("sync.pending_ops.{doc}")
}

/// Persisted configuration of one hub (vault kv `remotes`, JSON).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub remote_id: RemoteId,
    pub name: String,
    pub address: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub user: Option<UserInfo>,
    #[serde(default)]
    pub last_sync_ms: Option<i64>,
    #[serde(default)]
    pub hub_name: String,
    #[serde(default)]
    pub registration_open: bool,
}

/// Notifications from the sync manager to the node (processed on the node event thread).
#[derive(Clone, Debug)]
pub enum SyncNotice {
    RemotesChanged,
    /// Sync state / pending counts of a document changed.
    DocSyncState(DocId),
    /// Local branches of a document were moved/created/deleted by sync.
    BranchesChanged(DocId),
    /// Objects of a document were fetched (pending references may now resolve).
    ObjectsArrived(DocId),
    Presence(DocId, Box<PresenceInfo>),
    /// Hub metadata of a document changed (record already updated in the vault).
    DocumentChanged(DocId),
    /// The hub said the signed-in account's teams changed (`SyncEvent::TeamsChanged`): the node
    /// re-lists the teams of that remote and pushes them to its clients.
    TeamsChanged(RemoteId),
}

/// Owner account of a local-only branch (`~local/<user id>/...`, see [`LOCAL_BRANCH_PREFIX`]);
/// `None` for every other branch.
pub fn local_branch_owner(name: &str) -> Option<&str> {
    name.strip_prefix(LOCAL_BRANCH_PREFIX).and_then(|rest| rest.split_once('/')).map(|(owner, _)| owner)
}

use inventia_protocol::cloud::LOCAL_AUTHOR_ID as LOCAL_AUTHOR;

/// Outcome of one branch push.
enum Pushed {
    Accepted,
    /// The hub head moved (CAS failed); tracking refreshed.
    Rejected,
    /// The hub refused the commits (`Forbidden`): not this account's to push.
    Refused(String),
}

enum PushError {
    Refused(String),
    Failed(String),
}

impl From<String> for PushError {
    fn from(e: String) -> Self {
        PushError::Failed(e)
    }
}

impl PushError {
    fn message(self) -> String {
        match self {
            PushError::Refused(m) | PushError::Failed(m) => m,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Hub connection
// ---------------------------------------------------------------------------------------------

pub struct HubConn {
    writer: Mutex<NetStream>,
    shutdown: NetStream,
    pending: Mutex<HashMap<u64, mpsc::Sender<SyncReplyBody>>>,
    next_req: AtomicU64,
    alive: AtomicBool,
}

impl HubConn {
    /// Wrap a connected stream and start the reader thread. `on_event` runs on the reader thread
    /// and must not issue requests on this connection.
    pub fn start(
        stream: NetStream,
        on_event: impl Fn(SyncEvent) + Send + 'static,
        on_close: impl Fn() + Send + 'static,
    ) -> std::io::Result<Arc<Self>> {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(20)));
        let reader = stream.try_clone()?;
        let shutdown = stream.try_clone()?;
        let conn = Arc::new(Self {
            writer: Mutex::new(stream),
            shutdown,
            pending: Mutex::new(HashMap::new()),
            next_req: AtomicU64::new(1),
            alive: AtomicBool::new(true),
        });
        let weak: Weak<HubConn> = Arc::downgrade(&conn);
        thread::Builder::new()
            .name("hub-conn-reader".into())
            .spawn(move || {
                let mut reader = reader;
                loop {
                    let msg: Result<ServerResponse, WireError> = read_frame(&mut reader);
                    match msg {
                        Ok(ServerResponse::Sync(SyncResponse::Reply { req_id, body })) => {
                            let Some(c) = weak.upgrade() else { break };
                            let tx = c.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&req_id);
                            if let Some(tx) = tx {
                                let _ = tx.send(body);
                            }
                        }
                        Ok(ServerResponse::Sync(SyncResponse::Event(ev))) => on_event(ev),
                        Ok(ServerResponse::Error { message }) => warn!("Hub error: {message}"),
                        Ok(_) => {}
                        Err(WireError::Io(e))
                            if matches!(e.kind(), ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted) =>
                        {
                            break;
                        }
                        Err(e) => {
                            warn!("Hub connection read error: {e}");
                            break;
                        }
                    }
                }
                if let Some(c) = weak.upgrade() {
                    c.mark_dead();
                }
                on_close();
            })?;
        Ok(conn)
    }

    fn mark_dead(&self) {
        self.alive.store(false, Ordering::SeqCst);
        // Dropping the senders wakes every waiting requester with an error.
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).clear();
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn close(&self) {
        let _ = self.shutdown.shutdown(std::net::Shutdown::Both);
        self.mark_dead();
    }

    pub fn request(&self, body: SyncRequestBody, timeout: Duration) -> Result<SyncReplyBody, String> {
        if !self.is_alive() {
            return Err("connection lost".into());
        }
        let req_id = self.next_req.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(req_id, tx);
        let frame = ClientRequest::Sync(SyncRequest { req_id, body });
        {
            let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(e) = write_frame(&mut *w, &frame) {
                drop(w);
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&req_id);
                self.close();
                return Err(format!("send failed: {e}"));
            }
        }
        match rx.recv_timeout(timeout) {
            Ok(body) => Ok(body),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&req_id);
                Err("request timed out".into())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err("connection lost".into()),
        }
    }

    pub fn send_oneway(&self, body: SyncRequestBody) {
        if !self.is_alive() {
            return;
        }
        let frame = ClientRequest::Sync(SyncRequest { req_id: 0, body });
        let mut w = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        if write_frame(&mut *w, &frame).is_err() {
            drop(w);
            self.close();
        }
    }
}

pub(crate) fn reply_error(body: &SyncReplyBody) -> Option<String> {
    match body {
        SyncReplyBody::Error { message, .. } => Some(message.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// Remotes
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Work {
    dirty: HashMap<DocId, Instant>,
    fetch: HashMap<DocId, BTreeSet<ObjectHash>>,
    full_sync: bool,
    /// Anonymous subscriptions to end (documents closed while not signed in).
    unsubscribe: HashSet<DocId>,
    /// Connected without a session: re-subscribe the open documents of this remote.
    anon_resubscribe: bool,
}

pub struct Remote {
    cfg: Mutex<RemoteConfig>,
    state: Mutex<RemoteConnState>,
    conn: Mutex<Option<Arc<HubConn>>>,
    work: Mutex<Work>,
    cv: Condvar,
    stop: AtomicBool,
    signed_in_since_ms: AtomicI64,
    subscribed: Mutex<HashSet<DocId>>,
}

impl Remote {
    fn new(cfg: RemoteConfig) -> Self {
        Self {
            cfg: Mutex::new(cfg),
            state: Mutex::new(RemoteConnState::Disconnected),
            conn: Mutex::new(None),
            work: Mutex::new(Work::default()),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            signed_in_since_ms: AtomicI64::new(i64::MAX),
            subscribed: Mutex::new(HashSet::new()),
        }
    }

    fn cfg(&self) -> RemoteConfig {
        self.cfg.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn conn(&self) -> Option<Arc<HubConn>> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner()).clone().filter(|c| c.is_alive())
    }

    fn state(&self) -> RemoteConnState {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn signed_in(&self) -> bool {
        matches!(self.state(), RemoteConnState::SignedIn) && self.conn().is_some()
    }

    fn wake(&self) {
        let _g = self.work.lock().unwrap_or_else(|p| p.into_inner());
        self.cv.notify_all();
    }

    fn schedule(&self, doc: &str, delay: Duration) {
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        let due = Instant::now() + delay;
        let e = w.dirty.entry(doc.to_string()).or_insert(due);
        if due < *e {
            *e = due;
        }
        self.cv.notify_all();
    }

    /// Interruptible sleep (returns early on stop / wake).
    fn sleep(&self, d: Duration) {
        let g = self.work.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.cv.wait_timeout(g, d);
    }

    fn display_name(&self) -> String {
        let c = self.cfg();
        if !c.name.is_empty() {
            c.name
        } else if !c.hub_name.is_empty() {
            c.hub_name
        } else {
            c.address
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------------------------

pub struct SyncManager {
    hub_tls: ClientTls,
    vault: Arc<Vault>,
    node_id: String,
    node_name: String,
    remotes: Mutex<HashMap<RemoteId, Arc<Remote>>>,
    notify: Mutex<Option<mpsc::Sender<SyncNotice>>>,
    pushing: Mutex<HashSet<ObjectHash>>,
    doc_locks: Mutex<HashMap<DocId, Arc<Mutex<()>>>>,
    open_docs: Mutex<HashSet<DocId>>,
    /// Branches with an open editing session (never deleted by sync).
    open_branches: Mutex<HashSet<(DocId, String)>>,
    self_ref: Mutex<Weak<SyncManager>>,
}

/// Outcome of reconciling one document with the hub.
#[derive(Default)]
struct DocOutcome {
    branches_changed: bool,
    objects_fetched: bool,
    retry: bool,
    /// A push the hub refused; its commits were moved to a local-only branch.
    refused: Option<String>,
}

impl SyncManager {
    /// `hub_tls` verifies non-loopback hubs (see the module docs).
    pub fn new(vault: Arc<Vault>, node_id: String, node_name: String, hub_tls: ClientTls) -> Arc<Self> {
        let mgr = Arc::new(Self {
            hub_tls,
            vault,
            node_id,
            node_name,
            remotes: Mutex::new(HashMap::new()),
            notify: Mutex::new(None),
            pushing: Mutex::new(HashSet::new()),
            doc_locks: Mutex::new(HashMap::new()),
            open_docs: Mutex::new(HashSet::new()),
            open_branches: Mutex::new(HashSet::new()),
            self_ref: Mutex::new(Weak::new()),
        });
        *mgr.self_ref.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(&mgr);
        mgr
    }

    fn me(&self) -> Option<Arc<SyncManager>> {
        self.self_ref.lock().unwrap_or_else(|p| p.into_inner()).upgrade()
    }

    pub fn set_notifier(&self, tx: mpsc::Sender<SyncNotice>) {
        *self.notify.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
    }

    fn notify(&self, n: SyncNotice) {
        if let Some(tx) = self.notify.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            let _ = tx.send(n);
        }
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// Load persisted remotes and start their workers.
    pub fn start(&self) {
        let cfgs: Vec<RemoteConfig> = self
            .vault
            .kv_get(KV_REMOTES)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        for c in cfgs {
            self.spawn_remote(c);
        }
    }

    pub fn shutdown(&self) {
        let remotes: Vec<Arc<Remote>> = self.remotes.lock().unwrap_or_else(|p| p.into_inner()).values().cloned().collect();
        for r in remotes {
            r.stop.store(true, Ordering::SeqCst);
            if let Some(c) = r.conn() {
                c.close();
            }
            r.wake();
        }
    }

    fn persist(&self) {
        let mut cfgs: Vec<RemoteConfig> =
            self.remotes.lock().unwrap_or_else(|p| p.into_inner()).values().map(|r| r.cfg()).collect();
        cfgs.sort_by(|a, b| a.name.cmp(&b.name).then(a.remote_id.cmp(&b.remote_id)));
        if let Ok(json) = serde_json::to_string(&cfgs)
            && let Err(e) = self.vault.kv_set(KV_REMOTES, Some(&json))
        {
            warn!("Persisting remotes failed: {e}");
        }
    }

    fn spawn_remote(&self, cfg: RemoteConfig) -> Arc<Remote> {
        let id = cfg.remote_id.clone();
        let remote = Arc::new(Remote::new(cfg));
        self.remotes.lock().unwrap_or_else(|p| p.into_inner()).insert(id.clone(), Arc::clone(&remote));
        if let Some(me) = self.me() {
            let r = Arc::clone(&remote);
            let _ = thread::Builder::new().name(format!("sync-{id}")).spawn(move || run_remote(me, r));
        }
        remote
    }

    fn remote(&self, remote_id: &str) -> Option<Arc<Remote>> {
        self.remotes.lock().unwrap_or_else(|p| p.into_inner()).get(remote_id).cloned()
    }

    fn set_state(&self, remote: &Remote, st: RemoteConnState) {
        let changed = {
            let mut s = remote.state.lock().unwrap_or_else(|p| p.into_inner());
            let changed = *s != st;
            *s = st;
            changed
        };
        if changed {
            self.notify(SyncNotice::RemotesChanged);
        }
    }

    // ---- public API used by the node ------------------------------------------------------

    pub fn remote_infos(&self) -> Vec<RemoteInfo> {
        let mut v: Vec<RemoteInfo> = self
            .remotes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|r| {
                let c = r.cfg();
                RemoteInfo {
                    remote_id: c.remote_id,
                    name: c.name,
                    address: c.address,
                    state: r.state(),
                    user: c.user,
                    registration_open: c.registration_open,
                    last_sync_ms: c.last_sync_ms,
                    hub_name: c.hub_name,
                }
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name).then(a.remote_id.cmp(&b.remote_id)));
        v
    }

    pub fn remote_info(&self, remote_id: &str) -> Option<RemoteInfo> {
        self.remote_infos().into_iter().find(|r| r.remote_id == remote_id)
    }

    pub fn add_remote(&self, name: &str, address: &str) -> Result<RemoteId, String> {
        let address = address.trim().to_string();
        if address.is_empty() {
            return Err("Server address is empty".into());
        }
        let address = if address.contains(':') {
            address
        } else {
            format!("{address}:{}", inventia_protocol::cloud::DEFAULT_HUB_PORT)
        };
        if let Some(existing) = self.remote_infos().into_iter().find(|r| r.address == address) {
            return Ok(existing.remote_id);
        }
        let id = inventia_vault::random_id();
        let name = if name.trim().is_empty() { address.clone() } else { name.trim().to_string() };
        self.spawn_remote(RemoteConfig {
            remote_id: id.clone(),
            name,
            address,
            token: None,
            user: None,
            last_sync_ms: None,
            hub_name: String::new(),
            registration_open: false,
        });
        self.persist();
        self.notify(SyncNotice::RemotesChanged);
        Ok(id)
    }

    /// Web gateway account node: make `address` a remote signed in with a session
    /// `token` the gateway already verified for `user`. A new remote starts with it; an existing
    /// one that is not signed in takes it and reconnects (`ResumeSession`); a signed-in one
    /// keeps its own session. Returns the remote id.
    pub fn adopt_session(&self, name: &str, address: &str, token: &str, user: &UserInfo) -> RemoteId {
        let existing = self.remotes.lock().unwrap_or_else(|p| p.into_inner()).values().find(|r| r.cfg().address == address).cloned();
        let id = match existing {
            Some(r) => {
                let state = r.state();
                let id = r.cfg().remote_id;
                if matches!(state, RemoteConnState::SignedIn | RemoteConnState::PasswordChangeRequired) && r.conn().is_some() {
                    return id;
                }
                {
                    let mut c = r.cfg.lock().unwrap_or_else(|p| p.into_inner());
                    c.token = Some(token.to_string());
                    c.user = Some(user.clone());
                }
                // Not `AuthFailed` any more: the worker reconnects and resumes with the new token.
                self.set_state(&r, RemoteConnState::Connecting);
                if let Some(c) = r.conn() {
                    c.close();
                }
                r.wake();
                id
            }
            None => {
                let id = inventia_vault::random_id();
                self.spawn_remote(RemoteConfig {
                    remote_id: id.clone(),
                    name: if name.trim().is_empty() { address.to_string() } else { name.trim().to_string() },
                    address: address.to_string(),
                    token: Some(token.to_string()),
                    user: Some(user.clone()),
                    last_sync_ms: None,
                    hub_name: String::new(),
                    registration_open: false,
                });
                id
            }
        };
        self.persist();
        self.notify(SyncNotice::RemotesChanged);
        id
    }

    /// Connection state of `remote_id` (`None` = unknown remote).
    pub fn remote_state(&self, remote_id: &str) -> Option<RemoteConnState> {
        self.remote(remote_id).map(|r| r.state())
    }

    pub fn remove_remote(&self, remote_id: &str) -> Result<(), String> {
        let r = self.remotes.lock().unwrap_or_else(|p| p.into_inner()).remove(remote_id);
        let Some(r) = r else { return Err("Unknown server".into()) };
        r.stop.store(true, Ordering::SeqCst);
        if let Some(c) = r.conn() {
            c.close();
        }
        r.wake();
        self.persist();
        self.notify(SyncNotice::RemotesChanged);
        Ok(())
    }

    /// Signed-in account of a remote (cached; valid offline).
    pub fn user_of(&self, remote_id: &str) -> Option<UserInfo> {
        self.remote(remote_id).and_then(|r| r.cfg().user)
    }

    /// Account key of the permission cache for `remote_id`: the signed-in (or cached, offline)
    /// account's user id, empty when nobody is signed in.
    pub fn account_of(&self, remote_id: &str) -> String {
        self.user_of(remote_id).map(|u| u.user_id).unwrap_or_default()
    }

    /// Permissions the hub last reported for the account now signed in on the document's hub
    /// (`None` = never asked for this account). Local documents: everything.
    pub fn known_permissions(&self, rec: &DocRecord) -> Option<Permissions> {
        if rec.remote_id == LOCAL_REMOTE_ID {
            return Some(Permissions::ALL);
        }
        let account = self.account_of(&rec.remote_id);
        self.vault.cached_permissions(&rec.doc_id, &rec.remote_id, &account).ok().flatten()
    }

    /// Effective permissions of this node's current account on a document: the cached
    /// value for that account; never asked (offline, another account cached it) -> read-only.
    pub fn permissions_of(&self, rec: &DocRecord) -> Permissions {
        self.known_permissions(rec).unwrap_or(Permissions::VIEW)
    }

    /// Store the permissions of the account now signed in on `remote_id` (`None` forgets them).
    pub fn set_my_permissions(&self, doc_id: &str, remote_id: &str, perms: Option<Permissions>) {
        if remote_id == LOCAL_REMOTE_ID {
            return;
        }
        let account = self.account_of(remote_id);
        if let Err(e) = self.vault.set_cached_permissions(doc_id, remote_id, &account, perms) {
            warn!("Caching permissions of {doc_id} failed: {e}");
        }
    }

    pub fn is_online(&self, remote_id: &str) -> bool {
        self.remote(remote_id).is_some_and(|r| r.signed_in())
    }

    pub fn offline_message(&self, remote_id: &str) -> String {
        let name = self.remote(remote_id).map(|r| r.display_name()).unwrap_or_else(|| "The server".into());
        format!("{name} is offline \u{2014} this action needs a connection")
    }

    /// Blocking request on a signed-in hub connection (team / document / ACL operations).
    pub fn request(&self, remote_id: &str, body: SyncRequestBody, timeout: Duration) -> Result<SyncReplyBody, String> {
        let r = self.remote(remote_id).ok_or_else(|| "Unknown server".to_string())?;
        let Some(conn) = r.conn() else { return Err(self.offline_message(remote_id)) };
        if !matches!(r.state(), RemoteConnState::SignedIn) {
            return Err(format!("Sign in to {} first", r.display_name()));
        }
        conn.request(body, timeout).map_err(|e| format!("{} ({e})", self.offline_message(remote_id)))
    }

    /// Register (with `display_name`) or log in; stores token + profile (usable offline).
    pub fn authenticate(
        &self,
        remote_id: &str,
        email: &str,
        password: &str,
        register_display_name: Option<&str>,
    ) -> Result<UserInfo, String> {
        let r = self.remote(remote_id).ok_or_else(|| "Unknown server".to_string())?;
        let conn = self.wait_for_conn(&r, remote_id, Duration::from_secs(5))?;
        let body = match register_display_name {
            Some(dn) => SyncRequestBody::Register {
                email: email.to_string(),
                display_name: dn.to_string(),
                password: password.to_string(),
            },
            None => SyncRequestBody::Login { email: email.to_string(), password: password.to_string() },
        };
        match conn.request(body, REQUEST_TIMEOUT)? {
            SyncReplyBody::AuthOk { token, user } => {
                self.apply_auth_ok(&r, token, user.clone());
                self.persist();
                self.notify(SyncNotice::RemotesChanged);
                Ok(user)
            }
            other => Err(reply_error(&other).unwrap_or_else(|| "Unexpected reply from server".into())),
        }
    }

    /// Stores a fresh session + account. An account with a temporary password goes to
    /// `PasswordChangeRequired` (nothing syncs: the hub refuses everything but `ChangePassword`);
    /// otherwise `SignedIn` with a full sync round queued.
    fn apply_auth_ok(&self, r: &Remote, token: String, user: UserInfo) {
        let must_change = user.must_change_password;
        // The hub drops a connection's subscriptions when its identity changes (anonymous link
        // viewer -> account); the full sync below subscribes again.
        r.subscribed.lock().unwrap_or_else(|p| p.into_inner()).clear();
        {
            let mut c = r.cfg.lock().unwrap_or_else(|p| p.into_inner());
            c.token = Some(token);
            c.user = Some(user);
        }
        if must_change {
            r.signed_in_since_ms.store(i64::MAX, Ordering::SeqCst);
            self.set_state(r, RemoteConnState::PasswordChangeRequired);
            return;
        }
        r.signed_in_since_ms.store(util::now_ms(), Ordering::SeqCst);
        self.set_state(r, RemoteConnState::SignedIn);
        let mut w = r.work.lock().unwrap_or_else(|p| p.into_inner());
        w.full_sync = true;
        r.cv.notify_all();
    }

    /// Server admin signed in on `remote_id`: create an account with a temporary password (it must
    /// be changed at the account's first sign-in). The admin stays signed in; returns the new
    /// account (its own request and reply, never `Register`).
    pub fn create_account(&self, remote_id: &str, email: &str, display_name: &str, temporary_password: &str) -> Result<UserInfo, String> {
        let body = SyncRequestBody::CreateAccount {
            email: email.to_string(),
            display_name: display_name.to_string(),
            temporary_password: temporary_password.to_string(),
        };
        match self.request(remote_id, body, REQUEST_TIMEOUT)? {
            SyncReplyBody::AccountCreated { user } => Ok(user),
            other => Err(reply_error(&other).unwrap_or_else(|| "Unexpected reply from server".into())),
        }
    }

    /// Display name / picture of the account signed in on `remote_id`; the hub validates and
    /// re-encodes, and the fresh account replaces the cached one.
    pub fn update_profile(&self, remote_id: &str, patch: ProfilePatch) -> Result<UserInfo, String> {
        if let AvatarChange::Set(bytes) = &patch.avatar
            && bytes.len() > MAX_AVATAR_UPLOAD_BYTES
        {
            return Err(format!("The picture is larger than {} KiB", MAX_AVATAR_UPLOAD_BYTES / 1024));
        }
        let r = self.remote(remote_id).ok_or_else(|| "Unknown server".to_string())?;
        match self.request(remote_id, SyncRequestBody::UpdateProfile { patch }, REQUEST_TIMEOUT)? {
            SyncReplyBody::Users(mut users) if users.len() == 1 => {
                let user = users.remove(0);
                r.cfg.lock().unwrap_or_else(|p| p.into_inner()).user = Some(user.clone());
                self.persist();
                self.notify(SyncNotice::RemotesChanged);
                Ok(user)
            }
            other => Err(reply_error(&other).unwrap_or_else(|| "Unexpected reply from server".into())),
        }
    }

    /// Change the password of the account signed in on `remote_id` (also allowed, and required,
    /// in `PasswordChangeRequired`). The hub keeps this session and revokes the others.
    pub fn change_password(&self, remote_id: &str, current: &str, new: &str) -> Result<UserInfo, String> {
        let r = self.remote(remote_id).ok_or_else(|| "Unknown server".to_string())?;
        let Some(conn) = r.conn() else { return Err(self.offline_message(remote_id)) };
        if !matches!(r.state(), RemoteConnState::SignedIn | RemoteConnState::PasswordChangeRequired) {
            return Err(format!("Sign in to {} first", r.display_name()));
        }
        let body = SyncRequestBody::ChangePassword { current_password: current.to_string(), new_password: new.to_string() };
        match conn.request(body, REQUEST_TIMEOUT)? {
            SyncReplyBody::AuthOk { token, user } => {
                self.apply_auth_ok(&r, token, user.clone());
                self.persist();
                self.notify(SyncNotice::RemotesChanged);
                Ok(user)
            }
            other => Err(reply_error(&other).unwrap_or_else(|| "Unexpected reply from server".into())),
        }
    }

    pub fn logout(&self, remote_id: &str) -> Result<(), String> {
        let r = self.remote(remote_id).ok_or_else(|| "Unknown server".to_string())?;
        if let Some(c) = r.conn() {
            let _ = c.request(SyncRequestBody::Logout, Duration::from_secs(5));
        }
        {
            let mut c = r.cfg.lock().unwrap_or_else(|p| p.into_inner());
            c.token = None;
            c.user = None;
        }
        r.signed_in_since_ms.store(i64::MAX, Ordering::SeqCst);
        let st = if r.conn().is_some() { RemoteConnState::Connected } else { RemoteConnState::Disconnected };
        self.set_state(&r, st);
        r.subscribed.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.persist();
        self.notify(SyncNotice::RemotesChanged);
        Ok(())
    }

    /// Local commit on `doc`: push after the debounce.
    pub fn notify_local_commit(&self, doc_id: &str) {
        if let Some(rec) = self.vault.get_document(doc_id).ok().flatten()
            && rec.remote_id != LOCAL_REMOTE_ID
            && let Some(r) = self.remote(&rec.remote_id)
        {
            r.schedule(doc_id, PUSH_DEBOUNCE);
        }
    }

    /// Force a sync round of a document.
    pub fn sync_now(&self, doc_id: &str) {
        if let Some(rec) = self.vault.get_document(doc_id).ok().flatten()
            && let Some(r) = self.remote(&rec.remote_id)
        {
            r.schedule(doc_id, Duration::ZERO);
        }
    }

    pub fn doc_opened(&self, doc_id: &str, branch: Option<&str>) {
        self.open_docs.lock().unwrap_or_else(|p| p.into_inner()).insert(doc_id.to_string());
        if let Some(b) = branch {
            self.open_branches.lock().unwrap_or_else(|p| p.into_inner()).insert((doc_id.to_string(), b.to_string()));
        }
        self.sync_now(doc_id);
    }

    pub fn doc_closed(&self, doc_id: &str, branch: Option<&str>, still_open_doc: bool) {
        if !still_open_doc {
            self.open_docs.lock().unwrap_or_else(|p| p.into_inner()).remove(doc_id);
            // An anonymous link viewer stops following it (the hub allows only a few per
            // connection); the worker sends the Unsubscribe.
            if let Some(rec) = self.vault.get_document(doc_id).ok().flatten()
                && let Some(r) = self.remote(&rec.remote_id)
                && !r.signed_in()
                && r.subscribed.lock().unwrap_or_else(|p| p.into_inner()).contains(doc_id)
            {
                let mut w = r.work.lock().unwrap_or_else(|p| p.into_inner());
                w.unsubscribe.insert(doc_id.to_string());
                r.cv.notify_all();
            }
        }
        if let Some(b) = branch {
            self.open_branches.lock().unwrap_or_else(|p| p.into_inner()).remove(&(doc_id.to_string(), b.to_string()));
        }
    }

    /// Mark a newly created (or moved) document for upload to its hub.
    pub fn mark_pending_upload(&self, doc_id: &str) {
        let _ = self.vault.kv_set(&kv_pending_upload(doc_id), Some("1"));
        self.sync_now(doc_id);
    }

    /// The document was created (or moved) for a hub and has not been uploaded yet: the hub
    /// does not know it.
    pub fn pending_upload(&self, doc_id: &str) -> bool {
        self.vault.kv_get(&kv_pending_upload(doc_id)).ok().flatten().is_some()
    }

    /// Queue a branch deletion to replay on the hub.
    pub fn queue_branch_delete(&self, doc_id: &str, name: &str) {
        let tracking = self.vault.remote_refs(doc_id).ok().flatten();
        let Some(expected) = tracking.and_then(|t| t.branches.into_iter().find(|(n, _)| n == name).map(|(_, h)| h)) else {
            return;
        };
        let mut ops = self.pending_ops(doc_id);
        ops.push(RefOp::DeleteBranch { name: name.to_string(), expected });
        self.save_pending_ops(doc_id, &ops);
        self.notify_local_commit(doc_id);
    }

    fn pending_ops(&self, doc_id: &str) -> Vec<RefOp> {
        self.vault
            .kv_get(&kv_pending_ops(doc_id))
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn save_pending_ops(&self, doc_id: &str, ops: &[RefOp]) {
        let v = if ops.is_empty() { None } else { serde_json::to_string(ops).ok() };
        let _ = self.vault.kv_set(&kv_pending_ops(doc_id), v.as_deref());
    }

    /// True if `head` is (or is being) published to the hub; such commits must not be amended.
    pub fn is_published(&self, doc_id: &str, _branch: &str, head: Option<&str>) -> bool {
        let Some(head) = head else { return false };
        if self.pushing.lock().unwrap_or_else(|p| p.into_inner()).contains(head) {
            return true;
        }
        let Some(tracking) = self.vault.remote_refs(doc_id).ok().flatten() else { return false };
        tracking
            .branches
            .iter()
            .map(|(_, h)| h)
            .chain(tracking.versions.iter().map(|v| &v.commit))
            .any(|h| h == head || self.vault.is_ancestor(head, h).unwrap_or(false))
    }

    fn tracking_have(&self, doc_id: &str) -> Vec<ObjectHash> {
        let t = self.vault.remote_refs(doc_id).ok().flatten();
        let mut have: Vec<ObjectHash> = Vec::new();
        if let Some(t) = t {
            have.extend(t.branches.into_iter().map(|(_, h)| h));
            have.extend(t.versions.into_iter().map(|v| v.commit));
        }
        have.sort();
        have.dedup();
        have
    }

    /// Commits on the local `branch` head not yet on the hub.
    pub fn unpushed_count(&self, rec: &DocRecord, _branch: &str, head: Option<&str>) -> u32 {
        if rec.remote_id == LOCAL_REMOTE_ID || local_branch_owner(_branch).is_some() {
            return 0;
        }
        let Some(head) = head else { return 0 };
        let have = self.tracking_have(&rec.doc_id);
        self.vault
            .commits_between(&[head.to_string()], &have, 100_000)
            .map(|(c, _)| c.len() as u32)
            .unwrap_or(0)
    }

    /// Sync state of a document as shown in listings / the status bar.
    pub fn doc_state(&self, rec: &DocRecord) -> DocSyncState {
        if rec.remote_id == LOCAL_REMOTE_ID {
            return DocSyncState::LocalOnly;
        }
        let doc = &rec.doc_id;
        let local = self.vault.refs(doc).ok();
        if let Some(b) = self.vault.kv_get(&kv_conflict(doc)).ok().flatten() {
            let exists = local.as_ref().is_some_and(|l| l.branches.iter().any(|(n, _)| n == &b));
            if exists {
                return DocSyncState::Conflict { branch: b };
            }
            let _ = self.vault.kv_set(&kv_conflict(doc), None);
        }
        if let Some(e) = self.vault.kv_get(&kv_error(doc)).ok().flatten() {
            return DocSyncState::Error { message: e };
        }
        let Some(local) = local.filter(|l| !l.branches.is_empty()) else {
            return DocSyncState::NotCached;
        };
        let have = self.tracking_have(doc);
        let heads: Vec<ObjectHash> =
            local.branches.iter().filter(|(n, _)| local_branch_owner(n).is_none()).map(|(_, h)| h.clone()).collect();
        let unpushed = self.vault.commits_between(&heads, &have, 100_000).map(|(c, _)| c.len() as u32).unwrap_or(0);
        if self.pending_upload(doc) || unpushed > 0 {
            return DocSyncState::PendingUpload { commits: unpushed.max(1) };
        }
        if let Some(t) = self.vault.remote_refs(doc).ok().flatten() {
            for (name, rh) in &t.branches {
                match local.branches.iter().find(|(n, _)| n == name) {
                    Some((_, lh)) if lh == rh || self.vault.is_ancestor(rh, lh).unwrap_or(false) => {}
                    _ => return DocSyncState::UpdateAvailable,
                }
            }
        }
        DocSyncState::Synced
    }

    pub fn send_presence(&self, remote_id: &str, doc_id: &str, presence: PresenceInfo) {
        if let Some(r) = self.remote(remote_id)
            && r.signed_in()
            && let Some(c) = r.conn()
        {
            c.send_oneway(SyncRequestBody::Presence { doc_id: doc_id.to_string(), presence });
        }
    }

    /// Ask the hub of `doc_id` for a commit in the background (reference resolution).
    pub fn fetch_background(&self, doc_id: &str, commit: &str) {
        let remote = self
            .vault
            .get_document(doc_id)
            .ok()
            .flatten()
            .and_then(|rec| self.remote(&rec.remote_id))
            .or_else(|| {
                // Unknown document: try every signed-in hub.
                self.remotes.lock().unwrap_or_else(|p| p.into_inner()).values().find(|r| r.signed_in()).cloned()
            });
        if let Some(r) = remote {
            let mut w = r.work.lock().unwrap_or_else(|p| p.into_inner());
            w.fetch.entry(doc_id.to_string()).or_default().insert(commit.to_string());
            r.cv.notify_all();
        }
    }

    /// Make sure the document record exists locally, asking signed-in hubs (`GetDocument`).
    pub fn discover_document(&self, doc_id: &str) -> Option<DocRecord> {
        if let Some(rec) = self.vault.get_document(doc_id).ok().flatten() {
            return Some(rec);
        }
        let remotes: Vec<Arc<Remote>> = self.remotes.lock().unwrap_or_else(|p| p.into_inner()).values().cloned().collect();
        for r in remotes {
            if !r.signed_in() {
                continue;
            }
            let Some(c) = r.conn() else { continue };
            let rid = r.cfg().remote_id;
            if let Ok(SyncReplyBody::Document(info)) =
                c.request(SyncRequestBody::GetDocument { doc_id: doc_id.to_string() }, REQUEST_TIMEOUT)
            {
                let rec = self.cache_document_info(&rid, &info);
                return Some(rec);
            }
        }
        None
    }

    /// Like [`Self::discover_document`], but a cached hub document whose hub is signed in is
    /// re-read from the hub first (`GetDocument`), so the record and the current account's
    /// permissions are fresh. Refused on the hub -> no permissions for this account;
    /// unknown -> forgotten. Offline: the cached record.
    pub fn refresh_document(&self, doc_id: &str) -> Option<DocRecord> {
        let Some(rec) = self.vault.get_document(doc_id).ok().flatten() else {
            return self.discover_document(doc_id);
        };
        if rec.remote_id == LOCAL_REMOTE_ID || self.pending_upload(doc_id) {
            return Some(rec);
        }
        let Some(r) = self.remote(&rec.remote_id).filter(|r| r.signed_in()) else { return Some(rec) };
        let Some(c) = r.conn() else { return Some(rec) };
        match c.request(SyncRequestBody::GetDocument { doc_id: doc_id.to_string() }, REQUEST_TIMEOUT) {
            Ok(SyncReplyBody::Document(info)) => Some(self.cache_document_info(&rec.remote_id, &info)),
            Ok(SyncReplyBody::Error { code: SyncErrorCode::NotFound, .. }) => self.forget_document(doc_id),
            Ok(SyncReplyBody::Error { code: SyncErrorCode::Forbidden, .. }) => {
                self.set_my_permissions(doc_id, &rec.remote_id, Some(Permissions::NONE));
                Some(rec)
            }
            _ => Some(rec),
        }
    }

    /// The hub of a cached document no longer knows it (deleted or purged): keep the
    /// local copy but mark it trashed and inaccessible, so listings drop it. Returns the
    /// updated record.
    pub fn forget_document(&self, doc_id: &str) -> Option<DocRecord> {
        let mut r = self.vault.get_document(doc_id).ok().flatten()?;
        if r.remote_id == LOCAL_REMOTE_ID {
            return Some(r);
        }
        r.trashed = true;
        if let Err(e) = self.vault.upsert_document(&r) {
            warn!("Forgetting document {doc_id} failed: {e}");
        }
        self.set_my_permissions(doc_id, &r.remote_id, Some(Permissions::NONE));
        Some(r)
    }

    /// Store hub metadata in the local record cache (keeps local-only flags) and the
    /// permissions it reports for the account signed in on `remote_id`.
    pub fn cache_document_info(&self, remote_id: &str, info: &DocumentInfo) -> DocRecord {
        let existing = self.vault.get_document(&info.doc_id).ok().flatten();
        let rec = DocRecord {
            doc_id: info.doc_id.clone(),
            name: info.name.clone(),
            description: info.description.clone(),
            owner: info.owner.clone(),
            remote_id: remote_id.to_string(),
            created_at_ms: info.created_at_ms,
            modified_at_ms: info.modified_at_ms,
            modified_by: info.modified_by.clone(),
            is_public: info.is_public,
            is_library: info.is_library,
            trashed: info.trashed,
            default_branch: if info.default_branch.is_empty() { "main".into() } else { info.default_branch.clone() },
            available_offline: existing.as_ref().is_some_and(|e| e.available_offline),
        };
        if existing.as_ref() != Some(&rec)
            && let Err(e) = self.vault.upsert_document(&rec)
        {
            warn!("Caching document {} failed: {e}", info.doc_id);
        }
        if self.known_permissions(&rec) != Some(info.my_permissions) {
            self.set_my_permissions(&rec.doc_id, remote_id, Some(info.my_permissions));
        }
        rec
    }

    /// Blocking: make `commit` of `doc_id` (or the whole document when `None`) available
    /// locally. Must not be called with a session lock held. Without a session on the document's
    /// hub the fetch is anonymous (public documents only) and read-only.
    pub fn ensure_available_blocking(&self, doc_id: &str, commit: Option<&str>) -> Result<(), String> {
        let rec = self.discover_document(doc_id).ok_or_else(|| "Document not found on any signed-in server".to_string())?;
        if rec.remote_id == LOCAL_REMOTE_ID {
            return Ok(());
        }
        let r = self.remote(&rec.remote_id).ok_or_else(|| "The document's server is not configured".to_string())?;
        let conn = r.conn().ok_or_else(|| self.offline_message(&rec.remote_id))?;
        if !r.signed_in() && commit.is_none() {
            return self.pull_doc(&r, &conn, doc_id);
        }
        match commit {
            Some(c) => {
                let _g = self.doc_lock(doc_id);
                let _g = _g.lock().unwrap_or_else(|p| p.into_inner());
                let fetched = self.fetch_closure(&conn, doc_id, &[c.to_string()])?;
                if fetched {
                    self.notify(SyncNotice::ObjectsArrived(doc_id.to_string()));
                }
                Ok(())
            }
            None => self.sync_doc(&r, &conn, doc_id),
        }
    }

    /// The remote's live connection, waiting up to `timeout` for a (re)connecting worker.
    fn wait_for_conn(&self, r: &Remote, remote_id: &str, timeout: Duration) -> Result<Arc<HubConn>, String> {
        if let Some(c) = r.conn() {
            return Ok(c);
        }
        r.wake();
        let t0 = Instant::now();
        loop {
            if let Some(c) = r.conn() {
                return Ok(c);
            }
            if t0.elapsed() > timeout {
                return Err(self.offline_message(remote_id));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Blocking: fetch `doc_id` from the hub `remote_id` for opening through a document link.
    /// Signed in: a normal sync round. Not signed in: the hub answers anonymously for public
    /// documents only (`ANONYMOUS_PERMISSION_CAP`), and the document is pulled read-only.
    pub fn fetch_linked_document(&self, remote_id: &str, doc_id: &str) -> Result<DocRecord, String> {
        let r = self.remote(remote_id).ok_or_else(|| "Unknown server".to_string())?;
        let conn = self.wait_for_conn(&r, remote_id, Duration::from_secs(10))?;
        // A stored session is being resumed by the worker: wait for it rather than asking
        // anonymously (which would refuse non-public documents this account can open).
        let t0 = Instant::now();
        while r.cfg().token.is_some() && !r.signed_in() && conn.is_alive() && t0.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(50));
        }
        let info = match conn.request(SyncRequestBody::GetDocument { doc_id: doc_id.to_string() }, REQUEST_TIMEOUT)? {
            SyncReplyBody::Document(info) => info,
            SyncReplyBody::Error { code: SyncErrorCode::NotAuthenticated, .. } => {
                return Err(format!("This document is not public. Sign in to {} to open it.", r.display_name()));
            }
            other => return Err(reply_error(&other).unwrap_or_else(|| "Unexpected reply from server".into())),
        };
        if let Some(existing) = self.vault.get_document(doc_id).map_err(|e| e.to_string())?
            && existing.remote_id != remote_id
        {
            return Err("A different document with this id already exists on this computer".into());
        }
        let rec = self.cache_document_info(remote_id, &info);
        if r.signed_in() {
            self.sync_doc(&r, &conn, doc_id)?;
        } else {
            self.pull_doc(&r, &conn, doc_id)?;
            self.subscribe_anonymously(&r, &conn, doc_id);
        }
        Ok(rec)
    }

    /// Follows a public document live without a session. The hub refuses non-public
    /// documents and enforces small caps; a refusal only means no live updates (reopening the
    /// link still pulls the latest version).
    fn subscribe_anonymously(&self, remote: &Remote, conn: &HubConn, doc_id: &str) {
        if remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).contains(doc_id) {
            return;
        }
        match conn.request(SyncRequestBody::Subscribe { doc_ids: vec![doc_id.to_string()] }, REQUEST_TIMEOUT) {
            Ok(SyncReplyBody::Ok) => {
                remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).insert(doc_id.to_string());
            }
            Ok(other) => info!("No live updates for linked document {doc_id}: {}", reply_error(&other).unwrap_or_default()),
            Err(e) => info!("No live updates for linked document {doc_id}: {e}"),
        }
    }

    /// Read-only pull for a connection without a session (anonymous public-document access):
    /// fetch refs + objects, add missing versions / branches and fast-forward local branches.
    /// Never pushes, never deletes, never touches cached permissions or sync errors.
    fn pull_doc(&self, remote: &Remote, conn: &HubConn, doc_id: &str) -> Result<(), String> {
        let lock = self.doc_lock(doc_id);
        let _g = lock.lock().unwrap_or_else(|p| p.into_inner());
        let vault = &self.vault;
        let refs = match conn.request(SyncRequestBody::GetRefs { doc_id: doc_id.to_string() }, REQUEST_TIMEOUT)? {
            SyncReplyBody::Refs(r) => r,
            SyncReplyBody::Error { code: SyncErrorCode::NotAuthenticated, .. } => {
                return Err(format!("This document is not public. Sign in to {} to open it.", remote.display_name()));
            }
            other => return Err(reply_error(&other).unwrap_or_else(|| "unexpected GetRefs reply".into())),
        };
        let mut heads: Vec<ObjectHash> = refs.branches.iter().map(|(_, h)| h.clone()).collect();
        heads.extend(refs.versions.iter().map(|v| v.commit.clone()));
        heads.sort();
        heads.dedup();
        let fetched = self.fetch_closure(conn, doc_id, &heads)?;
        vault.set_remote_refs(&refs).map_err(|e| e.to_string())?;
        let local = vault.refs(doc_id).map_err(|e| e.to_string())?;
        let mut changed = false;
        for v in &refs.versions {
            if !local.versions.iter().any(|lv| lv.name == v.name)
                && let Ok(Ok(())) = vault.apply_ref_ops(doc_id, &[RefOp::CreateVersion { version: v.clone() }])
            {
                changed = true;
            }
        }
        for (name, rh) in &refs.branches {
            let expected = match local.branches.iter().find(|(n, _)| n == name) {
                None => None,
                Some((_, lh)) if lh == rh => continue,
                Some((_, lh)) if vault.is_ancestor(lh, rh).map_err(|e| e.to_string())? => Some(lh.clone()),
                // Diverged local work is left alone.
                Some(_) => continue,
            };
            let op = RefOp::SetBranch { name: name.clone(), expected, new: rh.clone() };
            if let Ok(Ok(())) = vault.apply_ref_ops(doc_id, &[op]) {
                changed = true;
            }
        }
        if fetched {
            self.notify(SyncNotice::ObjectsArrived(doc_id.to_string()));
        }
        if changed {
            self.notify(SyncNotice::BranchesChanged(doc_id.to_string()));
        }
        self.notify(SyncNotice::DocSyncState(doc_id.to_string()));
        Ok(())
    }

    fn doc_lock(&self, doc_id: &str) -> Arc<Mutex<()>> {
        Arc::clone(
            self.doc_locks
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(doc_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    // ---- sync internals -----------------------------------------------------------------------

    fn relevant_docs(&self, remote_id: &str) -> Vec<DocId> {
        let open = self.open_docs.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let mut out = Vec::new();
        for rec in self.vault.list_documents().unwrap_or_default() {
            if rec.remote_id != remote_id {
                continue;
            }
            let doc = &rec.doc_id;
            let relevant = open.contains(doc) || rec.available_offline || self.pending_upload(doc) || {
                let local = self.vault.refs(doc).ok();
                let tracking = self.vault.remote_refs(doc).ok().flatten();
                let shared = |b: &[(String, ObjectHash)]| -> Vec<(String, ObjectHash)> {
                    b.iter().filter(|(n, _)| local_branch_owner(n).is_none()).cloned().collect()
                };
                match (local, tracking) {
                    (Some(l), Some(t)) => shared(&l.branches) != t.branches || l.versions.len() != t.versions.len(),
                    (Some(l), None) => !shared(&l.branches).is_empty(),
                    _ => false,
                }
            } || !self.pending_ops(doc).is_empty();
            if relevant {
                out.push(doc.clone());
            }
        }
        out
    }

    fn subscribe(&self, remote: &Remote, conn: &HubConn, docs: &[DocId]) {
        let new: Vec<DocId> = {
            let s = remote.subscribed.lock().unwrap_or_else(|p| p.into_inner());
            docs.iter().filter(|d| !s.contains(*d)).cloned().collect()
        };
        if new.is_empty() {
            return;
        }
        if let Ok(SyncReplyBody::Ok) = conn.request(SyncRequestBody::Subscribe { doc_ids: new.clone() }, REQUEST_TIMEOUT) {
            remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).extend(new);
        }
    }

    fn full_sync(&self, remote: &Remote, conn: &HubConn) {
        let docs = self.relevant_docs(&remote.cfg().remote_id);
        let sub: Vec<DocId> = docs.iter().filter(|d| !self.pending_upload(d)).cloned().collect();
        self.subscribe(remote, conn, &sub);
        for d in docs {
            if let Err(e) = self.sync_doc(remote, conn, &d) {
                warn!("Sync of {d} failed: {e}");
            }
        }
    }

    /// Fetch every object needed to materialize `heads`. Returns whether anything was stored.
    fn fetch_closure(&self, conn: &HubConn, doc_id: &str, heads: &[ObjectHash]) -> Result<bool, String> {
        let mut fetched = false;
        let needs = |h: &ObjectHash| -> Vec<ObjectHash> { self.vault.missing_closure(h).unwrap_or_else(|_| vec![h.clone()]) };
        let wanted: Vec<ObjectHash> = heads.iter().filter(|h| !needs(h).is_empty()).cloned().collect();
        if wanted.is_empty() {
            return Ok(false);
        }
        // Batch the commit chain first (1 round trip), then the content.
        let mut have: Vec<ObjectHash> = self.vault.refs(doc_id).map(|r| r.branches.into_iter().map(|(_, h)| h).collect()).unwrap_or_default();
        have.extend(self.tracking_have(doc_id));
        have.retain(|h| self.vault.has_object(h).unwrap_or(false));
        if let Ok(SyncReplyBody::Commits { objects, .. }) = conn.request(
            SyncRequestBody::FetchCommits { doc_id: doc_id.to_string(), heads: wanted.clone(), have, limit: 2000 },
            REQUEST_TIMEOUT,
        ) && !objects.is_empty()
        {
            self.vault.put_wire_objects(&objects).map_err(|e| e.to_string())?;
            fetched = true;
        }
        for _round in 0..100_000 {
            let mut missing: BTreeSet<ObjectHash> = BTreeSet::new();
            for h in &wanted {
                missing.extend(needs(h));
            }
            if missing.is_empty() {
                return Ok(fetched);
            }
            let list: Vec<ObjectHash> = missing.into_iter().collect();
            let mut progress = false;
            for chunk in list.chunks(FETCH_CHUNK) {
                match conn.request(
                    SyncRequestBody::FetchObjects { doc_id: doc_id.to_string(), hashes: chunk.to_vec() },
                    REQUEST_TIMEOUT,
                )? {
                    SyncReplyBody::Objects { objects: objs, .. } => {
                        if !objs.is_empty() {
                            self.vault.put_wire_objects(&objs).map_err(|e| e.to_string())?;
                            progress = true;
                            fetched = true;
                        }
                    }
                    other => return Err(reply_error(&other).unwrap_or_else(|| "unexpected FetchObjects reply".into())),
                }
            }
            if !progress {
                return Err("the server is missing objects of this document".into());
            }
        }
        Ok(fetched)
    }

    /// Upload every commit reachable from `head` that the hub lacks (plus their content).
    fn upload_closure(&self, conn: &HubConn, doc_id: &str, head: &str) -> Result<(), PushError> {
        let have = self.tracking_have(doc_id);
        let (commits, _) = self
            .vault
            .commits_between(&[head.to_string()], &have, 10_000_000)
            .map_err(|e| e.to_string())?;
        if commits.is_empty() {
            return Ok(());
        }
        let mut content: BTreeSet<ObjectHash> = BTreeSet::new();
        for c in &commits {
            content.extend(self.vault.commit_content_hashes(&c.hash).map_err(|e| e.to_string())?);
        }
        let content: Vec<ObjectHash> = content.into_iter().collect();
        let mut objects = self.vault.export_objects(&content).map_err(|e| e.to_string())?;
        objects.extend(commits);
        let mut batch: Vec<WireObject> = Vec::new();
        let mut size = 0usize;
        let flush = |batch: &mut Vec<WireObject>| -> Result<(), PushError> {
            if batch.is_empty() {
                return Ok(());
            }
            let objs = std::mem::take(batch);
            match conn.request(SyncRequestBody::PutObjects { doc_id: doc_id.to_string(), objects: objs }, REQUEST_TIMEOUT)? {
                SyncReplyBody::Error { code: SyncErrorCode::Forbidden, message } => Err(PushError::Refused(message)),
                SyncReplyBody::Error { message, .. } => Err(PushError::Failed(message)),
                _ => Ok(()),
            }
        };
        for o in objects {
            size += o.bytes.len() + 96;
            batch.push(o);
            if size >= PUT_CHUNK_BYTES {
                flush(&mut batch)?;
                size = 0;
            }
        }
        flush(&mut batch)
    }

    fn update_tracking_branch(&self, doc_id: &str, name: &str, head: Option<&str>) {
        let mut t = self.vault.remote_refs(doc_id).ok().flatten().unwrap_or(RefsSnapshot {
            doc_id: doc_id.to_string(),
            branches: Vec::new(),
            versions: Vec::new(),
        });
        t.branches.retain(|(n, _)| n != name);
        if let Some(h) = head {
            t.branches.push((name.to_string(), h.to_string()));
            t.branches.sort();
        }
        let _ = self.vault.set_remote_refs(&t);
    }

    /// CAS push of a branch (see [`Pushed`]).
    fn push_branch(
        &self,
        conn: &HubConn,
        doc_id: &str,
        name: &str,
        local_head: &str,
        expected: Option<&str>,
    ) -> Result<Pushed, String> {
        self.pushing.lock().unwrap_or_else(|p| p.into_inner()).insert(local_head.to_string());
        let res = (|| {
            match self.upload_closure(conn, doc_id, local_head) {
                Ok(()) => {}
                Err(PushError::Refused(m)) => return Ok(Pushed::Refused(m)),
                Err(PushError::Failed(m)) => return Err(m),
            }
            let op = RefOp::SetBranch {
                name: name.to_string(),
                expected: expected.map(str::to_string),
                new: local_head.to_string(),
            };
            match conn.request(SyncRequestBody::UpdateRefs { doc_id: doc_id.to_string(), ops: vec![op] }, REQUEST_TIMEOUT)? {
                SyncReplyBody::RefsRejected { current, .. } => {
                    let _ = self.vault.set_remote_refs(&current);
                    Ok(Pushed::Rejected)
                }
                SyncReplyBody::Error { code: SyncErrorCode::Forbidden, message } => Ok(Pushed::Refused(message)),
                SyncReplyBody::Error { message, .. } => Err(message),
                SyncReplyBody::Refs(current) => {
                    let _ = self.vault.set_remote_refs(&current);
                    Ok(Pushed::Accepted)
                }
                _ => {
                    self.update_tracking_branch(doc_id, name, Some(local_head));
                    Ok(Pushed::Accepted)
                }
            }
        })();
        self.pushing.lock().unwrap_or_else(|p| p.into_inner()).remove(local_head);
        res
    }

    /// May the account now signed in on `rec`'s hub see / open / merge branch `name`? Local-only
    /// branches belong to one account.
    pub fn branch_visible(&self, rec: &DocRecord, name: &str) -> bool {
        match local_branch_owner(name) {
            None => true,
            Some(owner) => rec.remote_id != LOCAL_REMOTE_ID && owner == self.account_of(&rec.remote_id),
        }
    }

    /// Author of the newest commit on `head` that is not on the hub (as last seen) and was made
    /// by an account other than `me` (the offline "local" profile counts as nobody's).
    fn unpushed_foreign_author(&self, doc_id: &str, head: &str, me: &str) -> Option<String> {
        let v = &self.vault;
        let mut tips = self.tracking_have(doc_id);
        tips.retain(|t| v.has_object(t).unwrap_or(false));
        if tips.iter().any(|t| t == head || v.is_ancestor(head, t).unwrap_or(false)) {
            return None;
        }
        // Stop the walk at the merge bases with the hub's heads (the unpushed part only).
        let mut have = tips.clone();
        for t in &tips {
            if let Ok(Some(mb)) = v.merge_base(head, t) {
                have.push(mb);
            }
        }
        let (commits, _) = v.commits_between(&[head.to_string()], &have, 1_000_000).ok()?;
        for c in commits {
            let Ok(ci) = v.read_commit(&c.hash) else { continue };
            let author = ci.commit.author_id;
            if author == me || author == LOCAL_AUTHOR {
                continue;
            }
            if tips.iter().any(|t| v.is_ancestor(&c.hash, t).unwrap_or(false)) {
                continue; // already on the hub (criss-cross history)
            }
            return Some(author);
        }
        None
    }

    /// Move `name` (at `local_head`) to the local-only branch of `owner` and put `name` back on
    /// the hub head (or delete it when the hub has no such branch). `Ok(None)`: the branch moved
    /// meanwhile, try again.
    fn park_branch(
        &self,
        doc_id: &str,
        name: &str,
        local_head: &str,
        remote_head: Option<&str>,
        owner: &str,
    ) -> Result<Option<String>, String> {
        let v = &self.vault;
        let base = format!("{LOCAL_BRANCH_PREFIX}{owner}/{name}-{}", util::compact_timestamp_ms(util::now_ms()));
        let existing = v.refs(doc_id).map_err(|e| e.to_string())?;
        let mut parked = base.clone();
        let mut n = 2;
        while existing.branches.iter().any(|(b, _)| *b == parked) {
            parked = format!("{base}-{n}");
            n += 1;
        }
        let remote_head = remote_head.filter(|r| v.missing_closure(r).map(|m| m.is_empty()).unwrap_or(false));
        let reset = match remote_head {
            Some(r) => RefOp::SetBranch { name: name.to_string(), expected: Some(local_head.to_string()), new: r.to_string() },
            None => RefOp::DeleteBranch { name: name.to_string(), expected: local_head.to_string() },
        };
        let keep = RefOp::SetBranch { name: parked.clone(), expected: None, new: local_head.to_string() };
        match v.apply_ref_ops(doc_id, &[keep, reset]) {
            Ok(Ok(())) => {
                info!("Unpushable commits of \"{name}\" ({doc_id}) moved to local branch {parked}");
                Ok(Some(parked))
            }
            Ok(Err(_)) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Move commits another account left unpushed off every shared branch of `doc_id` (to that
    /// account's local-only branch), so the account signed in now never sees, builds on or pushes
    /// them. Returns whether any branch moved. Takes the document's sync lock.
    pub fn park_foreign_commits(&self, doc_id: &str) -> bool {
        let lock = self.doc_lock(doc_id);
        let _g = lock.lock().unwrap_or_else(|p| p.into_inner());
        let changed = self.park_foreign_locked(doc_id).unwrap_or_else(|e| {
            warn!("Checking unpushed commits of {doc_id} failed: {e}");
            false
        });
        if changed {
            self.notify(SyncNotice::BranchesChanged(doc_id.to_string()));
            self.notify(SyncNotice::DocSyncState(doc_id.to_string()));
        }
        changed
    }

    fn park_foreign_locked(&self, doc_id: &str) -> Result<bool, String> {
        let v = &self.vault;
        let Some(rec) = v.get_document(doc_id).map_err(|e| e.to_string())? else { return Ok(false) };
        if rec.remote_id == LOCAL_REMOTE_ID {
            return Ok(false);
        }
        let me = self.account_of(&rec.remote_id);
        let tracking = v.remote_refs(doc_id).map_err(|e| e.to_string())?;
        let mut changed = false;
        for (name, l) in v.refs(doc_id).map_err(|e| e.to_string())?.branches {
            if local_branch_owner(&name).is_some() {
                continue;
            }
            let Some(owner) = self.unpushed_foreign_author(doc_id, &l, &me) else { continue };
            let r = tracking.as_ref().and_then(|t| t.branches.iter().find(|(n, _)| *n == name).map(|(_, h)| h.clone()));
            if self.park_branch(doc_id, &name, &l, r.as_deref(), &owner)?.is_some() {
                changed = true;
            }
        }
        Ok(changed)
    }

    /// The hub refused a push of `name`: the commits are this account's but not its to share
    /// (no edit rights): keep them on its local-only branch, show the hub head.
    fn park_refused(
        &self,
        rec: &DocRecord,
        name: &str,
        local_head: &str,
        remote_head: Option<&str>,
        message: &str,
        out: &mut DocOutcome,
    ) -> Result<(), String> {
        let me = self.account_of(&rec.remote_id);
        let owner = if me.is_empty() { LOCAL_AUTHOR.to_string() } else { me };
        match self.park_branch(&rec.doc_id, name, local_head, remote_head, &owner)? {
            Some(parked) => {
                out.branches_changed = true;
                out.refused = Some(format!(
                    "The server refused these changes ({message}). They were moved to the local branch \"{parked}\" and are not synced."
                ));
            }
            None => out.retry = true,
        }
        Ok(())
    }

    fn author(&self, remote: &Remote) -> (String, String) {
        match remote.cfg().user {
            Some(u) => (u.user_id, u.email),
            None => ("local".into(), crate::node::local_profile_email()),
        }
    }

    /// One full pull/reconcile/push round for a document (serialized per document).
    pub(crate) fn sync_doc(&self, remote: &Remote, conn: &HubConn, doc_id: &str) -> Result<(), String> {
        let lock = self.doc_lock(doc_id);
        let _g = lock.lock().unwrap_or_else(|p| p.into_inner());
        let res = self.sync_doc_locked(remote, conn, doc_id);
        match &res {
            Ok(()) => {
                let _ = self.vault.kv_set(&kv_error(doc_id), None);
                {
                    let mut c = remote.cfg.lock().unwrap_or_else(|p| p.into_inner());
                    c.last_sync_ms = Some(util::now_ms());
                }
                self.persist();
            }
            Err(e) => {
                if conn.is_alive() {
                    let _ = self.vault.kv_set(&kv_error(doc_id), Some(e));
                }
            }
        }
        self.notify(SyncNotice::DocSyncState(doc_id.to_string()));
        res
    }

    fn sync_doc_locked(&self, remote: &Remote, conn: &HubConn, doc_id: &str) -> Result<(), String> {
        let Some(rec) = self.vault.get_document(doc_id).map_err(|e| e.to_string())? else {
            return Ok(());
        };
        let remote_id = remote.cfg().remote_id;
        if rec.remote_id != remote_id {
            return Ok(());
        }
        // 0. Upload a document created / moved while offline. One trashed before its first
        //    upload stays local until it is restored.
        if self.pending_upload(doc_id) && rec.trashed {
            return Ok(());
        }
        if self.pending_upload(doc_id) {
            // A document another account of this computer created (or edited) offline stays local
            // until that account signs in again.
            let me = self.account_of(&remote_id);
            let others = matches!(&rec.owner, DocOwner::User { user_id, .. } if user_id != LOCAL_AUTHOR && *user_id != me)
                || self
                    .vault
                    .refs(doc_id)
                    .map_err(|e| e.to_string())?
                    .branches
                    .iter()
                    .any(|(_, h)| self.unpushed_foreign_author(doc_id, h, &me).is_some());
            if others {
                return Ok(());
            }
            // Documents created before signing in are owned by the "local" profile: let the hub
            // assign the signed-in account.
            let owner = match rec.owner.clone() {
                DocOwner::User { user_id, email } if user_id == LOCAL_AUTHOR => DocOwner::User { user_id: String::new(), email },
                o => o,
            };
            match conn.request(
                SyncRequestBody::CreateDocument {
                    doc_id: doc_id.to_string(),
                    name: rec.name.clone(),
                    description: rec.description.clone(),
                    owner,
                },
                REQUEST_TIMEOUT,
            )? {
                SyncReplyBody::Document(info) => {
                    self.cache_document_info(&remote_id, &info);
                }
                SyncReplyBody::Error { code: SyncErrorCode::AlreadyExists, .. } | SyncReplyBody::Ok => {}
                SyncReplyBody::Error { message, .. } => return Err(format!("Upload failed: {message}")),
                _ => {}
            }
            let _ = self.vault.kv_set(&kv_pending_upload(doc_id), None);
            if let Some(r) = self.vault.get_document(doc_id).ok().flatten()
                && self.known_permissions(&r).is_none_or(|p| p == Permissions::NONE)
            {
                self.set_my_permissions(doc_id, &remote_id, Some(Permissions::ALL));
            }
            // Rights granted while signed out (document created before signing in) end with the
            // upload: from now on the hub decides, per account.
            if !self.account_of(&remote_id).is_empty() {
                let _ = self.vault.set_cached_permissions(doc_id, &remote_id, "", None);
            }
        } else if let Ok(SyncReplyBody::Document(info)) =
            conn.request(SyncRequestBody::GetDocument { doc_id: doc_id.to_string() }, REQUEST_TIMEOUT)
        {
            // Fresh metadata and permissions of the signed-in account every round.
            let before = (rec.clone(), self.known_permissions(&rec));
            let fresh = self.cache_document_info(&remote_id, &info);
            if before != (fresh.clone(), self.known_permissions(&fresh)) {
                self.notify(SyncNotice::DocumentChanged(doc_id.to_string()));
            }
        }
        self.subscribe(remote, conn, &[doc_id.to_string()]);

        let mut outcome = DocOutcome::default();
        for _round in 0..4 {
            outcome.retry = false;
            self.sync_round(remote, conn, doc_id, &rec, &mut outcome)?;
            if !outcome.retry {
                break;
            }
        }
        if outcome.objects_fetched {
            self.notify(SyncNotice::ObjectsArrived(doc_id.to_string()));
        }
        if outcome.branches_changed {
            self.notify(SyncNotice::BranchesChanged(doc_id.to_string()));
        }
        match outcome.refused {
            Some(m) => Err(m),
            None => Ok(()),
        }
    }

    fn sync_round(
        &self,
        remote: &Remote,
        conn: &HubConn,
        doc_id: &str,
        rec: &DocRecord,
        out: &mut DocOutcome,
    ) -> Result<(), String> {
        let vault = &self.vault;
        // 1. Pull.
        let remote_refs = match conn.request(SyncRequestBody::GetRefs { doc_id: doc_id.to_string() }, REQUEST_TIMEOUT)? {
            SyncReplyBody::Refs(r) => r,
            SyncReplyBody::Error { code, message } => {
                if code == SyncErrorCode::Forbidden || code == SyncErrorCode::NotFound {
                    self.set_my_permissions(doc_id, &rec.remote_id, Some(Permissions::NONE));
                }
                return Err(message);
            }
            _ => return Err("unexpected GetRefs reply".into()),
        };
        let mut heads: Vec<ObjectHash> = remote_refs.branches.iter().map(|(_, h)| h.clone()).collect();
        heads.extend(remote_refs.versions.iter().map(|v| v.commit.clone()));
        heads.sort();
        heads.dedup();
        if self.fetch_closure(conn, doc_id, &heads)? {
            out.objects_fetched = true;
        }
        let old_tracking = vault.remote_refs(doc_id).ok().flatten();
        vault.set_remote_refs(&remote_refs).map_err(|e| e.to_string())?;

        // 2. Remote versions -> local.
        let local = vault.refs(doc_id).map_err(|e| e.to_string())?;
        for v in &remote_refs.versions {
            if !local.versions.iter().any(|lv| lv.name == v.name) {
                let _ = vault.apply_ref_ops(doc_id, &[RefOp::CreateVersion { version: v.clone() }]);
                out.branches_changed = true;
            }
        }

        // 3. Pending deletions.
        let mut ops = self.pending_ops(doc_id);
        let tombstoned: HashSet<String> = ops
            .iter()
            .filter_map(|o| match o {
                RefOp::DeleteBranch { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        if !ops.is_empty() {
            let mut keep = Vec::new();
            for op in ops.drain(..) {
                if let RefOp::DeleteBranch { name, .. } = &op {
                    let Some((_, rh)) = remote_refs.branches.iter().find(|(n, _)| n == name) else { continue };
                    let del = RefOp::DeleteBranch { name: name.clone(), expected: rh.clone() };
                    match conn.request(SyncRequestBody::UpdateRefs { doc_id: doc_id.to_string(), ops: vec![del] }, REQUEST_TIMEOUT) {
                        Ok(SyncReplyBody::Error { .. }) | Ok(SyncReplyBody::RefsRejected { .. }) => {}
                        Ok(_) => {
                            self.update_tracking_branch(doc_id, name, None);
                            continue;
                        }
                        Err(e) => {
                            keep.push(op.clone());
                            self.save_pending_ops(doc_id, &keep);
                            return Err(e);
                        }
                    }
                }
            }
            self.save_pending_ops(doc_id, &keep);
        }

        // 4. Branches. Commits another account left unpushed never go out.
        if self.park_foreign_locked(doc_id)? {
            out.branches_changed = true;
        }
        let local = vault.refs(doc_id).map_err(|e| e.to_string())?;
        let mut names: BTreeSet<String> = local.branches.iter().map(|(n, _)| n.clone()).collect();
        names.extend(remote_refs.branches.iter().map(|(n, _)| n.clone()));
        let open_branches = self.open_branches.lock().unwrap_or_else(|p| p.into_inner()).clone();
        for name in names {
            if local_branch_owner(&name).is_some() {
                continue; // local-only: never pushed, never deleted by sync
            }
            let l = local.branches.iter().find(|(n, _)| n == &name).map(|(_, h)| h.clone());
            let r = remote_refs.branches.iter().find(|(n, _)| n == &name).map(|(_, h)| h.clone());
            let old_r = old_tracking
                .as_ref()
                .and_then(|t| t.branches.iter().find(|(n, _)| n == &name).map(|(_, h)| h.clone()));
            match (l, r) {
                (None, None) => {}
                (None, Some(r)) => {
                    if tombstoned.contains(&name) {
                        continue;
                    }
                    if let Ok(Ok(())) = vault.apply_ref_ops(doc_id, &[RefOp::SetBranch { name: name.clone(), expected: None, new: r }]) {
                        out.branches_changed = true;
                    }
                }
                (Some(l), None) => {
                    let deleted_remotely = old_r.as_deref() == Some(l.as_str());
                    if deleted_remotely && !open_branches.contains(&(doc_id.to_string(), name.clone())) {
                        if let Ok(Ok(())) = vault.apply_ref_ops(doc_id, &[RefOp::DeleteBranch { name: name.clone(), expected: l }]) {
                            out.branches_changed = true;
                        }
                    } else if !deleted_remotely {
                        match self.push_branch(conn, doc_id, &name, &l, None)? {
                            Pushed::Accepted => {}
                            Pushed::Rejected => out.retry = true,
                            Pushed::Refused(m) => self.park_refused(rec, &name, &l, None, &m, out)?,
                        }
                    }
                }
                (Some(l), Some(r)) if l == r => {}
                (Some(l), Some(r)) => {
                    if vault.is_ancestor(&l, &r).map_err(|e| e.to_string())? {
                        match vault.apply_ref_ops(doc_id, &[RefOp::SetBranch { name: name.clone(), expected: Some(l), new: r }]) {
                            Ok(Ok(())) => out.branches_changed = true,
                            _ => out.retry = true,
                        }
                    } else if vault.is_ancestor(&r, &l).map_err(|e| e.to_string())? {
                        match self.push_branch(conn, doc_id, &name, &l, Some(&r))? {
                            Pushed::Accepted => {}
                            Pushed::Rejected => out.retry = true,
                            Pushed::Refused(m) => self.park_refused(rec, &name, &l, Some(&r), &m, out)?,
                        }
                    } else {
                        self.reconcile_diverged(remote, conn, doc_id, rec, &name, &l, &r, out)?;
                    }
                }
            }
        }

        // 5. Local versions -> hub.
        let local = vault.refs(doc_id).map_err(|e| e.to_string())?;
        for v in &local.versions {
            if remote_refs.versions.iter().any(|rv| rv.name == v.name) {
                continue;
            }
            self.upload_closure(conn, doc_id, &v.commit).map_err(PushError::message)?;
            match conn.request(
                SyncRequestBody::UpdateRefs { doc_id: doc_id.to_string(), ops: vec![RefOp::CreateVersion { version: v.clone() }] },
                REQUEST_TIMEOUT,
            )? {
                SyncReplyBody::Error { message, .. } => warn!("Version \"{}\" push failed: {message}", v.name),
                SyncReplyBody::RefsRejected { current, .. } => {
                    let _ = vault.set_remote_refs(&current);
                }
                _ => {
                    let mut t = vault.remote_refs(doc_id).ok().flatten().unwrap_or(remote_refs.clone());
                    if !t.versions.iter().any(|x| x.name == v.name) {
                        t.versions.push(v.clone());
                        let _ = vault.set_remote_refs(&t);
                    }
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_diverged(
        &self,
        remote: &Remote,
        conn: &HubConn,
        doc_id: &str,
        rec: &DocRecord,
        name: &str,
        l: &str,
        r: &str,
        out: &mut DocOutcome,
    ) -> Result<(), String> {
        let vault = &self.vault;
        let e = |x: inventia_vault::VaultError| x.to_string();
        let base = vault.merge_base(l, r).map_err(e)?;
        let base_state = match &base {
            Some(b) => Some(vault.state_at(b).map_err(e)?),
            None => None,
        };
        let local_state = vault.state_at(l).map_err(e)?;
        let remote_state = vault.state_at(r).map_err(e)?;
        let preview = preview_merge(base_state.as_ref(), &remote_state, &local_state, "local", name);
        let since = remote.signed_in_since_ms.load(Ordering::SeqCst);
        let (local_commits, _) = vault.commits_between(&[l.to_string()], &[r.to_string()], 100_000).map_err(e)?;
        let live = local_commits
            .iter()
            .all(|c| vault.read_commit(&c.hash).map(|ci| ci.commit.timestamp_ms >= since).unwrap_or(false));
        let (author_id, author_email) = self.author(remote);

        if preview.conflicts.is_empty() || live {
            // Remote (already accepted by the hub) wins conflicts; local work stays as a parent.
            let resolutions: Vec<_> = preview.conflicts.iter().map(|c| (c.key.clone(), MergeSide::Target)).collect();
            let merged = merge_states(base_state.as_ref(), &remote_state, &local_state, &resolutions);
            let meta = CommitMeta {
                author_id,
                author_email,
                message: format!("Merge remote changes into \"{name}\""),
                kind: CommitKind::Merge,
                active_tab_id: local_state.active_tab_id,
                extra_parents: vec![r.to_string()],
            };
            match vault.commit_state(doc_id, name, Some(l), &merged.state, meta, false) {
                Ok(ci) => {
                    out.branches_changed = true;
                    match self.push_branch(conn, doc_id, name, &ci.hash, Some(r))? {
                        Pushed::Accepted => {}
                        Pushed::Rejected => out.retry = true,
                        Pushed::Refused(m) => self.park_refused(rec, name, &ci.hash, Some(r), &m, out)?,
                    }
                }
                Err(inventia_vault::VaultError::Conflict { .. }) => out.retry = true,
                Err(err) => return Err(err.to_string()),
            }
            return Ok(());
        }

        // Offline edits that conflict: never overwrite. Park local work on a new branch.
        let user_part = remote
            .cfg()
            .user
            .map(|u| u.email.split('@').next().unwrap_or("user").to_string())
            .unwrap_or_else(|| "user".into());
        let user_part: String = user_part.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '_' { c } else { '-' }).collect();
        let mut new_name = format!("{name}-offline-{user_part}-{}", util::compact_timestamp_ms(util::now_ms()));
        let existing = vault.refs(doc_id).map_err(e)?;
        let mut n = 2;
        while existing.branches.iter().any(|(b, _)| b == &new_name) {
            new_name = format!("{name}-offline-{user_part}-{}-{n}", util::compact_timestamp_ms(util::now_ms()));
            n += 1;
        }
        match self.push_branch(conn, doc_id, &new_name, l, None)? {
            Pushed::Accepted => {}
            Pushed::Rejected => {
                out.retry = true;
                return Ok(());
            }
            Pushed::Refused(m) => return self.park_refused(rec, name, l, Some(r), &m, out),
        }
        let _ = vault.apply_ref_ops(doc_id, &[RefOp::SetBranch { name: new_name.clone(), expected: None, new: l.to_string() }]);
        match vault.apply_ref_ops(doc_id, &[RefOp::SetBranch { name: name.to_string(), expected: Some(l.to_string()), new: r.to_string() }]) {
            Ok(Ok(())) => {}
            _ => out.retry = true,
        }
        let _ = vault.kv_set(&kv_conflict(doc_id), Some(&new_name));
        out.branches_changed = true;
        info!("Offline edits of \"{}\" conflict with the server; preserved on branch {new_name}", rec.name);
        Ok(())
    }

    fn handle_event(&self, remote: &Remote, ev: SyncEvent) {
        let remote_id = remote.cfg().remote_id;
        match ev {
            SyncEvent::RefsChanged(snap) => remote.schedule(&snap.doc_id, Duration::ZERO),
            SyncEvent::DocumentChanged { doc_id, info } => {
                match info {
                    Some(info) => {
                        self.cache_document_info(&remote_id, &info);
                    }
                    None => {
                        // The hub ended any subscription to it (access lost / no longer public).
                        remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).remove(&doc_id);
                        if let Some(r) = self.vault.get_document(&doc_id).ok().flatten()
                            && r.remote_id == remote_id
                        {
                            self.set_my_permissions(&doc_id, &remote_id, Some(Permissions::NONE));
                        }
                    }
                }
                self.notify(SyncNotice::DocumentChanged(doc_id));
            }
            SyncEvent::TeamsChanged => self.notify(SyncNotice::TeamsChanged(remote_id)),
            SyncEvent::Presence { doc_id, presence } => {
                if !presence.session_id.starts_with(&self.node_id) {
                    self.notify(SyncNotice::Presence(doc_id, Box::new(presence)));
                }
            }
            SyncEvent::SignedOut { reason } => {
                {
                    let mut c = remote.cfg.lock().unwrap_or_else(|p| p.into_inner());
                    c.token = None;
                }
                remote.signed_in_since_ms.store(i64::MAX, Ordering::SeqCst);
                remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).clear();
                self.set_state(remote, RemoteConnState::AuthFailed { message: reason });
                self.persist();
                self.notify(SyncNotice::RemotesChanged);
            }
        }
    }
}

/// Connect to a hub: plaintext over loopback, TLS otherwise (see the module docs).
fn connect(address: &str, tls: &ClientTls) -> Result<NetStream, String> {
    transport::connect(address, Duration::from_secs(5), tls).map_err(|e| e.to_string())
}

fn run_remote(mgr: Arc<SyncManager>, remote: Arc<Remote>) {
    let mut backoff = Duration::from_secs(1);
    while !remote.stop.load(Ordering::SeqCst) {
        let cfg = remote.cfg();
        mgr.set_state(&remote, RemoteConnState::Connecting);
        let stream = match connect(&cfg.address, &mgr.hub_tls) {
            Ok(s) => s,
            Err(e) => {
                if e.starts_with(transport::PIN_MISMATCH_PREFIX) {
                    warn!("Hub {}: {e}", cfg.address);
                }
                mgr.set_state(&remote, RemoteConnState::Unreachable { message: e });
                remote.sleep(backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        let ev_mgr = Arc::downgrade(&mgr);
        let ev_remote = Arc::downgrade(&remote);
        let close_remote = Arc::downgrade(&remote);
        let conn = match HubConn::start(
            stream,
            move |ev| {
                if let (Some(m), Some(r)) = (ev_mgr.upgrade(), ev_remote.upgrade()) {
                    m.handle_event(&r, ev);
                }
            },
            move || {
                if let Some(r) = close_remote.upgrade() {
                    r.wake();
                }
            },
        ) {
            Ok(c) => c,
            Err(e) => {
                mgr.set_state(&remote, RemoteConnState::Unreachable { message: e.to_string() });
                remote.sleep(backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };
        match conn.request(
            SyncRequestBody::Hello {
                protocol_version: CLOUD_PROTOCOL_VERSION,
                node_id: mgr.node_id.clone(),
                node_name: mgr.node_name.clone(),
            },
            REQUEST_TIMEOUT,
        ) {
            Ok(SyncReplyBody::Welcome { protocol_version, hub_name, registration_open, .. }) => {
                if protocol_version != CLOUD_PROTOCOL_VERSION {
                    mgr.set_state(
                        &remote,
                        RemoteConnState::Unreachable {
                            message: format!("protocol mismatch (server v{protocol_version}, node v{CLOUD_PROTOCOL_VERSION})"),
                        },
                    );
                    conn.close();
                    remote.sleep(MAX_BACKOFF);
                    continue;
                }
                let mut c = remote.cfg.lock().unwrap_or_else(|p| p.into_inner());
                c.hub_name = hub_name;
                c.registration_open = registration_open;
            }
            Ok(other) => {
                let msg = reply_error(&other).unwrap_or_else(|| "unexpected handshake reply".into());
                mgr.set_state(&remote, RemoteConnState::Unreachable { message: msg });
                conn.close();
                remote.sleep(MAX_BACKOFF);
                continue;
            }
            Err(e) => {
                mgr.set_state(&remote, RemoteConnState::Unreachable { message: e });
                conn.close();
                remote.sleep(backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        }
        backoff = Duration::from_secs(1);
        *remote.conn.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&conn));
        mgr.set_state(&remote, RemoteConnState::Connected);

        let token = remote.cfg().token;
        if let Some(token) = token {
            match conn.request(SyncRequestBody::ResumeSession { token }, REQUEST_TIMEOUT) {
                Ok(SyncReplyBody::AuthOk { token, user }) => mgr.apply_auth_ok(&remote, token, user),
                Ok(other) => {
                    let msg = reply_error(&other).unwrap_or_else(|| "session expired".into());
                    remote.cfg.lock().unwrap_or_else(|p| p.into_inner()).token = None;
                    mgr.set_state(&remote, RemoteConnState::AuthFailed { message: format!("{msg} - sign in again") });
                }
                Err(_) => {}
            }
        }
        mgr.persist();
        mgr.notify(SyncNotice::RemotesChanged);
        if !remote.signed_in() {
            remote.work.lock().unwrap_or_else(|p| p.into_inner()).anon_resubscribe = true;
        }

        let mut last_ping = Instant::now();
        loop {
            if remote.stop.load(Ordering::SeqCst) || !conn.is_alive() {
                break;
            }
            // Without a session only documents followed anonymously (public links) are pulled.
            let anon_followed: HashSet<DocId> =
                if remote.signed_in() { HashSet::new() } else { remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).clone() };
            // Collect due work.
            let (signed, due_docs, fetches, full, unsubscribe, resubscribe) = {
                let mut w = remote.work.lock().unwrap_or_else(|p| p.into_inner());
                let now = Instant::now();
                let signed = remote.signed_in();
                let followed = |d: &DocId| signed || anon_followed.contains(d);
                let next_due = w.dirty.iter().filter(|(d, _)| followed(d)).map(|(_, t)| *t).min();
                let idle = w.unsubscribe.is_empty() && !w.anon_resubscribe && next_due.is_none_or(|d| d > now);
                let nothing = if signed { idle && !w.full_sync && w.fetch.is_empty() } else { idle };
                if nothing {
                    let wait = next_due.map(|d| d.saturating_duration_since(now)).unwrap_or(PING_EVERY).min(PING_EVERY);
                    let (g, _) = remote.cv.wait_timeout(w, wait.max(Duration::from_millis(5))).unwrap_or_else(|p| p.into_inner());
                    w = g;
                }
                let now = Instant::now();
                let signed = remote.signed_in();
                let followed = |d: &DocId| signed || anon_followed.contains(d);
                let due: Vec<DocId> = w.dirty.iter().filter(|(d, t)| **t <= now && followed(d)).map(|(d, _)| d.clone()).collect();
                for d in &due {
                    w.dirty.remove(d);
                }
                let unsubscribe = std::mem::take(&mut w.unsubscribe);
                if signed {
                    w.anon_resubscribe = false;
                    let fetch = std::mem::take(&mut w.fetch);
                    let full = std::mem::take(&mut w.full_sync);
                    (true, due, fetch, full, unsubscribe, false)
                } else {
                    let resubscribe = std::mem::take(&mut w.anon_resubscribe);
                    (false, due, HashMap::new(), false, unsubscribe, resubscribe)
                }
            };
            if remote.stop.load(Ordering::SeqCst) || !conn.is_alive() {
                break;
            }
            if full {
                mgr.full_sync(&remote, &conn);
            }
            if !signed {
                for d in unsubscribe {
                    if remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).remove(&d) {
                        let _ = conn.request(SyncRequestBody::Unsubscribe { doc_ids: vec![d] }, REQUEST_TIMEOUT);
                    }
                }
                if resubscribe {
                    // Reconnected without a session: follow the open linked documents again and
                    // catch up on what was missed meanwhile.
                    let rid = remote.cfg().remote_id;
                    let open: Vec<DocId> = mgr.open_docs.lock().unwrap_or_else(|p| p.into_inner()).iter().cloned().collect();
                    for d in open {
                        if mgr.vault.get_document(&d).ok().flatten().is_some_and(|r| r.remote_id == rid) {
                            mgr.subscribe_anonymously(&remote, &conn, &d);
                            if remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).contains(&d) {
                                remote.schedule(&d, Duration::ZERO);
                            }
                        }
                    }
                }
            }
            for d in due_docs {
                let res = if signed { mgr.sync_doc(&remote, &conn, &d) } else { mgr.pull_doc(&remote, &conn, &d) };
                if let Err(e) = res {
                    warn!("Sync of {d} failed: {e}");
                }
            }
            for (doc, commits) in fetches {
                let commits: Vec<ObjectHash> = commits.into_iter().collect();
                let rec = mgr.discover_document(&doc);
                if rec.is_none() {
                    continue;
                }
                let lock = mgr.doc_lock(&doc);
                let g = lock.lock().unwrap_or_else(|p| p.into_inner());
                let res = mgr.fetch_closure(&conn, &doc, &commits);
                drop(g);
                match res {
                    Ok(_) => mgr.notify(SyncNotice::ObjectsArrived(doc)),
                    Err(e) => warn!("Background fetch of {doc} failed: {e}"),
                }
            }
            if last_ping.elapsed() >= PING_EVERY {
                last_ping = Instant::now();
                if conn.request(SyncRequestBody::Ping, Duration::from_secs(10)).is_err() {
                    conn.close();
                    break;
                }
            }
        }
        conn.close();
        *remote.conn.lock().unwrap_or_else(|p| p.into_inner()) = None;
        remote.subscribed.lock().unwrap_or_else(|p| p.into_inner()).clear();
        remote.signed_in_since_ms.store(i64::MAX, Ordering::SeqCst);
        if remote.stop.load(Ordering::SeqCst) {
            mgr.set_state(&remote, RemoteConnState::Disconnected);
            break;
        }
        mgr.set_state(&remote, RemoteConnState::Unreachable { message: "connection lost".into() });
        remote.sleep(backoff);
    }
}
