//! `inventia-vault`: durable, content-addressed document store used by both the local
//! **node** (offline cache + local-only documents) and the **hub** (authoritative cloud copy,
//! accounts, teams, ACLs). Backed by a single SQLite file in WAL mode.
//!
//! Object model (Merkle DAG, objects stored as JSON bytes, addressed by blake3 hex):
//!   Commit -> Tree -> Tab* -> Feature*
//! Only changed features/tabs produce new objects, so an edit commit costs a few KB.
//!
//! CONTRACT: the public API in this file is depended on by `inventia-server` (hub + node).
//! Do not change signatures without updating all callers.
#![forbid(unsafe_code)]

pub mod auth;
pub mod ids;
pub mod merge;
mod merge_impl;
mod objects;
mod schema;
mod store;

use inventia_protocol::cloud::{
    CommitKind, CommitObject, DocFilter, DocOwner, DocumentPatch, DocumentState, ObjectHash,
    ObjectKind, Permissions, Principal, RefOp, RefsSnapshot, RemoteId, ShareEntry, TeamId,
    TeamInfo, TeamRole, UserId, UserInfo, WireObject,
};
use inventia_protocol::cloud::DocId;
use inventia_protocol::scene::StudioTabId;

pub use ids::IdAllocator;
pub use merge::{MergeResult, diff_states, merge_states, preview_merge};

#[derive(thiserror::Error, Debug)]
pub enum VaultError {
    #[error("database error: {0}")]
    Db(String),
    #[error("serialization error: {0}")]
    Serde(String),
    #[error("object {0} not found")]
    MissingObject(ObjectHash),
    #[error("object hash mismatch: expected {expected}, got {actual}")]
    HashMismatch { expected: ObjectHash, actual: ObjectHash },
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("invalid: {0}")]
    Invalid(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("branch head moved (expected {expected:?}, actual {actual:?})")]
    Conflict { expected: Option<ObjectHash>, actual: Option<ObjectHash> },
}

pub type VaultResult<T> = Result<T, VaultError>;

/// Document metadata row. On a hub it is authoritative; on a node it is the cached view of
/// the hub's row (or the authoritative row of a local-only document).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DocRecord {
    pub doc_id: DocId,
    pub name: String,
    pub description: String,
    pub owner: DocOwner,
    /// Node: hub the doc belongs to (`LOCAL_REMOTE_ID` = local-only). Hub: always `"local"`.
    pub remote_id: RemoteId,
    pub created_at_ms: i64,
    pub modified_at_ms: i64,
    pub modified_by: String,
    pub is_public: bool,
    pub is_library: bool,
    pub trashed: bool,
    pub default_branch: String,
    /// Node only: keep fully synced for offline use.
    pub available_offline: bool,
}

/// One account as the hub's admin tools list it (`Vault::list_accounts`): never the password
/// hash.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountSummary {
    pub user: UserInfo,
    pub disabled: bool,
    pub created_at_ms: i64,
    /// Sessions that have not expired.
    pub live_sessions: u64,
}

/// Metadata supplied when committing.
#[derive(Clone, Debug)]
pub struct CommitMeta {
    pub author_id: UserId,
    pub author_email: String,
    pub message: String,
    pub kind: CommitKind,
    pub active_tab_id: StudioTabId,
    /// Extra parents beyond the branch head (merge commits).
    pub extra_parents: Vec<ObjectHash>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommitInfo {
    pub hash: ObjectHash,
    /// Vault-local monotonically increasing sequence number (stable for this vault only).
    pub seq: u64,
    pub commit: CommitObject,
}

/// Content-addressed vault. Cheap to share: wrap in `Arc`. Internally synchronized.
pub struct Vault {
    pub(crate) inner: store::Store,
}

impl Vault {
    /// Open or create the vault at `path` (creates parent dirs, runs migrations, WAL mode).
    pub fn open(path: &std::path::Path) -> VaultResult<Self> {
        Ok(Self { inner: store::Store::open(path)? })
    }

    pub fn open_in_memory() -> VaultResult<Self> {
        Ok(Self { inner: store::Store::open_in_memory()? })
    }

