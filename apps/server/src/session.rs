//! Document sessions: one [`ServerEngine`] per open `(document, branch | commit)`, shared by
//! every client connection bound to it. The vault is the source of truth and the autosave: every
//! mutation is committed (compare-and-swap on the branch head) right after the engine applied it.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::Duration;

use inventia_protocol::cloud::{
    CommitKind, DocId, DocumentState, ObjectHash, OpenTarget, Permissions, PresenceInfo, ReferenceUpdate,
};
use inventia_protocol::{BranchInfo, CatalogPartEntry, HistoryEntry, ServerResponse, StudioTabId};
use inventia_vault::{CommitMeta, DocRecord, VaultError, merge_states};
use log::warn;

use crate::node::Node;
use crate::clients::{CollabHub, Opened, WorkKind};
use crate::{ServerEngine, util};

pub const HISTORY_IN_SNAPSHOT: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TargetKey {
    Branch(String),
    Commit(ObjectHash),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub doc_id: DocId,
    pub target: TargetKey,
}

/// An open document: the state behind a lock that is held while it is computed, and the part
/// that never waits for that ([`CollabHub`]).
pub struct Session {
    pub hub: Arc<CollabHub>,
    pub state: Mutex<DocSession>,
}

impl std::ops::Deref for Session {
    type Target = Mutex<DocSession>;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl Session {
    pub fn new(s: DocSession) -> Self {
        Self { hub: Arc::clone(&s.clients), state: Mutex::new(s) }
    }

    /// The state, unless something is computed for longer than `patience`.
    pub fn free(&self, patience: Duration) -> Option<MutexGuard<'_, DocSession>> {
        loop {
            match self.state.try_lock() {
                Ok(s) => return Some(s),
                Err(TryLockError::Poisoned(p)) => return Some(p.into_inner()),
                Err(TryLockError::WouldBlock) if self.hub.busy_for(patience) => return None,
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
    }
}

pub struct DocSession {
    pub key: SessionKey,
    pub engine: ServerEngine,
    pub clients: Arc<CollabHub>,
    /// The geometry is incomplete (building it was stopped).
    pub unfinished: bool,
    /// Commit the engine state corresponds to (branch head for branch sessions).
    pub head: Option<ObjectHash>,
    pub record: DocRecord,
    pub perms: Permissions,
    /// What the client asked for (a version name is kept for display).
    pub target: OpenTarget,
    /// Branch shown in the UI for read-only sessions (the branch the user came from).
    pub origin_branch: String,
    pub read_only_reason: Option<String>,
    pub last_ref_updates: Vec<ReferenceUpdate>,
    vc_signature: u64,
    /// Remote collaborators (hub presence), keyed by `session_id`, with last-seen time.
    pub presence: HashMap<String, (PresenceInfo, i64)>,
}

impl DocSession {
    /// Resolve the target and load the state from the vault. Nothing is computed yet
    /// ([`Self::build`]).
    pub fn open(node: &Node, doc_id: &str, target: &OpenTarget, origin_branch: Option<String>) -> Result<Self, String> {
        let vault = &node.vault;
        let record = vault
            .get_document(doc_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Document not found on this computer".to_string())?;
        let perms = node.permissions_of(&record);
        if !perms.can_view() {
            return Err(format!("You do not have access to \"{}\"", record.name));
        }
        let (key_target, head) = match target {
            OpenTarget::Branch(b) => {
                let h = vault.branch_head(doc_id, b).map_err(|e| e.to_string())?;
                match h {
                    Some(h) => (TargetKey::Branch(b.clone()), h),
                    None => return Err(format!("Branch \"{b}\" does not exist (or is not cached yet)")),
                }
            }
            OpenTarget::Version(name) => {
                let refs = vault.refs(doc_id).map_err(|e| e.to_string())?;
                let v = refs
                    .versions
                    .iter()
                    .find(|v| &v.name == name)
                    .ok_or_else(|| format!("Version \"{name}\" not found"))?;
                (TargetKey::Commit(v.commit.clone()), v.commit.clone())
            }
            OpenTarget::Commit(h) => (TargetKey::Commit(h.clone()), h.clone()),
        };
        let state = vault.state_at(&head).map_err(|e| format!("Cannot load document state: {e}"))?;
        let mut engine = ServerEngine::outline(&state, Some(node.resolver.clone()), node.take_warm(doc_id));
        if let TargetKey::Commit(_) = &key_target
            && let Ok(ci) = vault.read_commit(&head)
            && ci.commit.active_tab_id != 0
            && engine.tabs.iter().any(|t| t.id == ci.commit.active_tab_id)
        {
            engine.active_tab_default = ci.commit.active_tab_id;
        }
        let origin_branch = match (&key_target, target) {
            (TargetKey::Branch(b), _) => b.clone(),
            (_, OpenTarget::Version(name)) => vault
                .refs(doc_id)
                .ok()
                .and_then(|r| r.versions.into_iter().find(|v| &v.name == name).map(|v| v.branch))
                .unwrap_or_else(|| record.default_branch.clone()),
            _ => origin_branch.unwrap_or_else(|| record.default_branch.clone()),
        };
        let mut s = Self {
            key: SessionKey { doc_id: doc_id.to_string(), target: key_target },
            engine,
            clients: Arc::new(CollabHub::new()),
            unfinished: true,
            head: Some(head),
            record,
            perms,
            target: target.clone(),
            origin_branch,
            read_only_reason: None,
            last_ref_updates: Vec::new(),
            vc_signature: 0,
            presence: HashMap::new(),
        };
        s.update_read_only();
        s.refresh_vc(node);
        s.publish_opened();
        // Simulation workers wake the node event thread, which polls and broadcasts.
        s.engine.sim_notify = Some(node.simulation_notifier(s.key.clone()));
        s.clients.set_default_tab(s.engine.active_tab_default);
        for id in s.engine.tabs.iter().map(|t| t.id).collect::<Vec<_>>() {
            s.clients.snapshot(&s.engine, id);
        }
        Ok(s)
    }

    /// Computes the geometry of every tab, showing each as soon as it is done.
    pub fn build(&mut self, first: StudioTabId) {
        let hub = Arc::clone(&self.clients);
        let assemblies: Vec<StudioTabId> = self.engine.tabs.iter().filter(|t| t.is_assembly).map(|t| t.id).collect();
        self.engine.build(first, &|tab| {
            hub.amend(tab.id, |s| {
                s.features.clone_from(&tab.features);
                s.parts.clone_from(&tab.parts);
                s.scene.bounds = tab.scene.bounds;
                s.last_error.clone_from(&tab.last_error);
                s.metrics = tab.metrics.clone();
            });
            for a in &assemblies {
                hub.amend(*a, |s| {
                    let used: std::collections::HashSet<_> = s.assembly_instances.iter().map(|i| (i.source_tab_id, i.source_part_id)).collect();
                    let parts = tab.parts.iter().filter(|p| used.contains(&(tab.id, p.part_id)));
                    s.part_catalog.extend(parts.map(|p| CatalogPartEntry { tab_id: tab.id, tab_name: tab.name.clone(), part: p.clone(), instance_id: None }));
                });
            }
        });
        // A drawing is projected now, where it can be watched and stopped.
        if !inventia_kernel::work::is_cancelled() {
            self.clients.snapshot(&self.engine, first);
        }
        self.unfinished = inventia_kernel::work::is_cancelled();
    }

    /// Runs `f`, which may compute for long: others see that, and may stop it.
    pub fn compute<T>(&mut self, kind: WorkKind, what: &str, client_id: u64, f: impl FnOnce(&mut Self) -> T) -> T {
        let hub = Arc::clone(&self.clients);
        let _busy = Busy(&hub);
        let work = hub.begin(kind, what, client_id);
        let out = work.run(|| f(self));
        self.unfinished |= work.is_cancelled();
        hub.finish(&self.engine);
        out
    }

    /// Back to the last commit, after an edit was stopped half-way. `undo_steps`: how many each
    /// tab had before.
    pub fn drop_uncommitted(&mut self, node: &Node, undo_steps: &[(StudioTabId, usize)]) -> Result<(), String> {
        let head = self.head.clone().ok_or("nothing was saved yet")?;
        let state = node.vault.state_at(&head).map_err(|e| e.to_string())?;
        let active = self.engine.active_tab_default;
        let mut steps: HashMap<StudioTabId, _> =
            self.engine.tabs.iter_mut().map(|t| (t.id, (std::mem::take(&mut t.undo_stack), std::mem::take(&mut t.redo_stack)))).collect();
        self.engine.load_document_state(&state);
        if self.engine.tabs.iter().any(|t| t.id == active) {
            self.engine.active_tab_default = active;
        }
        for t in &mut self.engine.tabs {
            if let Some((undo, redo)) = steps.remove(&t.id) {
                (t.undo_stack, t.redo_stack) = (undo, redo);
                if let Some((_, n)) = undo_steps.iter().find(|(id, _)| *id == t.id) {
                    t.undo_stack.truncate(*n);
                }
            }
        }
        Ok(())
    }

    pub fn branch(&self) -> Option<&str> {
        match &self.key.target {
            TargetKey::Branch(b) => Some(b),
            TargetKey::Commit(_) => None,
        }
    }

    pub fn update_read_only(&mut self) {
        self.read_only_reason = if self.branch().is_none() {
            Some("viewing a version / history entry; create a branch to edit".to_string())
        } else if self.record.trashed {
            Some("the document is in the trash".to_string())
        } else if !self.perms.can_edit() {
            Some("you have view-only access to this document".to_string())
        } else {
            None
        };
        self.engine.read_only = self.read_only_reason.is_some();
    }

    /// Replace the cached record and recompute the permissions of the account signed in on the
    /// document's hub (they change with the record, a sign-in / sign-out or a hub refresh).
    pub fn set_record(&mut self, node: &Node, rec: DocRecord) {
        self.perms = node.permissions_of(&rec);
        self.record = rec;
        self.update_read_only();
        self.publish_opened();
    }

    fn publish_opened(&self) {
        if let Some(info) = self.engine.document.clone() {
            self.clients.set_opened(Opened {
                info,
                target: self.target.clone(),
                read_only: self.read_only_reason.is_some(),
                branch: self.branch().unwrap_or(&self.origin_branch).to_string(),
                record: self.record.clone(),
            });
        }
    }

    /// Commit the engine state onto the session branch. Returns `true` when the engine was
    /// reloaded because the branch head had moved (3-way merge, this session's changes win).
    pub fn commit_engine(&mut self, node: &Node, label: &str, kind: CommitKind) -> Result<bool, String> {
        let Some(branch) = self.branch().map(str::to_string) else {
            return Err("Read-only: viewing a version".into());
        };
        if let Some(r) = &self.read_only_reason {
            return Err(format!("Read-only: {r}"));
        }
        let vault = &node.vault;
        let doc_id = self.key.doc_id.clone();
        let (author_id, author_email) = node.author_for(&self.record);
        let mut state: DocumentState = self.engine.to_document_state();
        let mut reloaded = false;
        let mut amend_allowed = kind == CommitKind::Edit;
        for _attempt in 0..4 {
            let amend = amend_allowed && !node.sync.is_published(&doc_id, &branch, self.head.as_deref());
            let meta = CommitMeta {
                author_id: author_id.clone(),
                author_email: author_email.clone(),
                message: label.to_string(),
                kind,
                active_tab_id: self.engine.active_tab_default,
                extra_parents: Vec::new(),
            };
            match vault.commit_state(&doc_id, &branch, self.head.as_deref(), &state, meta, amend) {
                Ok(ci) => {
                    let moved = self.head.as_deref() != Some(ci.hash.as_str());
                    self.head = Some(ci.hash);
                    if reloaded {
                        self.engine.load_document_state(&state);
                    }
                    if moved {
                        let _ = vault.touch_document(&doc_id, &author_email);
                        node.on_local_commit(&doc_id, Some(&self.key));
                    }
                    self.refresh_vc(node);
                    return Ok(reloaded);
                }
                Err(VaultError::Conflict { actual, .. }) => {
                    let new_head = match actual {
                        Some(h) => h,
                        None => match vault.branch_head(&doc_id, &branch) {
                            Ok(Some(h)) => h,
                            _ => return Err(format!("Branch \"{branch}\" was deleted")),
                        },
                    };
                    let base = self.head.as_ref().and_then(|h| vault.state_at(h).ok());
                    let theirs = vault.state_at(&new_head).map_err(|e| e.to_string())?;
                    // Our edit is the newest local intent: source (= ours) wins conflicts.
                    state = merge_states(base.as_ref(), &theirs, &state, &[]).state;
                    self.head = Some(new_head);
                    reloaded = true;
                    amend_allowed = false;
                }
                Err(e) => return Err(format!("Saving to the vault failed: {e}")),
            }
        }
        Err("Saving failed: the branch keeps moving, try again".into())
    }

    /// Reload when the branch head moved outside this session (sync pull, merge, restore by
    /// another connection). Returns `true` if the engine changed.
    pub fn reload_if_moved(&mut self, node: &Node) -> Result<bool, String> {
        let Some(branch) = self.branch().map(str::to_string) else { return Ok(false) };
        match node.vault.branch_head(&self.key.doc_id, &branch).map_err(|e| e.to_string())? {
            None => {
                if self.read_only_reason.is_none() {
                    self.read_only_reason = Some(format!("branch \"{branch}\" was deleted"));
                    self.engine.read_only = true;
                    return Ok(true);
                }
                Ok(false)
            }
            Some(h) if self.head.as_deref() == Some(h.as_str()) => Ok(false),
            Some(h) => {
                let state = node.vault.state_at(&h).map_err(|e| e.to_string())?;
                self.engine.load_document_state(&state);
                self.head = Some(h);
                Ok(true)
            }
        }
    }

    /// Recompute the version-control fields shown in snapshots. Returns `true` if they changed.
    pub fn refresh_vc(&mut self, node: &Node) -> bool {
        let vault = &node.vault;
        let doc_id = self.key.doc_id.clone();
        let mut info = node.doc_info(&self.record);
        info.tab_count = self.engine.tabs.len() as u32;
        let refs = vault.refs(&doc_id).ok();
        let mut seq_cache: HashMap<String, u64> = HashMap::new();
        let mut seq_of = |h: &str| -> u64 {
            if let Some(s) = seq_cache.get(h) {
                return *s;
            }
            let s = vault.read_commit(h).map(|c| c.seq).unwrap_or(0);
            seq_cache.insert(h.to_string(), s);
            s
        };
        let branches: Vec<BranchInfo> = refs
            .as_ref()
            .map(|r| {
                r.branches
                    .iter()
                    .filter(|(name, _)| node.sync.branch_visible(&self.record, name))
                    .map(|(name, h)| BranchInfo {
                        name: name.clone(),
                        parent_branch: None,
                        parent_entry_id: None,
                        head_entry_id: seq_of(h),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut version_tags: HashMap<String, Vec<String>> = HashMap::new();
        if let Some(r) = &refs {
            for v in &r.versions {
                version_tags.entry(v.commit.clone()).or_default().push(v.name.clone());
            }
        }
        let display_branch = self.branch().map(str::to_string).unwrap_or_else(|| self.origin_branch.clone());
        let mut history: Vec<HistoryEntry> = match &self.head {
            Some(h) => vault
                .log(h, None, HISTORY_IN_SNAPSHOT)
                .unwrap_or_default()
                .into_iter()
                .map(|c| HistoryEntry {
                    id: c.seq,
                    branch_name: display_branch.clone(),
                    label: c.commit.message.clone(),
                    author_email: c.commit.author_email.clone(),
                    timestamp_str: util::format_timestamp_ms(c.commit.timestamp_ms),
                    version_tag: version_tags.get(&c.hash).map(|v| v.join(", ")),
                    active_tab_id: c.commit.active_tab_id,
                })
                .collect(),
            None => Vec::new(),
        };
        history.reverse(); // oldest first (legacy order)
        let active_history_id = match (&self.key.target, &self.head) {
            (TargetKey::Commit(_), Some(h)) => Some(seq_of(h)),
            _ => None,
        };
        let unsynced = match self.branch() {
            Some(b) => node.sync.unpushed_count(&self.record, b, self.head.as_deref()),
            None => 0,
        };
        let e = &mut self.engine;
        e.active_branch = display_branch;
        e.branches = branches;
        e.history_log = history;
        e.active_history_id = active_history_id;
        e.unsynced_changes_count = unsynced;
        e.active_user_email = node.author_for(&self.record).1;
        e.sync_state = Some(info.sync.clone());
        e.document = Some(info);
        e.read_only = self.read_only_reason.is_some();

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        format!("{:?}", e.branches).hash(&mut hasher);
        for h in &e.history_log {
            h.id.hash(&mut hasher);
            h.version_tag.hash(&mut hasher);
        }
        e.unsynced_changes_count.hash(&mut hasher);
        format!("{:?}{:?}", e.sync_state, e.document.as_ref().map(|d| (&d.name, d.my_permissions, d.trashed))).hash(&mut hasher);
        e.read_only.hash(&mut hasher);
        e.active_user_email.hash(&mut hasher);
        let sig = hasher.finish();
        let changed = sig != self.vc_signature;
        self.vc_signature = sig;
        changed
    }

    pub fn snapshot_for(&self, tab_id: StudioTabId) -> ServerResponse {
        ServerResponse::Snapshot(Box::new(self.clients.snapshot(&self.engine, tab_id)))
    }

    pub fn broadcast_snapshot_all(&self) {
        self.clients.broadcast_snapshot_to_all(&self.engine);
    }

    /// Recompute reference updates; returns them when they changed since the last push.
    pub fn take_changed_ref_updates(&mut self, node: &Node) -> Option<Vec<ReferenceUpdate>> {
        let items = crate::xref::refs_in_engine(&self.engine);
        let ups = if items.is_empty() { Vec::new() } else { node.resolver.reference_updates(&items) };
        if ups != self.last_ref_updates {
            self.last_ref_updates = ups.clone();
            Some(ups)
        } else {
            None
        }
    }

    /// Does any external reference of this session point at `doc_id`?
    pub fn references_doc(&self, doc_id: &str) -> (bool, bool) {
        let items = crate::xref::refs_in_engine(&self.engine);
        let any = items.iter().any(|i| i.reference.doc_id == doc_id);
        let follows = items.iter().any(|i| i.reference.doc_id == doc_id && i.reference.follow_branch.is_some());
        (any, follows)
    }

    pub fn presence_list(&self) -> Vec<PresenceInfo> {
        let mut v: Vec<PresenceInfo> = self.presence.values().map(|(p, _)| p.clone()).collect();
        v.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        v
    }
}

/// Clears the "computing" state also when the computation panicked.
pub struct Busy<'a>(pub &'a CollabHub);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.give_up();
    }
}

impl Drop for DocSession {
    fn drop(&mut self) {
        if !self.clients.client_ids().is_empty() {
            warn!("Dropping document session {:?} with connected clients", self.key);
        }
    }
}