    // ---- generic key/value (node settings: remotes, tokens, node id, recents) -------------
    pub fn kv_get(&self, key: &str) -> VaultResult<Option<String>> {
        self.inner.kv_get(key)
    }
    pub fn kv_set(&self, key: &str, value: Option<&str>) -> VaultResult<()> {
        self.inner.kv_set(key, value)
    }

    // ---- objects ------------------------------------------------------------------------
    /// Store raw bytes, returning their blake3 hex hash (idempotent).
    pub fn put_object(&self, kind: ObjectKind, bytes: &[u8]) -> VaultResult<ObjectHash> {
        self.inner.put_object(kind, bytes)
    }
    /// Store received objects after verifying every hash (all-or-nothing transaction).
    pub fn put_wire_objects(&self, objects: &[WireObject]) -> VaultResult<()> {
        self.inner.put_wire_objects(objects)
    }
    pub fn get_object(&self, hash: &str) -> VaultResult<Option<(ObjectKind, Vec<u8>)>> {
        self.inner.get_object(hash)
    }
    pub fn has_object(&self, hash: &str) -> VaultResult<bool> {
        self.inner.has_object(hash)
    }
    /// Subset of `hashes` not present locally.
    pub fn missing_objects(&self, hashes: &[ObjectHash]) -> VaultResult<Vec<ObjectHash>> {
        self.inner.missing_objects(hashes)
    }
    /// Export objects as wire objects (missing ones skipped).
    pub fn export_objects(&self, hashes: &[ObjectHash]) -> VaultResult<Vec<WireObject>> {
        self.inner.export_objects(hashes)
    }
    /// Tree + tab + feature hashes referenced by ONE commit (not its parents).
    pub fn commit_content_hashes(&self, commit: &str) -> VaultResult<Vec<ObjectHash>> {
        self.inner.commit_content_hashes(commit)
    }
    /// Hashes needed to fully materialize `commit` and all its ancestors that are absent locally
    /// (commits and their content). Used by the hub to validate pushes and by nodes to fetch.
    pub fn missing_closure(&self, commit: &str) -> VaultResult<Vec<ObjectHash>> {
        self.inner.missing_closure(commit)
    }

    // ---- states & commits ---------------------------------------------------------------
    /// Write a document state as Feature/Tab/Tree objects; returns the tree hash.
    /// The state is canonicalized first.
    pub fn write_state(&self, state: &DocumentState) -> VaultResult<ObjectHash> {
        self.inner.write_state(state)
    }
    pub fn read_tree(&self, tree: &str) -> VaultResult<DocumentState> {
        self.inner.read_tree(tree)
    }
    /// State at a commit.
    pub fn state_at(&self, commit: &str) -> VaultResult<DocumentState> {
        self.inner.state_at(commit)
    }
    pub fn read_commit(&self, commit: &str) -> VaultResult<CommitInfo> {
        self.inner.read_commit(commit)
    }
    pub fn commit_by_seq(&self, seq: u64) -> VaultResult<Option<CommitInfo>> {
        self.inner.commit_by_seq(seq)
    }

    /// Commit `state` onto `branch` of `doc_id` with compare-and-swap on the branch head:
    /// fails with `VaultError::Conflict` if the head is not `expected_head`.
    /// If `amend` is true and the head commit has the same author + message and is younger
    /// than 3 s, the head is replaced instead (coalesces drags into one microversion);
    /// callers must only amend commits that were not yet pushed.
    /// Returns the new head. Creates the branch if `expected_head` is None and it is absent.
    /// If the state equals the head's state, no commit is created and the head is returned.
    pub fn commit_state(
        &self,
        doc_id: &str,
        branch: &str,
        expected_head: Option<&str>,
        state: &DocumentState,
        meta: CommitMeta,
        amend: bool,
    ) -> VaultResult<CommitInfo> {
        self.inner.commit_state(doc_id, branch, expected_head, state, meta, amend)
    }

    /// History reachable from `head`, newest first (by timestamp, ties by seq), commits with
    /// `seq < before_seq` only when given. Merges include both parents' history.
    pub fn log(&self, head: &str, before_seq: Option<u64>, limit: usize) -> VaultResult<Vec<CommitInfo>> {
        self.inner.log(head, before_seq, limit)
    }
    pub fn merge_base(&self, a: &str, b: &str) -> VaultResult<Option<ObjectHash>> {
        self.inner.merge_base(a, b)
    }
    /// True if `ancestor` is reachable from `descendant` (or equal).
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> VaultResult<bool> {
        self.inner.is_ancestor(ancestor, descendant)
    }
    /// Commit objects reachable from `heads`, stopping at commits in `have` (exclusive),
    /// newest first, at most `limit`; bool = truncated.
    pub fn commits_between(
        &self,
        heads: &[ObjectHash],
        have: &[ObjectHash],
        limit: usize,
    ) -> VaultResult<(Vec<WireObject>, bool)> {
        self.inner.commits_between(heads, have, limit)
    }

    // ---- refs ---------------------------------------------------------------------------
    pub fn refs(&self, doc_id: &str) -> VaultResult<RefsSnapshot> {
        self.inner.refs(doc_id)
    }
    pub fn branch_head(&self, doc_id: &str, branch: &str) -> VaultResult<Option<ObjectHash>> {
        self.inner.branch_head(doc_id, branch)
    }
    /// Atomic compare-and-swap of all ops. `Ok(Err(current))` when any expectation fails.
    /// Validates that every new commit's closure is present (`VaultError::MissingObject`).
    pub fn apply_ref_ops(&self, doc_id: &str, ops: &[RefOp]) -> VaultResult<Result<(), RefsSnapshot>> {
        self.inner.apply_ref_ops(doc_id, ops, false)
    }
    /// Hub: [`Self::apply_ref_ops`] that also records every commit the new refs reach as part of
    /// the document's history (same transaction), see [`Self::new_doc_commits`].
    pub fn apply_ref_ops_recording(&self, doc_id: &str, ops: &[RefOp]) -> VaultResult<Result<(), RefsSnapshot>> {
        self.inner.apply_ref_ops(doc_id, ops, true)
    }
    /// Hub: commits reachable from `targets` that are not yet part of `doc_id`'s recorded history,
    /// with their author ids (`MissingObject` when one is not stored, `Invalid` above `limit`).
    pub fn new_doc_commits(
        &self,
        doc_id: &str,
        targets: &[ObjectHash],
        limit: usize,
    ) -> VaultResult<Vec<(ObjectHash, UserId)>> {
        self.inner.new_doc_commits(doc_id, targets, limit)
    }
    /// Hub: is `hash` an object of `doc_id`'s recorded history (one of its commits, or a tree /
    /// tab / feature of one; `doc_objects` is filled by [`Self::apply_ref_ops_recording`])?
    pub fn doc_has_object(&self, doc_id: &str, hash: &str) -> VaultResult<bool> {
        self.inner.doc_has_object(doc_id, hash)
    }
    /// Hub: is `commit` part of `doc_id`'s recorded history?
    pub fn doc_has_commit(&self, doc_id: &str, commit: &str) -> VaultResult<bool> {
        self.inner.doc_has_commit(doc_id, commit)
    }
    /// Node only: last known refs of the hub for this doc ("remote-tracking refs").
    pub fn remote_refs(&self, doc_id: &str) -> VaultResult<Option<RefsSnapshot>> {
        self.inner.remote_refs(doc_id)
    }
    pub fn set_remote_refs(&self, refs: &RefsSnapshot) -> VaultResult<()> {
        self.inner.set_remote_refs(refs)
    }

    // ---- documents ------------------------------------------------------------------------
    pub fn create_document(&self, rec: &DocRecord) -> VaultResult<()> {
        self.inner.create_document(rec)
    }
    /// Insert or replace (node caching hub metadata).
    pub fn upsert_document(&self, rec: &DocRecord) -> VaultResult<()> {
        self.inner.upsert_document(rec)
    }
    /// Node only: permissions the hub last reported for `account` (a hub user id, `""` = signed
    /// out) on `doc_id` of `remote_id`. `None` = never asked for this account.
    pub fn cached_permissions(&self, doc_id: &str, remote_id: &str, account: &str) -> VaultResult<Option<Permissions>> {
        self.inner.cached_permissions(doc_id, remote_id, account)
    }
    /// Node only: store (`Some`) or forget (`None`) the cached permissions of one account. The
    /// document row must exist; rows go away with the document.
    pub fn set_cached_permissions(
        &self,
        doc_id: &str,
        remote_id: &str,
        account: &str,
        perms: Option<Permissions>,
    ) -> VaultResult<()> {
        self.inner.set_cached_permissions(doc_id, remote_id, account, perms)
    }
    pub fn get_document(&self, doc_id: &str) -> VaultResult<Option<DocRecord>> {
        self.inner.get_document(doc_id)
    }
    pub fn update_document(&self, doc_id: &str, patch: &DocumentPatch, modified_by: &str) -> VaultResult<DocRecord> {
        self.inner.update_document(doc_id, patch, modified_by)
    }
    pub fn touch_document(&self, doc_id: &str, modified_by: &str) -> VaultResult<()> {
        self.inner.touch_document(doc_id, modified_by)
    }
    pub fn list_documents(&self) -> VaultResult<Vec<DocRecord>> {
        self.inner.list_documents()
    }
    /// Removes the document row, refs, shares, recents (objects are left for GC).
    pub fn delete_document(&self, doc_id: &str) -> VaultResult<()> {
        self.inner.delete_document(doc_id)
    }
    /// Drop objects unreachable from any ref / remote ref / version. Returns removed count.
    pub fn gc(&self) -> VaultResult<usize> {
        self.inner.gc()
    }
    pub fn touch_recent(&self, user_id: &str, doc_id: &str) -> VaultResult<()> {
        self.inner.touch_recent(user_id, doc_id)
    }

    // ---- hub: users & sessions (see `auth.rs` for hashing) ------------------------------
    /// Self-registration: never a server admin (see [`Self::create_first_admin`]). Email is
    /// normalized (trim + lowercase).
    pub fn create_user(&self, email: &str, display_name: &str, password: &str) -> VaultResult<UserInfo> {
        self.inner.create_user(email, display_name, password, false, false)
    }
    /// The hub's first server admin (`inventia-server admin user create <email> --admin` on the hub
    /// machine):
    /// temporary password (`must_change_password`), admin flag. Refused with `AlreadyExists` when a
    /// server admin exists; the check runs inside the insert's transaction, so of concurrent calls
    /// exactly one succeeds.
    pub fn create_first_admin(&self, email: &str, display_name: &str, temporary_password: &str) -> VaultResult<UserInfo> {
        self.inner.create_user(email, display_name, temporary_password, true, true)
    }
    /// Number of server admins (enabled or not).
    pub fn server_admin_count(&self) -> VaultResult<u64> {
        self.inner.server_admin_count()
    }
    /// Admin path (hub `CreateAccount` by a server admin, admin shell): like `create_user`, but
    /// the account is flagged `must_change_password`, so its first session can only change it.
    pub fn create_user_with_temporary_password(
        &self,
        email: &str,
        display_name: &str,
        temporary_password: &str,
    ) -> VaultResult<UserInfo> {
        self.inner.create_user(email, display_name, temporary_password, true, false)
    }
    /// Self-service change: `Ok(None)` when `current` is wrong. `new` must pass the shared rule
    /// (`VaultError::Invalid`). Clears `must_change_password` and deletes every other session of
    /// the account (the one with `keep_token` survives).
    pub fn change_password(
        &self,
        user_id: &str,
        current: &str,
        new: &str,
        keep_token: Option<&str>,
    ) -> VaultResult<Option<UserInfo>> {
        self.inner.change_password(user_id, current, new, keep_token)
    }
    /// Self-service profile change: `display_name` (shared `display_name_problem` rule) and/or the
    /// picture (`Some(Some(png))` sets a PNG of at most 256 KiB, `Some(None)` removes, `None`
    /// keeps). The vault only checks the PNG signature and size: the hub validates and re-encodes
    /// uploads to `AVATAR_SIZE_PX` first.
    pub fn update_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        avatar_png: Option<Option<&[u8]>>,
    ) -> VaultResult<UserInfo> {
        self.inner.update_profile(user_id, display_name, avatar_png)
    }
    /// Grant or revoke the server-admin flag (admin shell). Takes effect on the hub's next
    /// request of that account (the flag is re-read per request); revoking the last admin is
    /// refused (`VaultError::Invalid`).
    pub fn set_server_admin(&self, user_id: &str, admin: bool) -> VaultResult<UserInfo> {
        self.inner.set_server_admin(user_id, admin)
    }
    /// Disable (no sign-in; all sessions deleted, so live hub connections are refused on their
    /// next request) or re-enable an account. The last enabled server admin is refused.
    pub fn set_user_disabled(&self, user_id: &str, disabled: bool) -> VaultResult<UserInfo> {
        self.inner.set_user_disabled(user_id, disabled)
    }
    /// Deletes every session of the account except `keep_token`'s (`None` = all). Live hub
    /// connections notice on their next request (session re-check); the hub also signs them out
    /// at once when it made the change itself (`Hub::sign_out_user`).
    pub fn revoke_sessions(&self, user_id: &str, keep_token: Option<&str>) -> VaultResult<usize> {
        self.inner.revoke_sessions(user_id, keep_token)
    }
    /// Removes an account (sessions and team memberships cascade, direct shares and recents are
    /// deleted, owned documents move to `fallback_owner`). The last server admin is refused
    /// (`VaultError::Invalid`).
    pub fn delete_user(&self, user_id: &str, fallback_owner: &str) -> VaultResult<()> {
        self.inner.delete_user(user_id, fallback_owner)
    }
    /// Admin reset: temporary password (shared rule), `must_change_password` set, ALL sessions
    /// of the account deleted.
    pub fn reset_password(&self, user_id: &str, temporary_password: &str) -> VaultResult<UserInfo> {
        self.inner.reset_password(user_id, temporary_password)
    }
    /// `Ok(None)` on wrong email/password (constant-time-ish; never reveals which).
    pub fn verify_password(&self, email: &str, password: &str) -> VaultResult<Option<UserInfo>> {
        self.inner.verify_password(email, password)
    }
    /// Creates a session; returns the opaque bearer token (only its hash is stored).
    pub fn create_session(&self, user_id: &str, ttl_days: u32) -> VaultResult<String> {
        self.inner.create_session(user_id, ttl_days)
    }
    /// Account of a live session: `None` when the token is unknown, expired (the row is then
    /// deleted) or its account is disabled. The hub calls this on every signed-in request.
    pub fn session_user(&self, token: &str) -> VaultResult<Option<UserInfo>> {
        self.inner.session_user(token)
    }
    pub fn delete_session(&self, token: &str) -> VaultResult<()> {
        self.inner.delete_session(token)
    }
    pub fn get_user(&self, user_id: &str) -> VaultResult<Option<UserInfo>> {
        self.inner.get_user(user_id)
    }
    pub fn find_user_by_email(&self, email: &str) -> VaultResult<Option<UserInfo>> {
        self.inner.find_user_by_email(email)
    }
    pub fn search_users(&self, query: &str, limit: usize) -> VaultResult<Vec<UserInfo>> {
        self.inner.search_users(query, limit)
    }
    pub fn user_count(&self) -> VaultResult<u64> {
        self.inner.user_count()
    }
    /// Every account (admin tools; never the password hash), ordered by email.
    pub fn list_accounts(&self) -> VaultResult<Vec<AccountSummary>> {
        self.inner.list_accounts()
    }

    // ---- hub: teams ------------------------------------------------------------------------
    /// Creator becomes Admin.
    pub fn create_team(&self, creator: &str, name: &str, description: &str) -> VaultResult<TeamInfo> {
        self.inner.create_team(creator, name, description)
    }
    pub fn update_team(&self, team_id: &str, name: &str, description: &str) -> VaultResult<()> {
        self.inner.update_team(team_id, name, description)
    }
    /// Team-owned documents are transferred to `fallback_owner` (the deleting admin).
    pub fn delete_team(&self, team_id: &str, fallback_owner: &str) -> VaultResult<()> {
        self.inner.delete_team(team_id, fallback_owner)
    }
    pub fn set_team_member(&self, team_id: &str, user_id: &str, role: TeamRole) -> VaultResult<()> {
        self.inner.set_team_member(team_id, user_id, role)
    }
    /// Refuses to remove the last Admin (`VaultError::Invalid`).
    pub fn remove_team_member(&self, team_id: &str, user_id: &str) -> VaultResult<()> {
        self.inner.remove_team_member(team_id, user_id)
    }
    pub fn team_role(&self, team_id: &str, user_id: &str) -> VaultResult<Option<TeamRole>> {
        self.inner.team_role(team_id, user_id)
    }
    pub fn get_team(&self, team_id: &str, viewer: &str) -> VaultResult<Option<TeamInfo>> {
        self.inner.get_team(team_id, viewer)
    }
    /// Documents a team's membership gives access to: owned by the team or shared with it
    /// (sorted, no duplicates). The hub re-announces them when members change.
    pub fn team_document_ids(&self, team_id: &str) -> VaultResult<Vec<DocId>> {
        self.inner.team_document_ids(team_id)
    }
    /// Every team with its members (admin tools; `my_role` = `None`), ordered by name.
    pub fn list_teams(&self) -> VaultResult<Vec<TeamInfo>> {
        self.inner.list_teams()
    }
    /// Teams the user belongs to (all teams for server admins), `my_role` filled.
    pub fn teams_for_user(&self, user_id: &str) -> VaultResult<Vec<TeamInfo>> {
        self.inner.teams_for_user(user_id)
    }

    // ---- hub: sharing & permissions ---------------------------------------------------------
    /// Upsert a share entry; `Permissions::NONE` removes it. `Principal::Public` drives
    /// `is_public`.
    pub fn set_share(&self, doc_id: &str, principal: &Principal, perms: Permissions, granted_by: &str) -> VaultResult<()> {
        self.inner.set_share(doc_id, principal, perms, granted_by)
    }
    pub fn shares(&self, doc_id: &str) -> VaultResult<Vec<ShareEntry>> {
        self.inner.shares(doc_id)
    }
    /// Effective permissions = union of: owner (ALL) | team ownership (Admin: ALL,
    /// Member: Editor - or view/copy/link/export on an `is_library` document -, Guest: Viewer)
    /// | direct user share | shares to teams the user is in |
    /// Public share (if signed in) | server admin (ALL). `user = None` -> NONE.
    pub fn effective_permissions(&self, doc_id: &str, user: Option<&str>) -> VaultResult<Permissions> {
        self.inner.effective_permissions(doc_id, user)
    }
    /// Permissions of someone WITHOUT an account / session (hub: anonymous document-link
    /// access): the `Public` share entry intersected with `ANONYMOUS_PERMISSION_CAP`; `NONE`
    /// unless that includes VIEW, and for missing or trashed documents.
    pub fn anonymous_permissions(&self, doc_id: &str) -> VaultResult<Permissions> {
        self.inner.anonymous_permissions(doc_id)
    }
    /// Documents visible to `user_id` matching `filter` (hub side), with effective permissions.
    /// Trash scope only returns trashed docs the user can MANAGE; other scopes exclude trash.
    pub fn list_documents_for(&self, user_id: &str, filter: &DocFilter) -> VaultResult<Vec<(DocRecord, Permissions)>> {
        self.inner.list_documents_for(user_id, filter)
    }

    // ---- hub notices -----------------------------------------------------------------------
    /// Hub only: queue a change made by another process (the `inventia-server admin` tools) for
    /// the running hub to push to live connections (`body` is the hub's JSON). Notices older
    /// than an hour are pruned. Returns the notice id.
    pub fn push_hub_notice(&self, body: &str) -> VaultResult<i64> {
        self.inner.push_hub_notice(body)
    }
    /// Notices with an id above `after`, oldest first, at most `limit`.
    pub fn hub_notices_after(&self, after: i64, limit: usize) -> VaultResult<Vec<(i64, String)>> {
        self.inner.hub_notices_after(after, limit)
    }
    /// Id of the newest notice (0 = none); a starting hub skips everything up to it.
    pub fn last_hub_notice_id(&self) -> VaultResult<i64> {
        self.inner.last_hub_notice_id()
    }

    /// Ids of teams the user is a member of (used to route events).
    pub fn team_ids_for_user(&self, user_id: &str) -> VaultResult<Vec<TeamId>> {
        self.inner.team_ids_for_user(user_id)
    }
}

/// Milliseconds since UNIX epoch.
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// blake3 hex of bytes.
pub fn hash_bytes(bytes: &[u8]) -> ObjectHash {
    blake3::hash(bytes).to_hex().to_string()
}

/// Cryptographically random 128-bit id, 32 hex chars.
pub fn random_id() -> String {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).expect("OS RNG unavailable");
    hex::encode(b)
}

#[cfg(test)]
mod tests;
