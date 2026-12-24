//! SQLite-backed implementation behind `Vault`.
//!
//! One `rusqlite::Connection` behind a `Mutex`; every multi-step write runs in a single
//! `IMMEDIATE` transaction. Slow CPU work that does not need the database (argon2) runs
//! outside the lock.
//!
//! Commit graph: every stored Commit object is indexed in `commits` (vault-local `seq`,
//! timestamp, `complete` flag) and `commit_parents` (ordered parent edges), so DAG walks never
//! parse commit JSON. All walks are iterative (heaps / stacks / recursive CTEs), so histories of
//! 100k+ commits cannot overflow the stack.
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use inventia_protocol::cloud::*;
use inventia_protocol::scene::SavedStudioTab;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::objects::{self, TabObject, TreeObject};
use crate::{CommitInfo, CommitMeta, DocRecord, VaultError, VaultResult, auth, now_ms};

/// Window inside which consecutive same-author, same-message commits are amended.
pub(crate) const AMEND_WINDOW_MS: i64 = 3_000;
/// Objects younger than this are never collected by [`Store::gc`] (protects objects uploaded by
/// `PutObjects` whose `UpdateRefs` has not arrived yet).
pub(crate) const GC_GRACE_MS: i64 = 60 * 60 * 1000;
/// Recent documents kept per user.
const MAX_RECENTS_PER_USER: i64 = 200;
const MAX_USER_SEARCH: usize = 100;
/// Hub notices older than this are pruned (a hub that was down missed them anyway).
const HUB_NOTICE_TTL_MS: i64 = 60 * 60 * 1000;

pub(crate) fn db_err(e: rusqlite::Error) -> VaultError {
    VaultError::Db(e.to_string())
}

trait DbExt<T> {
    fn db(self) -> VaultResult<T>;
}
impl<T> DbExt<T> for Result<T, rusqlite::Error> {
    fn db(self) -> VaultResult<T> {
        self.map_err(db_err)
    }
}

pub(crate) struct Store {
    conn: Mutex<Connection>,
}

// ------------------------------------------------------------------------------------------
// Small row helpers
// ------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Node {
    seq: i64,
    ts: i64,
    complete: bool,
}

fn role_to_str(r: TeamRole) -> &'static str {
    match r {
        TeamRole::Admin => "admin",
        TeamRole::Member => "member",
        TeamRole::Guest => "guest",
    }
}

fn role_from_str(s: &str) -> TeamRole {
    match s {
        "admin" => TeamRole::Admin,
        "member" => TeamRole::Member,
        _ => TeamRole::Guest,
    }
}

/// Permissions a team role grants on a document owned by that team. On a team library
/// (`is_library`) only Admins edit: Members get the "view & import" preset (view, copy,
/// insert / derive, export). Non-library documents: Admin ALL, Member Editor, Guest Viewer.
fn role_permissions(r: TeamRole, is_library: bool) -> Permissions {
    match r {
        TeamRole::Admin => Permissions::ALL,
        TeamRole::Member if is_library => ShareRole::ViewerImport.base_permissions(),
        TeamRole::Member => ShareRole::Editor.base_permissions(),
        TeamRole::Guest => ShareRole::Viewer.base_permissions(),
    }
}

fn owner_cols(o: &DocOwner) -> (&'static str, &str, &str) {
    match o {
        DocOwner::User { user_id, email } => ("user", user_id.as_str(), email.as_str()),
        DocOwner::Team { team_id, name } => ("team", team_id.as_str(), name.as_str()),
    }
}

fn principal_cols(p: &Principal) -> (&'static str, &str, &str) {
    match p {
        Principal::User { user_id, email } => ("user", user_id.as_str(), email.as_str()),
        Principal::Team { team_id, name } => ("team", team_id.as_str(), name.as_str()),
        Principal::Public => ("public", "", ""),
    }
}

fn new_id() -> VaultResult<String> {
    let mut b = [0u8; 16];
    auth::random_bytes(&mut b)?;
    Ok(hex::encode(b))
}

const DOC_SELECT: &str = "SELECT d.doc_id, d.name, d.description, d.owner_kind, d.owner_id,
        COALESCE(CASE d.owner_kind WHEN 'user' THEN u.email ELSE t.name END, d.owner_name),
        d.remote_id, d.created_at, d.modified_at, d.modified_by, d.is_public, d.is_library,
        d.trashed, d.default_branch, d.available_offline
    FROM documents d
    LEFT JOIN users u ON d.owner_kind = 'user' AND u.user_id = d.owner_id
    LEFT JOIN teams t ON d.owner_kind = 'team' AND t.team_id = d.owner_id";

fn doc_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<DocRecord> {
    let owner_kind: String = r.get(3)?;
    let owner_id: String = r.get(4)?;
    let owner_name: String = r.get(5)?;
    let owner = if owner_kind == "team" {
        DocOwner::Team { team_id: owner_id, name: owner_name }
    } else {
        DocOwner::User { user_id: owner_id, email: owner_name }
    };
    Ok(DocRecord {
        doc_id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        owner,
        remote_id: r.get(6)?,
        created_at_ms: r.get(7)?,
        modified_at_ms: r.get(8)?,
        modified_by: r.get(9)?,
        is_public: r.get(10)?,
        is_library: r.get(11)?,
        trashed: r.get(12)?,
        default_branch: r.get(13)?,
        available_offline: r.get(14)?,
    })
}

/// Column order read by [`user_from_row`] (prefix `u.` when joining).
const USER_COLS: &str = "user_id, email, display_name, is_server_admin, must_change_password, avatar_png";
const USER_SELECT: &str =
    "SELECT user_id, email, display_name, is_server_admin, must_change_password, avatar_png FROM users";
/// Largest stored picture (the hub stores `AVATAR_SIZE_PX` PNGs, far smaller than this).
pub(crate) const MAX_STORED_AVATAR_BYTES: usize = 256 * 1024;
const PNG_SIGNATURE: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

fn user_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserInfo> {
    Ok(UserInfo {
        user_id: r.get(0)?,
        email: r.get(1)?,
        display_name: r.get(2)?,
        is_server_admin: r.get(3)?,
        must_change_password: r.get(4)?,
        avatar_png: r.get(5)?,
    })
}

// ------------------------------------------------------------------------------------------
// Object / commit-graph primitives on a connection (usable inside transactions)
// ------------------------------------------------------------------------------------------

fn obj_get(c: &Connection, hash: &str) -> VaultResult<Option<(ObjectKind, Vec<u8>)>> {
    let row: Option<(i64, Vec<u8>)> = c
        .prepare_cached("SELECT kind, bytes FROM objects WHERE hash = ?1")
        .db()?
        .query_row([hash], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()
        .db()?;
    match row {
        Some((k, b)) => Ok(Some((objects::kind_from_i64(k)?, b))),
        None => Ok(None),
    }
}

fn obj_bytes(c: &Connection, hash: &str, kind: ObjectKind) -> VaultResult<Vec<u8>> {
    match obj_get(c, hash)? {
        Some((k, b)) if k == kind => Ok(b),
        Some((k, _)) => Err(VaultError::Invalid(format!("object {hash} is a {k:?}, expected {kind:?}"))),
        None => Err(VaultError::MissingObject(hash.to_string())),
    }
}

fn obj_has(c: &Connection, hash: &str) -> VaultResult<bool> {
    c.prepare_cached("SELECT 1 FROM objects WHERE hash = ?1")
        .db()?
        .exists([hash])
        .db()
}

/// Insert raw bytes (caller validated them). Returns true if newly inserted. An object that is
/// already present is touched instead (see [`obj_touch`]).
fn obj_insert(c: &Connection, hash: &str, kind: ObjectKind, bytes: &[u8]) -> VaultResult<bool> {
    let n = c
        .prepare_cached("INSERT OR IGNORE INTO objects (hash, kind, bytes, created_at) VALUES (?1, ?2, ?3, ?4)")
        .db()?
        .execute(params![hash, objects::kind_to_i64(kind), bytes, now_ms()])
        .db()?;
    if n == 0 {
        obj_touch(c, hash)?;
    }
    Ok(n > 0)
}

/// Restart the GC grace period of a present object. Objects are content-addressed and
/// shared: one that became unreachable long ago can be needed again by a reference that is
/// being established (written, or found present by `missing_objects`, before the ref update
/// lands in a later transaction). Its age must count from that reuse, or a GC pass in between
/// deletes it and leaves the new ref pointing at a missing object ("Cannot load document
/// state: object ... not found").
fn obj_touch(c: &Connection, hash: &str) -> VaultResult<()> {
    c.prepare_cached("UPDATE objects SET created_at = ?2 WHERE hash = ?1 AND created_at < ?2")
        .db()?
        .execute(params![hash, now_ms()])
        .db()?;
    Ok(())
}

/// Serialize + validate + store an object produced locally. Returns its hash.
fn obj_put_value<T: serde::Serialize>(c: &Connection, kind: ObjectKind, v: &T) -> VaultResult<ObjectHash> {
    let bytes = objects::to_json(v)?;
    let hash = crate::hash_bytes(&bytes);
    if obj_has(c, &hash)? {
        obj_touch(c, &hash)?;
    } else {
        // Round-trip check catches values JSON cannot represent (NaN / infinity become `null`).
        objects::validate(kind, &bytes).map_err(|e| {
            VaultError::Invalid(format!("{kind:?} object cannot be stored losslessly (non-finite number?): {e}"))
        })?;
        obj_insert(c, &hash, kind, &bytes)?;
    }
    Ok(hash)
}

fn index_commit(c: &Connection, hash: &str, commit: &CommitObject, complete: bool) -> VaultResult<()> {
    let n = c
        .prepare_cached(
            "INSERT OR IGNORE INTO commits (hash, tree, timestamp_ms, complete) VALUES (?1, ?2, ?3, ?4)",
        )
        .db()?
        .execute(params![hash, commit.tree, commit.timestamp_ms, complete])
        .db()?;
    if n > 0 {
        let mut st = c
            .prepare_cached("INSERT OR IGNORE INTO commit_parents (child, idx, parent) VALUES (?1, ?2, ?3)")
            .db()?;
        for (i, p) in commit.parents.iter().enumerate() {
            st.execute(params![hash, i as i64, p]).db()?;
        }
    } else if complete {
        set_complete(c, hash)?;
    }
    Ok(())
}

fn set_complete(c: &Connection, hash: &str) -> VaultResult<()> {
    c.prepare_cached("UPDATE commits SET complete = 1 WHERE hash = ?1")
        .db()?
        .execute([hash])
        .db()?;
    Ok(())
}

fn node(c: &Connection, hash: &str) -> VaultResult<Option<Node>> {
    c.prepare_cached("SELECT seq, timestamp_ms, complete FROM commits WHERE hash = ?1")
        .db()?
        .query_row([hash], |r| Ok(Node { seq: r.get(0)?, ts: r.get(1)?, complete: r.get(2)? }))
        .optional()
        .db()
}

fn parents(c: &Connection, hash: &str) -> VaultResult<Vec<ObjectHash>> {
    let mut st = c
        .prepare_cached("SELECT parent FROM commit_parents WHERE child = ?1 ORDER BY idx")
        .db()?;
    let rows = st.query_map([hash], |r| r.get::<_, String>(0)).db()?;
    rows.collect::<Result<Vec<_>, _>>().db()
}

/// Commits reachable from `targets` that are not recorded in `doc_id`'s history (`doc_commits`),
/// with their author ids. A commit that is not stored -> `MissingObject`; more than `limit` ->
/// `Invalid`.
fn new_doc_commits_in(
    c: &Connection,
    doc_id: &str,
    targets: &[ObjectHash],
    limit: usize,
) -> VaultResult<Vec<(ObjectHash, UserId)>> {
    let mut out = Vec::new();
    let mut seen: HashSet<ObjectHash> = HashSet::new();
    let mut stack: Vec<ObjectHash> = targets.to_vec();
    let mut in_doc = c
        .prepare_cached("SELECT 1 FROM doc_commits WHERE doc_id = ?1 AND commit_hash = ?2")
        .db()?;
    while let Some(h) = stack.pop() {
        if !seen.insert(h.clone()) || in_doc.exists([doc_id, h.as_str()]).db()? {
            continue;
        }
        if node(c, &h)?.is_none() {
            return Err(VaultError::MissingObject(h));
        }
        let commit = read_commit_obj(c, &h)?;
        stack.extend(commit.parents.iter().cloned());
        out.push((h, commit.author_id));
        if out.len() > limit {
            return Err(VaultError::Invalid(format!("more than {limit} new commits in one ref update")));
        }
    }
    Ok(out)
}

fn read_commit_obj(c: &Connection, hash: &str) -> VaultResult<CommitObject> {
    objects::parse_commit(&obj_bytes(c, hash, ObjectKind::Commit)?)
}

fn read_commit_info(c: &Connection, hash: &str) -> VaultResult<CommitInfo> {
    let commit = read_commit_obj(c, hash)?;
    let n = match node(c, hash)? {
        Some(n) => n,
        None => {
            // Object present but not indexed (should not happen): index it now.
            index_commit(c, hash, &commit, false)?;
            node(c, hash)?.ok_or_else(|| VaultError::MissingObject(hash.to_string()))?
        }
    };
    Ok(CommitInfo { hash: hash.to_string(), seq: n.seq as u64, commit })
}

fn is_ancestor_in(c: &Connection, ancestor: &str, descendant: &str) -> VaultResult<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    c.prepare_cached(
        "WITH RECURSIVE anc(h) AS (
             SELECT ?1
             UNION
             SELECT p.parent FROM commit_parents p JOIN anc ON p.child = anc.h
         )
         SELECT 1 FROM anc WHERE h = ?2 LIMIT 1",
    )
    .db()?
    .exists([descendant, ancestor])
    .db()
}

fn write_state_in(c: &Connection, state: &DocumentState) -> VaultResult<ObjectHash> {
    let mut st = state.clone();
    st.canonicalize();
    let mut tab_hashes = Vec::with_capacity(st.tabs.len());
    for tab in &st.tabs {
        let mut feature_hashes = Vec::with_capacity(tab.features.len());
        for f in &tab.features {
            feature_hashes.push(obj_put_value(c, ObjectKind::Feature, f)?);
        }
        let tab_obj = TabObject { meta: objects::tab_meta(tab), feature_hashes };
        tab_hashes.push(obj_put_value(c, ObjectKind::Tab, &tab_obj)?);
    }
    let tree = TreeObject {
        tabs: tab_hashes,
        active_tab_id: st.active_tab_id,
        custom_scripts: st.custom_scripts,
    };
    obj_put_value(c, ObjectKind::Tree, &tree)
}

fn read_tree_in(c: &Connection, tree: &str) -> VaultResult<DocumentState> {
    let t = objects::parse_tree(&obj_bytes(c, tree, ObjectKind::Tree)?)?;
    let mut tabs = Vec::with_capacity(t.tabs.len());
    for th in &t.tabs {
        let tab = objects::parse_tab(&obj_bytes(c, th, ObjectKind::Tab)?)?;
        let mut meta: SavedStudioTab = tab.meta;
        meta.features = Vec::with_capacity(tab.feature_hashes.len());
        for fh in &tab.feature_hashes {
            meta.features.push(objects::parse_feature(&obj_bytes(c, fh, ObjectKind::Feature)?)?);
        }
        tabs.push(meta);
    }
    Ok(DocumentState { tabs, active_tab_id: t.active_tab_id, custom_scripts: t.custom_scripts })
}

/// Content hashes (tree, tabs, features) of a commit that are absent. `checked` caches objects
/// known present across calls.
fn missing_content(
    c: &Connection,
    tree: &str,
    checked: &mut HashSet<ObjectHash>,
    missing: &mut Vec<ObjectHash>,
) -> VaultResult<()> {
    if checked.contains(tree) {
        return Ok(());
    }
    let Some((_, tree_bytes)) = obj_get(c, tree)? else {
        missing.push(tree.to_string());
        return Ok(());
    };
    let t = objects::parse_tree(&tree_bytes)?;
    let mut complete = true;
    for th in &t.tabs {
        if checked.contains(th) {
            continue;
        }
        let Some((_, tab_bytes)) = obj_get(c, th)? else {
            missing.push(th.clone());
            complete = false;
            continue;
        };
        let tab = objects::parse_tab(&tab_bytes)?;
        let mut tab_complete = true;
        for fh in &tab.feature_hashes {
            if checked.contains(fh) {
                continue;
            }
            if obj_has(c, fh)? {
                checked.insert(fh.clone());
            } else {
                missing.push(fh.clone());
                tab_complete = false;
            }
        }
        if tab_complete {
            checked.insert(th.clone());
        } else {
            complete = false;
        }
    }
    if complete {
        checked.insert(tree.to_string());
    }
    Ok(())
}

fn missing_closure_in(c: &Connection, commit: &str) -> VaultResult<Vec<ObjectHash>> {
    let mut missing = Vec::new();
    let mut checked = HashSet::new();
    let mut visited: HashSet<ObjectHash> = HashSet::new();
    let mut walked = Vec::new();
    let mut stack = vec![commit.to_string()];
    while let Some(h) = stack.pop() {
        if !visited.insert(h.clone()) {
            continue;
        }
        let Some(n) = node(c, &h)? else {
            if obj_has(c, &h)? {
                // Present but unindexed: index and revisit.
                let obj = read_commit_obj(c, &h)?;
                index_commit(c, &h, &obj, false)?;
                visited.remove(&h);
                stack.push(h);
            } else {
                missing.push(h);
            }
            continue;
        };
        if n.complete {
            continue;
        }
        let commit_obj = read_commit_obj(c, &h)?;
        missing_content(c, &commit_obj.tree, &mut checked, &mut missing)?;
        walked.push(h);
        stack.extend(commit_obj.parents.into_iter().rev());
    }
    if missing.is_empty() {
        for h in &walked {
            set_complete(c, h)?;
        }
    }
    let mut seen = HashSet::new();
    missing.retain(|h| seen.insert(h.clone()));
    Ok(missing)
}

fn head_in(c: &Connection, doc_id: &str, branch: &str) -> VaultResult<Option<ObjectHash>> {
    c.prepare_cached("SELECT commit_hash FROM refs WHERE doc_id = ?1 AND kind = 'branch' AND name = ?2")
        .db()?
        .query_row([doc_id, branch], |r| r.get(0))
        .optional()
        .db()
}

fn set_branch_in(c: &Connection, doc_id: &str, branch: &str, commit: &str) -> VaultResult<()> {
    c.prepare_cached(
        "INSERT INTO refs (doc_id, kind, name, commit_hash, created_at) VALUES (?1, 'branch', ?2, ?3, ?4)
         ON CONFLICT(doc_id, kind, name) DO UPDATE SET commit_hash = excluded.commit_hash",
    )
    .db()?
    .execute(params![doc_id, branch, commit, now_ms()])
    .db()?;
    Ok(())
}

fn refs_in(c: &Connection, doc_id: &str) -> VaultResult<RefsSnapshot> {
    let mut st = c
        .prepare_cached("SELECT name, commit_hash FROM refs WHERE doc_id = ?1 AND kind = 'branch' ORDER BY name")
        .db()?;
    let branches = st
        .query_map([doc_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .db()?
        .collect::<Result<Vec<_>, _>>()
        .db()?;
    let mut st = c
        .prepare_cached(
            "SELECT name, description, commit_hash, created_by, created_at, branch FROM refs
             WHERE doc_id = ?1 AND kind = 'version' ORDER BY created_at, name",
        )
        .db()?;
    let versions = st
        .query_map([doc_id], |r| {
            Ok(VersionRef {
                name: r.get(0)?,
                description: r.get(1)?,
                commit: r.get(2)?,
                created_by: r.get(3)?,
                created_at_ms: r.get(4)?,
                branch: r.get(5)?,
            })
        })
        .db()?
        .collect::<Result<Vec<_>, _>>()
        .db()?;
    Ok(RefsSnapshot { doc_id: doc_id.to_string(), branches, versions })
}

fn get_doc_in(c: &Connection, doc_id: &str) -> VaultResult<Option<DocRecord>> {
    c.prepare_cached(&format!("{DOC_SELECT} WHERE d.doc_id = ?1"))
        .db()?
        .query_row([doc_id], doc_from_row)
        .optional()
        .db()
}

fn get_user_in(c: &Connection, user_id: &str) -> VaultResult<Option<UserInfo>> {
    c.prepare_cached(&format!("{USER_SELECT} WHERE user_id = ?1"))
        .db()?
        .query_row([user_id], user_from_row)
        .optional()
        .db()
}

fn team_role_in(c: &Connection, team_id: &str, user_id: &str) -> VaultResult<Option<TeamRole>> {
    let r: Option<String> = c
        .prepare_cached("SELECT role FROM team_members WHERE team_id = ?1 AND user_id = ?2")
        .db()?
        .query_row([team_id, user_id], |r| r.get(0))
        .optional()
        .db()?;
    Ok(r.as_deref().map(role_from_str))
}

fn admin_count(c: &Connection, team_id: &str) -> VaultResult<i64> {
    c.query_row(
        "SELECT COUNT(*) FROM team_members WHERE team_id = ?1 AND role = 'admin'",
        [team_id],
        |r| r.get(0),
    )
    .db()
}

fn upsert_share_in(c: &Connection, doc_id: &str, principal: &Principal, perms: Permissions, granted_by: &str) -> VaultResult<()> {
    let (kind, id, name) = principal_cols(principal);
    if perms == Permissions::NONE {
        c.execute(
            "DELETE FROM shares WHERE doc_id = ?1 AND principal_kind = ?2 AND principal_id = ?3",
            params![doc_id, kind, id],
        )
        .db()?;
    } else {
        c.execute(
            "INSERT INTO shares (doc_id, principal_kind, principal_id, principal_name, permissions, granted_by, granted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(doc_id, principal_kind, principal_id) DO UPDATE SET
                principal_name = excluded.principal_name, permissions = excluded.permissions,
                granted_by = excluded.granted_by, granted_at = excluded.granted_at",
            params![doc_id, kind, id, name, perms.0 as i64, granted_by, now_ms()],
        )
        .db()?;
    }
    if matches!(principal, Principal::Public) {
        c.execute(
            "UPDATE documents SET is_public = ?2 WHERE doc_id = ?1",
            params![doc_id, perms != Permissions::NONE],
        )
        .db()?;
    }
    Ok(())
}

fn get_team_in(c: &Connection, team_id: &str, viewer: &str) -> VaultResult<Option<TeamInfo>> {
    let row: Option<(String, String, String, i64)> = c
        .prepare_cached("SELECT team_id, name, description, created_at FROM teams WHERE team_id = ?1")
        .db()?
        .query_row([team_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()
        .db()?;
    let Some((team_id, name, description, created_at_ms)) = row else { return Ok(None) };
    let mut st = c
        .prepare_cached(
            "SELECT tm.user_id, u.email, u.display_name, tm.role FROM team_members tm
             JOIN users u ON u.user_id = tm.user_id WHERE tm.team_id = ?1
             ORDER BY CASE tm.role WHEN 'admin' THEN 0 WHEN 'member' THEN 1 ELSE 2 END, u.email",
        )
        .db()?;
    let members = st
        .query_map([&team_id], |r| {
            Ok(TeamMember {
                user_id: r.get(0)?,
                email: r.get(1)?,
                display_name: r.get(2)?,
                role: role_from_str(&r.get::<_, String>(3)?),
            })
        })
        .db()?
        .collect::<Result<Vec<_>, _>>()
        .db()?;
    let my_role = members.iter().find(|m| m.user_id == viewer).map(|m| m.role);
    Ok(Some(TeamInfo { team_id, name, description, members, my_role, created_at_ms }))
}

/// Everything about the requesting user needed to compute permissions.
struct PermCtx {
    user_id: String,
    /// False when `user_id` has no `users` row: such an id gets no permissions at all.
    exists: bool,
    is_admin: bool,
    team_roles: HashMap<String, TeamRole>,
}

fn perm_ctx(c: &Connection, user_id: &str) -> VaultResult<PermCtx> {
    let user = get_user_in(c, user_id)?;
    let exists = user.is_some();
    let is_admin = user.is_some_and(|u| u.is_server_admin);
    let mut st = c
        .prepare_cached("SELECT team_id, role FROM team_members WHERE user_id = ?1")
        .db()?;
    let team_roles = st
        .query_map([user_id], |r| Ok((r.get::<_, String>(0)?, role_from_str(&r.get::<_, String>(1)?))))
        .db()?
        .collect::<Result<HashMap<_, _>, _>>()
        .db()?;
    Ok(PermCtx { user_id: user_id.to_string(), exists, is_admin, team_roles })
}

/// A share row reduced to what permission evaluation needs.
#[derive(Clone, Debug)]
struct ShareRow {
    kind: String,
    id: String,
    perms: Permissions,
}

fn doc_shares(c: &Connection, doc_id: &str) -> VaultResult<Vec<ShareRow>> {
    let mut st = c
        .prepare_cached("SELECT principal_kind, principal_id, permissions FROM shares WHERE doc_id = ?1")
        .db()?;
    st.query_map([doc_id], |r| {
        Ok(ShareRow { kind: r.get(0)?, id: r.get(1)?, perms: Permissions(r.get::<_, i64>(2)? as u32) })
    })
    .db()?
    .collect::<Result<Vec<_>, _>>()
    .db()
}

fn compute_perms(rec: &DocRecord, ctx: &PermCtx, shares: &[ShareRow]) -> Permissions {
    if !ctx.exists {
        return Permissions::NONE;
    }
    if ctx.is_admin {
        return Permissions::ALL;
    }
    let mut p = Permissions::NONE;
    match &rec.owner {
        DocOwner::User { user_id, .. } if *user_id == ctx.user_id => return Permissions::ALL,
        DocOwner::Team { team_id, .. } => {
            if let Some(role) = ctx.team_roles.get(team_id) {
                p = p | role_permissions(*role, rec.is_library);
            }
        }
        DocOwner::User { .. } => {}
    }
    for s in shares {
        let applies = match s.kind.as_str() {
            "user" => s.id == ctx.user_id,
            "team" => ctx.team_roles.contains_key(&s.id),
            "public" => true,
            _ => false,
        };
        if applies {
            p = p | s.perms;
        }
    }
    p
}

// ------------------------------------------------------------------------------------------
// Store
// ------------------------------------------------------------------------------------------

impl Store {
    pub(crate) fn open(path: &std::path::Path) -> VaultResult<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| VaultError::Db(format!("cannot create {}: {e}", parent.display())))?;
        }
        let mut conn = Connection::open(path).db()?;
        // Version check FIRST: a refused (old) vault must stay byte-identical, and switching it
        // to WAL would already rewrite its header.
        crate::schema::init_schema(&mut conn, &path.display().to_string())?;
        crate::schema::configure(&conn, false)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub(crate) fn open_in_memory() -> VaultResult<Self> {
        let mut conn = Connection::open_in_memory().db()?;
        crate::schema::configure(&conn, true)?;
        crate::schema::init_schema(&mut conn, "in-memory vault")?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    /// Poisoning is harmless here: SQLite rolls back any transaction a panicking thread left.
    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` in one IMMEDIATE transaction; commits on `Ok`, rolls back on `Err`.
    fn write<T>(&self, f: impl FnOnce(&Connection) -> VaultResult<T>) -> VaultResult<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).db()?;
        let out = f(&tx)?;
        tx.commit().db()?;
        Ok(out)
    }

    // ---- kv ---------------------------------------------------------------------------------

    pub(crate) fn kv_get(&self, key: &str) -> VaultResult<Option<String>> {
        let c = self.lock();
        c.query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .db()
    }

    pub(crate) fn kv_set(&self, key: &str, value: Option<&str>) -> VaultResult<()> {
        let c = self.lock();
        match value {
            Some(v) => c
                .execute(
                    "INSERT INTO kv (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    [key, v],
                )
                .db()?,
            None => c.execute("DELETE FROM kv WHERE key = ?1", [key]).db()?,
        };
        Ok(())
    }

    // ---- objects ----------------------------------------------------------------------------

    pub(crate) fn put_object(&self, kind: ObjectKind, bytes: &[u8]) -> VaultResult<ObjectHash> {
        let commit = objects::validate(kind, bytes)?;
        let hash = crate::hash_bytes(bytes);
        self.write(|c| {
            obj_insert(c, &hash, kind, bytes)?;
            if let Some(commit) = &commit {
                index_commit(c, &hash, commit, false)?;
            }
            Ok(())
        })?;
        Ok(hash)
    }

    pub(crate) fn put_wire_objects(&self, objs: &[WireObject]) -> VaultResult<()> {
        // Verify everything before touching the database (all-or-nothing).
        let mut commits: Vec<(&str, CommitObject)> = Vec::new();
        for o in objs {
            let actual = crate::hash_bytes(&o.bytes);
            if actual != o.hash {
                return Err(VaultError::HashMismatch { expected: o.hash.clone(), actual });
            }
            if let Some(c) = objects::validate(o.kind, &o.bytes)? {
                commits.push((o.hash.as_str(), c));
            }
        }
        // Index commits parents-first so vault-local seq numbers follow topology within a batch.
        let order = topo_order(&commits);
        self.write(|c| {
            for o in objs {
                obj_insert(c, &o.hash, o.kind, &o.bytes)?;
            }
            for i in order {
                let (h, commit) = &commits[i];
                index_commit(c, h, commit, false)?;
            }
            Ok(())
        })
    }

    pub(crate) fn get_object(&self, hash: &str) -> VaultResult<Option<(ObjectKind, Vec<u8>)>> {
        obj_get(&self.lock(), hash)
    }

    pub(crate) fn has_object(&self, hash: &str) -> VaultResult<bool> {
        obj_has(&self.lock(), hash)
    }

    /// Subset of `hashes` not present. The present ones are touched ([`obj_touch`]): the caller
    /// is about to reference them.
    pub(crate) fn missing_objects(&self, hashes: &[ObjectHash]) -> VaultResult<Vec<ObjectHash>> {
        self.write(|c| {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for h in hashes {
                if seen.insert(h.as_str()) {
                    if obj_has(c, h)? {
                        obj_touch(c, h)?;
                    } else {
                        out.push(h.clone());
                    }
                }
            }
            Ok(out)
        })
    }

    /// Test hook: make every object look `age_ms` old (GC grace tests).
    #[cfg(test)]
    pub(crate) fn age_objects_for_test(&self, age_ms: i64) {
        self.lock().execute("UPDATE objects SET created_at = ?1", [now_ms() - age_ms]).expect("age objects");
    }

    pub(crate) fn export_objects(&self, hashes: &[ObjectHash]) -> VaultResult<Vec<WireObject>> {
        let c = self.lock();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for h in hashes {
            if !seen.insert(h.as_str()) {
                continue;
            }
            if let Some((kind, bytes)) = obj_get(&c, h)? {
                out.push(WireObject { hash: h.clone(), kind, bytes });
            }
        }
        Ok(out)
    }

    pub(crate) fn commit_content_hashes(&self, commit: &str) -> VaultResult<Vec<ObjectHash>> {
        commit_content_hashes_in(&self.lock(), commit)
    }

    pub(crate) fn doc_has_object(&self, doc_id: &str, hash: &str) -> VaultResult<bool> {
        let c = self.lock();
        if c.prepare_cached("SELECT 1 FROM doc_objects WHERE doc_id = ?1 AND hash = ?2").db()?.exists([doc_id, hash]).db()? {
            return Ok(true);
        }
        c.prepare_cached("SELECT 1 FROM doc_commits WHERE doc_id = ?1 AND commit_hash = ?2").db()?.exists([doc_id, hash]).db()
    }
}

/// Tree + tab + feature hashes referenced by one commit (not its parents).
fn commit_content_hashes_in(c: &Connection, commit: &str) -> VaultResult<Vec<ObjectHash>> {
    {
        let commit_obj = read_commit_obj(c, commit)?;
        let tree = objects::parse_tree(&obj_bytes(&c, &commit_obj.tree, ObjectKind::Tree)?)?;
        let mut out = vec![commit_obj.tree.clone()];
        let mut seen: HashSet<ObjectHash> = HashSet::new();
        seen.insert(commit_obj.tree.clone());
        for th in &tree.tabs {
            if !seen.insert(th.clone()) {
                continue;
            }
            out.push(th.clone());
            let tab = objects::parse_tab(&obj_bytes(&c, th, ObjectKind::Tab)?)?;
            for fh in tab.feature_hashes {
                if seen.insert(fh.clone()) {
                    out.push(fh);
                }
            }
        }
        Ok(out)
    }
}

impl Store {
    pub(crate) fn missing_closure(&self, commit: &str) -> VaultResult<Vec<ObjectHash>> {
        self.write(|c| missing_closure_in(c, commit))
    }

    // ---- states & commits -------------------------------------------------------------------

    pub(crate) fn write_state(&self, state: &DocumentState) -> VaultResult<ObjectHash> {
        self.write(|c| write_state_in(c, state))
    }

    pub(crate) fn read_tree(&self, tree: &str) -> VaultResult<DocumentState> {
        read_tree_in(&self.lock(), tree)
    }

    pub(crate) fn state_at(&self, commit: &str) -> VaultResult<DocumentState> {
        let c = self.lock();
        let commit_obj = read_commit_obj(&c, commit)?;
        read_tree_in(&c, &commit_obj.tree)
    }

    pub(crate) fn read_commit(&self, commit: &str) -> VaultResult<CommitInfo> {
        read_commit_info(&self.lock(), commit)
    }

    pub(crate) fn commit_by_seq(&self, seq: u64) -> VaultResult<Option<CommitInfo>> {
        let c = self.lock();
        let Ok(seq) = i64::try_from(seq) else { return Ok(None) };
        let hash: Option<String> = c
            .query_row("SELECT hash FROM commits WHERE seq = ?1", [seq], |r| r.get(0))
            .optional()
            .db()?;
        match hash {
            Some(h) if obj_has(&c, &h)? => Ok(Some(read_commit_info(&c, &h)?)),
            _ => Ok(None),
        }
    }

    pub(crate) fn commit_state(
        &self,
        doc_id: &str,
        branch: &str,
        expected_head: Option<&str>,
        state: &DocumentState,
        meta: CommitMeta,
        amend: bool,
    ) -> VaultResult<CommitInfo> {
        self.write(|c| {
            let head = head_in(c, doc_id, branch)?;
            if head.as_deref() != expected_head {
                return Err(VaultError::Conflict { expected: expected_head.map(str::to_string), actual: head });
            }
            for p in &meta.extra_parents {
                if node(c, p)?.is_none() {
                    return Err(VaultError::MissingObject(p.clone()));
                }
            }
            let tree = write_state_in(c, state)?;
            let now = now_ms();

            let mut parent_list: Vec<ObjectHash> = Vec::new();
            if let Some(h) = &head {
                let hc = read_commit_obj(c, h)?;
                // Extra parents not already merged into the head.
                let mut new_extra = false;
                for p in &meta.extra_parents {
                    if !is_ancestor_in(c, p, h)? {
                        new_extra = true;
                    }
                }
                if hc.tree == tree && !new_extra {
                    return read_commit_info(c, h);
                }
                let age = now - hc.timestamp_ms;
                let amend_ok = amend
                    && meta.extra_parents.is_empty()
                    && hc.kind != CommitKind::Merge
                    && hc.author_id == meta.author_id
                    && hc.message == meta.message
                    && (0..AMEND_WINDOW_MS).contains(&age);
                if amend_ok {
                    parent_list = hc.parents.clone();
                } else {
                    parent_list.push(h.clone());
                }
            }
            for p in &meta.extra_parents {
                if !parent_list.contains(p) {
                    parent_list.push(p.clone());
                }
            }

            let mut ts = now;
            let mut parents_complete = true;
            for p in &parent_list {
                match node(c, p)? {
                    Some(n) => {
                        ts = ts.max(n.ts);
                        parents_complete &= n.complete;
                    }
                    None => parents_complete = false,
                }
            }
            let commit = CommitObject {
                parents: parent_list,
                tree,
                author_id: meta.author_id,
                author_email: meta.author_email,
                timestamp_ms: ts,
                message: meta.message,
                kind: meta.kind,
                active_tab_id: meta.active_tab_id,
            };
            let hash = obj_put_value(c, ObjectKind::Commit, &commit)?;
            index_commit(c, &hash, &commit, parents_complete)?;
            set_branch_in(c, doc_id, branch, &hash)?;
            c.execute(
                "UPDATE documents SET modified_at = ?2, modified_by = ?3 WHERE doc_id = ?1",
                params![doc_id, now, commit.author_email],
            )
            .db()?;
            read_commit_info(c, &hash)
        })
    }

    pub(crate) fn log(&self, head: &str, before_seq: Option<u64>, limit: usize) -> VaultResult<Vec<CommitInfo>> {
        let c = self.lock();
        let mut out = Vec::new();
        if limit == 0 {
            return Ok(out);
        }
        let n = node(&c, head)?.ok_or_else(|| VaultError::MissingObject(head.to_string()))?;
        let mut heap = BinaryHeap::new();
        let mut seen: HashSet<ObjectHash> = HashSet::new();
        seen.insert(head.to_string());
        heap.push((n.ts, n.seq, head.to_string()));
        while let Some((_, seq, h)) = heap.pop() {
            if before_seq.is_none_or(|b| (seq as u64) < b) {
                out.push(read_commit_info(&c, &h)?);
                if out.len() >= limit {
                    break;
                }
            }
            for p in parents(&c, &h)? {
                if seen.insert(p.clone())
                    && let Some(pn) = node(&c, &p)?
                {
                    heap.push((pn.ts, pn.seq, p));
                }
            }
        }
        Ok(out)
    }

    /// Best common ancestor (git `merge-base` algorithm):
    /// 1. paint-down from both commits in (timestamp, seq) priority order, marking reachability
    ///    from `a` / `b`; a commit reached from both is a candidate and its ancestors are marked
    ///    stale; the walk stops once only stale commits remain queued (flags are re-propagated
    ///    when a commit is reached again with new flags, so clock skew cannot hide candidates);
    /// 2. candidates that are ancestors of other candidates are removed (exact check);
    /// 3. among the remaining (criss-cross merges) the newest by (timestamp, seq) wins.
    pub(crate) fn merge_base(&self, a: &str, b: &str) -> VaultResult<Option<ObjectHash>> {
        let c = self.lock();
        let na = node(&c, a)?.ok_or_else(|| VaultError::MissingObject(a.to_string()))?;
        let nb = node(&c, b)?.ok_or_else(|| VaultError::MissingObject(b.to_string()))?;
        if a == b {
            return Ok(Some(a.to_string()));
        }
        const P1: u8 = 1;
        const P2: u8 = 2;
        const STALE: u8 = 4;
        const RESULT: u8 = 8;
        let mut flags: HashMap<ObjectHash, u8> = HashMap::new();
        let mut info: HashMap<ObjectHash, (i64, i64)> = HashMap::new();
        let mut heap = BinaryHeap::new();
        flags.insert(a.to_string(), P1);
        flags.insert(b.to_string(), P2);
        info.insert(a.to_string(), (na.ts, na.seq));
        info.insert(b.to_string(), (nb.ts, nb.seq));
        heap.push((na.ts, na.seq, a.to_string()));
        heap.push((nb.ts, nb.seq, b.to_string()));
        let mut results: Vec<ObjectHash> = Vec::new();
        let is_stale = |flags: &HashMap<ObjectHash, u8>, h: &str| flags.get(h).is_some_and(|f| f & STALE != 0);
        while heap.iter().any(|(_, _, h)| !is_stale(&flags, h)) {
            let Some((_, _, h)) = heap.pop() else { break };
            let f = flags.get(&h).copied().unwrap_or(0);
            let mut prop = f & (P1 | P2 | STALE);
            if prop == (P1 | P2) {
                if f & RESULT == 0 {
                    flags.insert(h.clone(), f | RESULT);
                    results.push(h.clone());
                }
                prop |= STALE;
            }
            for p in parents(&c, &h)? {
                let pf = flags.get(&p).copied().unwrap_or(0);
                if pf & prop == prop {
                    continue;
                }
                flags.insert(p.clone(), pf | prop);
                let key = match info.get(&p) {
                    Some(k) => Some(*k),
                    None => node(&c, &p)?.map(|n| (n.ts, n.seq)),
                };
                if let Some((ts, seq)) = key {
                    info.insert(p.clone(), (ts, seq));
                    heap.push((ts, seq, p));
                }
            }
        }
        results.retain(|h| !is_stale(&flags, h));
        // Remove redundant candidates (ancestors of other candidates).
        let mut best: Vec<ObjectHash> = Vec::new();
        for (i, cand) in results.iter().enumerate() {
            let mut redundant = false;
            for (j, other) in results.iter().enumerate() {
                if i != j && is_ancestor_in(&c, cand, other)? {
                    redundant = true;
                    break;
                }
            }
            if !redundant {
                best.push(cand.clone());
            }
        }
        Ok(best.into_iter().max_by_key(|h| info.get(h).copied().unwrap_or((i64::MIN, i64::MIN))))
    }

    pub(crate) fn is_ancestor(&self, ancestor: &str, descendant: &str) -> VaultResult<bool> {
        is_ancestor_in(&self.lock(), ancestor, descendant)
    }

    pub(crate) fn commits_between(
        &self,
        heads: &[ObjectHash],
        have: &[ObjectHash],
        limit: usize,
    ) -> VaultResult<(Vec<WireObject>, bool)> {
        let c = self.lock();
        let have: HashSet<&str> = have.iter().map(String::as_str).collect();
        let mut seen: HashSet<ObjectHash> = HashSet::new();
        let mut heap = BinaryHeap::new();
        for h in heads {
            if have.contains(h.as_str()) || !seen.insert(h.clone()) {
                continue;
            }
            if let Some(n) = node(&c, h)? {
                heap.push((n.ts, n.seq, h.clone()));
            }
        }
        let mut out = Vec::new();
        while out.len() < limit {
            let Some((_, _, h)) = heap.pop() else { break };
            let Some((kind, bytes)) = obj_get(&c, &h)? else { continue };
            out.push(WireObject { hash: h.clone(), kind, bytes });
            for p in parents(&c, &h)? {
                if have.contains(p.as_str()) || !seen.insert(p.clone()) {
                    continue;
                }
                if let Some(pn) = node(&c, &p)? {
                    heap.push((pn.ts, pn.seq, p));
                }
            }
        }
        Ok((out, !heap.is_empty()))
    }

    // ---- refs -------------------------------------------------------------------------------

    pub(crate) fn refs(&self, doc_id: &str) -> VaultResult<RefsSnapshot> {
        refs_in(&self.lock(), doc_id)
    }

    pub(crate) fn branch_head(&self, doc_id: &str, branch: &str) -> VaultResult<Option<ObjectHash>> {
        head_in(&self.lock(), doc_id, branch)
    }

    pub(crate) fn new_doc_commits(
        &self,
        doc_id: &str,
        targets: &[ObjectHash],
        limit: usize,
    ) -> VaultResult<Vec<(ObjectHash, UserId)>> {
        new_doc_commits_in(&self.lock(), doc_id, targets, limit)
    }

    pub(crate) fn doc_has_commit(&self, doc_id: &str, commit: &str) -> VaultResult<bool> {
        self.lock()
            .prepare_cached("SELECT 1 FROM doc_commits WHERE doc_id = ?1 AND commit_hash = ?2")
            .db()?
            .exists([doc_id, commit])
            .db()
    }

    pub(crate) fn apply_ref_ops(
        &self,
        doc_id: &str,
        ops: &[RefOp],
        record_history: bool,
    ) -> VaultResult<Result<(), RefsSnapshot>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).db()?;
        for op in ops {
            let target = match op {
                RefOp::SetBranch { new, .. } => Some(new),
                RefOp::CreateVersion { version } => Some(&version.commit),
                RefOp::DeleteBranch { .. } => None,
            };
            if let Some(t) = target
                && let Some(first) = missing_closure_in(&tx, t)?.into_iter().next()
            {
                return Err(VaultError::MissingObject(first));
            }
        }
        let mut ok = true;
        for op in ops {
            match op {
                RefOp::SetBranch { name, expected, new } => {
                    if head_in(&tx, doc_id, name)? != *expected {
                        ok = false;
                        break;
                    }
                    set_branch_in(&tx, doc_id, name, new)?;
                }
                RefOp::DeleteBranch { name, expected } => {
                    if head_in(&tx, doc_id, name)?.as_ref() != Some(expected) {
                        ok = false;
                        break;
                    }
                    tx.execute(
                        "DELETE FROM refs WHERE doc_id = ?1 AND kind = 'branch' AND name = ?2",
                        [doc_id, name.as_str()],
                    )
                    .db()?;
                }
                RefOp::CreateVersion { version } => {
                    let existing: Option<String> = tx
                        .query_row(
                            "SELECT commit_hash FROM refs WHERE doc_id = ?1 AND kind = 'version' AND name = ?2",
                            [doc_id, version.name.as_str()],
                            |r| r.get(0),
                        )
                        .optional()
                        .db()?;
                    match existing {
                        Some(cm) if cm == version.commit => {}
                        Some(_) => {
                            ok = false;
                            break;
                        }
                        None => {
                            tx.execute(
                                "INSERT INTO refs (doc_id, kind, name, commit_hash, description, created_by, created_at, branch)
                                 VALUES (?1, 'version', ?2, ?3, ?4, ?5, ?6, ?7)",
                                params![
                                    doc_id,
                                    version.name,
                                    version.commit,
                                    version.description,
                                    version.created_by,
                                    version.created_at_ms,
                                    version.branch
                                ],
                            )
                            .db()?;
                        }
                    }
                }
            }
        }
        if ok && record_history {
            let targets: Vec<ObjectHash> = ops
                .iter()
                .filter_map(|op| match op {
                    RefOp::SetBranch { new, .. } => Some(new.clone()),
                    RefOp::CreateVersion { version } => Some(version.commit.clone()),
                    RefOp::DeleteBranch { .. } => None,
                })
                .collect();
            let mut ins = tx
                .prepare_cached("INSERT OR IGNORE INTO doc_commits (doc_id, commit_hash) VALUES (?1, ?2)")
                .db()?;
            let mut ins_obj = tx
                .prepare_cached("INSERT OR IGNORE INTO doc_objects (doc_id, hash) VALUES (?1, ?2)")
                .db()?;
            for (h, _) in new_doc_commits_in(&tx, doc_id, &targets, usize::MAX)? {
                ins.execute([doc_id, h.as_str()]).db()?;
                for o in commit_content_hashes_in(&tx, &h)? {
                    ins_obj.execute([doc_id, o.as_str()]).db()?;
                }
            }
        }
        if ok {
            tx.commit().db()?;
            Ok(Ok(()))
        } else {
            tx.rollback().db()?;
            Ok(Err(refs_in(&conn, doc_id)?))
        }
    }

    pub(crate) fn remote_refs(&self, doc_id: &str) -> VaultResult<Option<RefsSnapshot>> {
        let c = self.lock();
        let json: Option<String> = c
            .query_row("SELECT json FROM remote_refs WHERE doc_id = ?1", [doc_id], |r| r.get(0))
            .optional()
            .db()?;
        match json {
            Some(j) => Ok(Some(objects::from_json(j.as_bytes(), "remote refs")?)),
            None => Ok(None),
        }
    }

    pub(crate) fn set_remote_refs(&self, refs: &RefsSnapshot) -> VaultResult<()> {
        let json = String::from_utf8(objects::to_json(refs)?).map_err(|e| VaultError::Serde(e.to_string()))?;
        let c = self.lock();
        c.execute(
            "INSERT INTO remote_refs (doc_id, json) VALUES (?1, ?2)
             ON CONFLICT(doc_id) DO UPDATE SET json = excluded.json",
            [refs.doc_id.as_str(), json.as_str()],
        )
        .db()?;
        Ok(())
    }

    // ---- documents --------------------------------------------------------------------------

    fn insert_doc(c: &Connection, rec: &DocRecord, upsert: bool) -> VaultResult<()> {
        let (ok, oid, oname) = owner_cols(&rec.owner);
        let sql = format!(
            "INSERT INTO documents (doc_id, name, description, owner_kind, owner_id, owner_name, remote_id,
                created_at, modified_at, modified_by, is_public, is_library, trashed, default_branch,
                available_offline)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15) {}",
            if upsert {
                "ON CONFLICT(doc_id) DO UPDATE SET name = excluded.name, description = excluded.description,
                   owner_kind = excluded.owner_kind, owner_id = excluded.owner_id, owner_name = excluded.owner_name,
                   remote_id = excluded.remote_id, created_at = excluded.created_at,
                   modified_at = excluded.modified_at, modified_by = excluded.modified_by,
                   is_public = excluded.is_public, is_library = excluded.is_library, trashed = excluded.trashed,
                   default_branch = excluded.default_branch, available_offline = excluded.available_offline"
            } else {
                ""
            }
        );
        c.execute(
            &sql,
            params![
                rec.doc_id,
                rec.name,
                rec.description,
                ok,
                oid,
                oname,
                rec.remote_id,
                rec.created_at_ms,
                rec.modified_at_ms,
                rec.modified_by,
                rec.is_public,
                rec.is_library,
                rec.trashed,
                rec.default_branch,
                rec.available_offline
            ],
        )
        .db()?;
        Ok(())
    }

    pub(crate) fn create_document(&self, rec: &DocRecord) -> VaultResult<()> {
        self.write(|c| {
            if get_doc_in(c, &rec.doc_id)?.is_some() {
                return Err(VaultError::AlreadyExists(format!("document {}", rec.doc_id)));
            }
            Self::insert_doc(c, rec, false)?;
            if rec.is_public {
                let by = match &rec.owner {
                    DocOwner::User { user_id, .. } => user_id.as_str(),
                    DocOwner::Team { .. } => "",
                };
                upsert_share_in(c, &rec.doc_id, &Principal::Public, PUBLIC_DEFAULT_PERMISSIONS, by)?;
            }
            Ok(())
        })
    }

    pub(crate) fn cached_permissions(&self, doc_id: &str, remote_id: &str, account: &str) -> VaultResult<Option<Permissions>> {
        self.lock()
            .query_row(
                "SELECT permissions FROM doc_permissions WHERE doc_id = ?1 AND remote_id = ?2 AND account = ?3",
                [doc_id, remote_id, account],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .db()
            .map(|p| p.map(|p| Permissions(p as u32)))
    }

    pub(crate) fn set_cached_permissions(
        &self,
        doc_id: &str,
        remote_id: &str,
        account: &str,
        perms: Option<Permissions>,
    ) -> VaultResult<()> {
        self.write(|c| {
            match perms {
                Some(p) => {
                    if get_doc_in(c, doc_id)?.is_none() {
                        return Err(VaultError::NotFound(format!("document {doc_id}")));
                    }
                    c.execute(
                        "INSERT INTO doc_permissions (doc_id, remote_id, account, permissions) VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(doc_id, remote_id, account) DO UPDATE SET permissions = excluded.permissions",
                        params![doc_id, remote_id, account, p.0 as i64],
                    )
                    .db()?;
                }
                None => {
                    c.execute(
                        "DELETE FROM doc_permissions WHERE doc_id = ?1 AND remote_id = ?2 AND account = ?3",
                        [doc_id, remote_id, account],
                    )
                    .db()?;
                }
            }
            Ok(())
        })
    }

    pub(crate) fn upsert_document(&self, rec: &DocRecord) -> VaultResult<()> {
        self.write(|c| Self::insert_doc(c, rec, true))
    }

    pub(crate) fn get_document(&self, doc_id: &str) -> VaultResult<Option<DocRecord>> {
        get_doc_in(&self.lock(), doc_id)
    }

    pub(crate) fn update_document(&self, doc_id: &str, patch: &DocumentPatch, modified_by: &str) -> VaultResult<DocRecord> {
        self.write(|c| {
            if get_doc_in(c, doc_id)?.is_none() {
                return Err(VaultError::NotFound(format!("document {doc_id}")));
            }
            if let Some(n) = &patch.name {
                c.execute("UPDATE documents SET name = ?2 WHERE doc_id = ?1", params![doc_id, n]).db()?;
            }
            if let Some(d) = &patch.description {
                c.execute("UPDATE documents SET description = ?2 WHERE doc_id = ?1", params![doc_id, d]).db()?;
            }
            if let Some(l) = patch.is_library {
                c.execute("UPDATE documents SET is_library = ?2 WHERE doc_id = ?1", params![doc_id, l]).db()?;
            }
            if let Some(t) = patch.trashed {
                c.execute("UPDATE documents SET trashed = ?2 WHERE doc_id = ?1", params![doc_id, t]).db()?;
            }
            if let Some(b) = &patch.default_branch {
                c.execute("UPDATE documents SET default_branch = ?2 WHERE doc_id = ?1", params![doc_id, b]).db()?;
            }
            if let Some(o) = &patch.owner {
                let (k, id, name) = owner_cols(o);
                c.execute(
                    "UPDATE documents SET owner_kind = ?2, owner_id = ?3, owner_name = ?4 WHERE doc_id = ?1",
                    params![doc_id, k, id, name],
                )
                .db()?;
            }
            if let Some(p) = patch.is_public {
                let has_public = doc_shares(c, doc_id)?.iter().any(|s| s.kind == "public");
                if p && !has_public {
                    upsert_share_in(c, doc_id, &Principal::Public, PUBLIC_DEFAULT_PERMISSIONS, modified_by)?;
                } else if !p {
                    upsert_share_in(c, doc_id, &Principal::Public, Permissions::NONE, modified_by)?;
                }
            }
            c.execute(
                "UPDATE documents SET modified_at = ?2, modified_by = ?3 WHERE doc_id = ?1",
                params![doc_id, now_ms(), modified_by],
            )
            .db()?;
            get_doc_in(c, doc_id)?.ok_or_else(|| VaultError::NotFound(format!("document {doc_id}")))
        })
    }

    pub(crate) fn touch_document(&self, doc_id: &str, modified_by: &str) -> VaultResult<()> {
        let c = self.lock();
        c.execute(
            "UPDATE documents SET modified_at = ?2, modified_by = ?3 WHERE doc_id = ?1",
            params![doc_id, now_ms(), modified_by],
        )
        .db()?;
        Ok(())
    }

    pub(crate) fn list_documents(&self) -> VaultResult<Vec<DocRecord>> {
        let c = self.lock();
        let mut st = c
            .prepare_cached(&format!("{DOC_SELECT} ORDER BY d.modified_at DESC, d.doc_id"))
            .db()?;
        st.query_map([], doc_from_row).db()?.collect::<Result<Vec<_>, _>>().db()
    }

    pub(crate) fn delete_document(&self, doc_id: &str) -> VaultResult<()> {
        self.write(|c| {
            c.execute("DELETE FROM refs WHERE doc_id = ?1", [doc_id]).db()?;
            c.execute("DELETE FROM remote_refs WHERE doc_id = ?1", [doc_id]).db()?;
            c.execute("DELETE FROM shares WHERE doc_id = ?1", [doc_id]).db()?;
            c.execute("DELETE FROM recents WHERE doc_id = ?1", [doc_id]).db()?;
            c.execute("DELETE FROM doc_permissions WHERE doc_id = ?1", [doc_id]).db()?;
            c.execute("DELETE FROM doc_commits WHERE doc_id = ?1", [doc_id]).db()?;
            c.execute("DELETE FROM doc_objects WHERE doc_id = ?1", [doc_id]).db()?;
            c.execute("DELETE FROM documents WHERE doc_id = ?1", [doc_id]).db()?;
            Ok(())
        })
    }

    pub(crate) fn gc(&self) -> VaultResult<usize> {
        self.gc_with_grace(GC_GRACE_MS)
    }

    /// Mark from every branch, version and remote-tracking ref; sweep unreachable objects older
    /// than `grace_ms` and the index rows of commits whose object is gone.
    pub(crate) fn gc_with_grace(&self, grace_ms: i64) -> VaultResult<usize> {
        self.write(|c| {
            let mut roots: Vec<ObjectHash> = {
                let mut st = c.prepare("SELECT commit_hash FROM refs").db()?;
                st.query_map([], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()?
            };
            let remote_jsons: Vec<String> = {
                let mut st = c.prepare("SELECT json FROM remote_refs").db()?;
                st.query_map([], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()?
            };
            for j in remote_jsons {
                match serde_json::from_str::<RefsSnapshot>(&j) {
                    Ok(r) => {
                        roots.extend(r.branches.into_iter().map(|(_, h)| h));
                        roots.extend(r.versions.into_iter().map(|v| v.commit));
                    }
                    Err(e) => {
                        // Refuse to collect if we cannot tell what is reachable.
                        return Err(VaultError::Serde(format!("unreadable remote refs, gc aborted: {e}")));
                    }
                }
            }
            let mut marked: HashSet<ObjectHash> = HashSet::new();
            let mut stack = roots;
            while let Some(h) = stack.pop() {
                if !marked.insert(h.clone()) {
                    continue;
                }
                let Some((ObjectKind::Commit, bytes)) = obj_get(c, &h)? else { continue };
                let commit = objects::parse_commit(&bytes)?;
                stack.extend(commit.parents.iter().cloned());
                if !marked.insert(commit.tree.clone()) {
                    continue;
                }
                let Some((_, tb)) = obj_get(c, &commit.tree)? else { continue };
                let tree = objects::parse_tree(&tb)?;
                for th in tree.tabs {
                    if !marked.insert(th.clone()) {
                        continue;
                    }
                    if let Some((_, tab_bytes)) = obj_get(c, &th)? {
                        let tab = objects::parse_tab(&tab_bytes)?;
                        marked.extend(tab.feature_hashes);
                    }
                }
            }
            let cutoff = now_ms() - grace_ms.max(0);
            let candidates: Vec<String> = {
                let mut st = c.prepare("SELECT hash FROM objects WHERE created_at <= ?1").db()?;
                st.query_map([cutoff], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()?
            };
            let mut removed = 0usize;
            {
                let mut del = c.prepare("DELETE FROM objects WHERE hash = ?1").db()?;
                for h in candidates.iter().filter(|h| !marked.contains(*h)) {
                    removed += del.execute([h]).db()?;
                }
            }
            c.execute_batch(
                "DELETE FROM commit_parents WHERE child NOT IN (SELECT hash FROM objects);
                 DELETE FROM commits WHERE hash NOT IN (SELECT hash FROM objects);
                 DELETE FROM doc_commits WHERE commit_hash NOT IN (SELECT hash FROM objects);
                 DELETE FROM doc_objects WHERE hash NOT IN (SELECT hash FROM objects);",
            )
            .db()?;
            Ok(removed)
        })
    }

    pub(crate) fn touch_recent(&self, user_id: &str, doc_id: &str) -> VaultResult<()> {
        self.write(|c| {
            if get_doc_in(c, doc_id)?.is_none() {
                return Err(VaultError::NotFound(format!("document {doc_id}")));
            }
            c.execute(
                "INSERT INTO recents (user_id, doc_id, accessed_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(user_id, doc_id) DO UPDATE SET accessed_at = excluded.accessed_at",
                params![user_id, doc_id, now_ms()],
            )
            .db()?;
            c.execute(
                "DELETE FROM recents WHERE user_id = ?1 AND doc_id NOT IN (
                    SELECT doc_id FROM recents WHERE user_id = ?1 ORDER BY accessed_at DESC LIMIT ?2)",
                params![user_id, MAX_RECENTS_PER_USER],
            )
            .db()?;
            Ok(())
        })
    }

    // ---- users & sessions -------------------------------------------------------------------

    /// `temporary`: the password was chosen by an admin and must be changed at first sign-in.
    /// `first_admin`: the account is a server admin, refused (`AlreadyExists`, checked inside the
    /// write transaction) when the hub already has one. Otherwise accounts are never admins.
    pub(crate) fn create_user(
        &self,
        email: &str,
        display_name: &str,
        password: &str,
        temporary: bool,
        first_admin: bool,
    ) -> VaultResult<UserInfo> {
        let email = auth::normalize_email(email);
        auth::validate_email(&email)?;
        auth::validate_password(password)?;
        let display_name = display_name.trim();
        let display_name = if display_name.is_empty() {
            email.split('@').next().unwrap_or_default().to_string()
        } else {
            if let Some(problem) = inventia_protocol::cloud::display_name_problem(display_name) {
                return Err(VaultError::Invalid(problem));
            }
            display_name.to_string()
        };
        // Slow hashing outside the database lock.
        let phc = auth::hash_password(password)?;
        let user_id = new_id()?;
        self.write(|c| {
            let exists: bool = c.query_row("SELECT 1 FROM users WHERE email = ?1", [&email], |_| Ok(true))
                .optional()
                .db()?
                .unwrap_or(false);
            if exists {
                return Err(VaultError::AlreadyExists(format!("account {email}")));
            }
            if first_admin {
                let admins: i64 =
                    c.query_row("SELECT COUNT(*) FROM users WHERE is_server_admin = 1", [], |r| r.get(0)).db()?;
                if admins > 0 {
                    return Err(VaultError::AlreadyExists("a server admin already exists".into()));
                }
            }
            let is_admin = first_admin;
            c.execute(
                "INSERT INTO users (user_id, email, display_name, password_hash, is_server_admin, must_change_password, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![user_id, email, display_name, phc, is_admin, temporary, now_ms()],
            )
            .db()?;
            Ok(UserInfo {
                user_id: user_id.clone(),
                email: email.clone(),
                display_name: display_name.clone(),
                is_server_admin: is_admin,
                must_change_password: temporary,
                avatar_png: None,
            })
        })
    }

    /// Checks `current`, applies the shared password rule to `new`, stores it, clears
    /// `must_change_password` and deletes every session of the account except `keep_token`'s.
    /// `Ok(None)`: `current` is wrong (or the account is gone).
    pub(crate) fn change_password(
        &self,
        user_id: &str,
        current: &str,
        new: &str,
        keep_token: Option<&str>,
    ) -> VaultResult<Option<UserInfo>> {
        auth::validate_password(new)?;
        let phc: Option<String> = self
            .lock()
            .query_row("SELECT password_hash FROM users WHERE user_id = ?1", [user_id], |r| r.get(0))
            .optional()
            .db()?;
        let Some(phc) = phc else {
            auth::dummy_verify(current)?;
            return Ok(None);
        };
        if !auth::verify_password_hash(current, &phc) {
            return Ok(None);
        }
        let new_phc = auth::hash_password(new)?;
        let keep = keep_token.map(auth::token_hash).unwrap_or_default();
        self.write(|c| {
            let n = c
                .execute(
                    "UPDATE users SET password_hash = ?2, must_change_password = 0 WHERE user_id = ?1",
                    params![user_id, new_phc],
                )
                .db()?;
            if n == 0 {
                return Ok(None);
            }
            c.execute("DELETE FROM sessions WHERE user_id = ?1 AND token_hash <> ?2", params![user_id, keep]).db()?;
            get_user_in(c, user_id)
        })
    }

    /// Self-service profile change. `display_name` must pass `display_name_problem`;
    /// `avatar_png`: `Some(Some(png))` sets (a PNG of at most `MAX_STORED_AVATAR_BYTES`; callers
    /// re-encode uploads first), `Some(None)` removes, `None` keeps.
    pub(crate) fn update_profile(
        &self,
        user_id: &str,
        display_name: Option<&str>,
        avatar_png: Option<Option<&[u8]>>,
    ) -> VaultResult<UserInfo> {
        let display_name = match display_name {
            Some(n) => {
                if let Some(problem) = inventia_protocol::cloud::display_name_problem(n) {
                    return Err(VaultError::Invalid(problem));
                }
                Some(n.trim().to_string())
            }
            None => None,
        };
        if let Some(Some(png)) = avatar_png
            && (png.len() > MAX_STORED_AVATAR_BYTES || !png.starts_with(PNG_SIGNATURE))
        {
            return Err(VaultError::Invalid("profile picture must be a PNG of at most 256 KiB".into()));
        }
        self.write(|c| {
            if get_user_in(c, user_id)?.is_none() {
                return Err(VaultError::NotFound(format!("user {user_id}")));
            }
            if let Some(n) = &display_name {
                c.execute("UPDATE users SET display_name = ?2 WHERE user_id = ?1", params![user_id, n]).db()?;
            }
            if let Some(avatar) = avatar_png {
                c.execute("UPDATE users SET avatar_png = ?2 WHERE user_id = ?1", params![user_id, avatar]).db()?;
            }
            get_user_in(c, user_id)?.ok_or_else(|| VaultError::NotFound(format!("user {user_id}")))
        })
    }

    /// Grants or revokes the server-admin flag. Revoking it from the last server admin is refused.
    pub(crate) fn set_server_admin(&self, user_id: &str, admin: bool) -> VaultResult<UserInfo> {
        self.write(|c| {
            let user = get_user_in(c, user_id)?.ok_or_else(|| VaultError::NotFound(format!("user {user_id}")))?;
            if !admin && user.is_server_admin {
                let admins: i64 =
                    c.query_row("SELECT COUNT(*) FROM users WHERE is_server_admin = 1", [], |r| r.get(0)).db()?;
                if admins <= 1 {
                    return Err(VaultError::Invalid("a hub needs at least one server admin".into()));
                }
            }
            c.execute("UPDATE users SET is_server_admin = ?2 WHERE user_id = ?1", params![user_id, admin]).db()?;
            get_user_in(c, user_id)?.ok_or_else(|| VaultError::NotFound(format!("user {user_id}")))
        })
    }

    /// Disables (no sign-in, all sessions deleted) or re-enables an account. The last enabled
    /// server admin cannot be disabled.
    pub(crate) fn set_user_disabled(&self, user_id: &str, disabled: bool) -> VaultResult<UserInfo> {
        self.write(|c| {
            let user = get_user_in(c, user_id)?.ok_or_else(|| VaultError::NotFound(format!("user {user_id}")))?;
            if disabled && user.is_server_admin {
                let admins: i64 = c
                    .query_row("SELECT COUNT(*) FROM users WHERE is_server_admin = 1 AND disabled = 0", [], |r| r.get(0))
                    .db()?;
                if admins <= 1 {
                    return Err(VaultError::Invalid("the last server admin cannot be disabled".into()));
                }
            }
            c.execute("UPDATE users SET disabled = ?2 WHERE user_id = ?1", params![user_id, disabled]).db()?;
            if disabled {
                c.execute("DELETE FROM sessions WHERE user_id = ?1", [user_id]).db()?;
            }
            Ok(user)
        })
    }

    /// Deletes every session of `user_id` except `keep_token`'s. Returns how many were deleted.
    pub(crate) fn revoke_sessions(&self, user_id: &str, keep_token: Option<&str>) -> VaultResult<usize> {
        let keep = keep_token.map(auth::token_hash).unwrap_or_default();
        let n = self
            .lock()
            .execute("DELETE FROM sessions WHERE user_id = ?1 AND token_hash <> ?2", params![user_id, keep])
            .db()?;
        Ok(n)
    }

    /// Removes an account: its documents move to `fallback_owner`, its direct shares and recents
    /// go, sessions and team memberships cascade. The last server admin cannot be deleted.
    pub(crate) fn delete_user(&self, user_id: &str, fallback_owner: &str) -> VaultResult<()> {
        if user_id == fallback_owner {
            return Err(VaultError::Invalid("an account cannot inherit its own documents".into()));
        }
        self.write(|c| {
            let user = get_user_in(c, user_id)?.ok_or_else(|| VaultError::NotFound(format!("user {user_id}")))?;
            let heir = get_user_in(c, fallback_owner)?
                .ok_or_else(|| VaultError::NotFound(format!("user {fallback_owner}")))?;
            if user.is_server_admin {
                let admins: i64 =
                    c.query_row("SELECT COUNT(*) FROM users WHERE is_server_admin = 1", [], |r| r.get(0)).db()?;
                if admins <= 1 {
                    return Err(VaultError::Invalid("the last server admin cannot be deleted".into()));
                }
            }
            c.execute(
                "UPDATE documents SET owner_id = ?2, owner_name = ?3 WHERE owner_kind = 'user' AND owner_id = ?1",
                params![user_id, heir.user_id, heir.email],
            )
            .db()?;
            c.execute("DELETE FROM shares WHERE principal_kind = 'user' AND principal_id = ?1", [user_id]).db()?;
            c.execute("DELETE FROM recents WHERE user_id = ?1", [user_id]).db()?;
            c.execute("DELETE FROM users WHERE user_id = ?1", [user_id]).db()?;
            Ok(())
        })
    }

    /// Admin reset: sets a temporary password (shared rule), flags it for change at the next
    /// sign-in and deletes every session of the account.
    pub(crate) fn reset_password(&self, user_id: &str, temporary_password: &str) -> VaultResult<UserInfo> {
        auth::validate_password(temporary_password)?;
        let phc = auth::hash_password(temporary_password)?;
        self.write(|c| {
            let n = c
                .execute(
                    "UPDATE users SET password_hash = ?2, must_change_password = 1 WHERE user_id = ?1",
                    params![user_id, phc],
                )
                .db()?;
            if n == 0 {
                return Err(VaultError::NotFound(format!("user {user_id}")));
            }
            c.execute("DELETE FROM sessions WHERE user_id = ?1", [user_id]).db()?;
            get_user_in(c, user_id)?.ok_or_else(|| VaultError::NotFound(format!("user {user_id}")))
        })
    }

    pub(crate) fn verify_password(&self, email: &str, password: &str) -> VaultResult<Option<UserInfo>> {
        let email = auth::normalize_email(email);
        let row: Option<(UserInfo, String)> = {
            let c = self.lock();
            c.query_row(
                &format!("SELECT {USER_COLS}, password_hash FROM users WHERE email = ?1 AND disabled = 0"),
                [&email],
                |r| Ok((user_from_row(r)?, r.get(6)?)),
            )
            .optional()
            .db()?
        };
        match row {
            Some((user, phc)) => Ok(auth::verify_password_hash(password, &phc).then_some(user)),
            None => {
                auth::dummy_verify(password)?;
                Ok(None)
            }
        }
    }

    pub(crate) fn create_session(&self, user_id: &str, ttl_days: u32) -> VaultResult<String> {
        let token = auth::new_token()?;
        let th = auth::token_hash(&token);
        self.write(|c| {
            if get_user_in(c, user_id)?.is_none() {
                return Err(VaultError::NotFound(format!("user {user_id}")));
            }
            let now = now_ms();
            c.execute("DELETE FROM sessions WHERE expires_at <= ?1", [now]).db()?;
            let expires = now.saturating_add(i64::from(ttl_days).saturating_mul(86_400_000));
            c.execute(
                "INSERT INTO sessions (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
                params![th, user_id, now, expires],
            )
            .db()?;
            Ok(())
        })?;
        Ok(token)
    }

    pub(crate) fn session_user(&self, token: &str) -> VaultResult<Option<UserInfo>> {
        let th = auth::token_hash(token);
        let c = self.lock();
        let row: Option<(UserInfo, i64)> = c
            .query_row(
                "SELECT u.user_id, u.email, u.display_name, u.is_server_admin, u.must_change_password, u.avatar_png,
                        s.expires_at
                 FROM sessions s JOIN users u ON u.user_id = s.user_id
                 WHERE s.token_hash = ?1 AND u.disabled = 0",
                [&th],
                |r| Ok((user_from_row(r)?, r.get(6)?)),
            )
            .optional()
            .db()?;
        match row {
            Some((u, exp)) if exp > now_ms() => Ok(Some(u)),
            Some(_) => {
                c.execute("DELETE FROM sessions WHERE token_hash = ?1", [&th]).db()?;
                Ok(None)
            }
            None => Ok(None),
        }
    }

    pub(crate) fn delete_session(&self, token: &str) -> VaultResult<()> {
        let th = auth::token_hash(token);
        self.lock().execute("DELETE FROM sessions WHERE token_hash = ?1", [&th]).db()?;
        Ok(())
    }

    pub(crate) fn get_user(&self, user_id: &str) -> VaultResult<Option<UserInfo>> {
        get_user_in(&self.lock(), user_id)
    }

    pub(crate) fn find_user_by_email(&self, email: &str) -> VaultResult<Option<UserInfo>> {
        let email = auth::normalize_email(email);
        self.lock()
            .query_row(&format!("{USER_SELECT} WHERE email = ?1"), [&email], user_from_row)
            .optional()
            .db()
    }

    /// Case-insensitive prefix match on email or display name. Empty query returns nothing.
    pub(crate) fn search_users(&self, query: &str, limit: usize) -> VaultResult<Vec<UserInfo>> {
        let q = query.trim().to_lowercase();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let escaped: String = q
            .chars()
            .flat_map(|ch| match ch {
                '%' | '_' | '\\' => vec!['\\', ch],
                other => vec![other],
            })
            .collect();
        let pattern = format!("{escaped}%");
        let c = self.lock();
        let mut st = c
            .prepare_cached(&format!(
                "{USER_SELECT} WHERE email LIKE ?1 ESCAPE '\\' OR lower(display_name) LIKE ?1 ESCAPE '\\'
                 ORDER BY email LIMIT ?2"
            ))
            .db()?;
        st.query_map(params![pattern, limit.min(MAX_USER_SEARCH) as i64], user_from_row)
            .db()?
            .collect::<Result<Vec<_>, _>>()
            .db()
    }

    /// Every account with its admin-only fields (never the password hash), by email.
    pub(crate) fn list_accounts(&self) -> VaultResult<Vec<crate::AccountSummary>> {
        let c = self.lock();
        let mut st = c
            .prepare_cached(&format!(
                "SELECT {USER_COLS}, disabled, created_at,
                        (SELECT COUNT(*) FROM sessions s WHERE s.user_id = users.user_id AND s.expires_at > ?1)
                 FROM users ORDER BY email"
            ))
            .db()?;
        st.query_map([now_ms()], |r| {
            Ok(crate::AccountSummary {
                user: user_from_row(r)?,
                disabled: r.get(6)?,
                created_at_ms: r.get(7)?,
                live_sessions: r.get::<_, i64>(8)?.max(0) as u64,
            })
        })
        .db()?
        .collect::<Result<Vec<_>, _>>()
        .db()
    }

    pub(crate) fn server_admin_count(&self) -> VaultResult<u64> {
        let n: i64 =
            self.lock().query_row("SELECT COUNT(*) FROM users WHERE is_server_admin = 1", [], |r| r.get(0)).db()?;
        Ok(n.max(0) as u64)
    }

    pub(crate) fn user_count(&self) -> VaultResult<u64> {
        let n: i64 = self.lock().query_row("SELECT COUNT(*) FROM users", [], |r| r.get(0)).db()?;
        Ok(n.max(0) as u64)
    }

    // ---- teams ------------------------------------------------------------------------------

    pub(crate) fn create_team(&self, creator: &str, name: &str, description: &str) -> VaultResult<TeamInfo> {
        let name = name.trim();
        if name.is_empty() {
            return Err(VaultError::Invalid("team name must not be empty".into()));
        }
        let team_id = new_id()?;
        self.write(|c| {
            if get_user_in(c, creator)?.is_none() {
                return Err(VaultError::NotFound(format!("user {creator}")));
            }
            c.execute(
                "INSERT INTO teams (team_id, name, description, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![team_id, name, description, now_ms()],
            )
            .db()?;
            c.execute(
                "INSERT INTO team_members (team_id, user_id, role) VALUES (?1, ?2, 'admin')",
                [&team_id, creator],
            )
            .db()?;
            get_team_in(c, &team_id, creator)?.ok_or_else(|| VaultError::NotFound(format!("team {team_id}")))
        })
    }

    pub(crate) fn update_team(&self, team_id: &str, name: &str, description: &str) -> VaultResult<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(VaultError::Invalid("team name must not be empty".into()));
        }
        let n = self
            .lock()
            .execute(
                "UPDATE teams SET name = ?2, description = ?3 WHERE team_id = ?1",
                params![team_id, name, description],
            )
            .db()?;
        if n == 0 {
            return Err(VaultError::NotFound(format!("team {team_id}")));
        }
        Ok(())
    }

    pub(crate) fn delete_team(&self, team_id: &str, fallback_owner: &str) -> VaultResult<()> {
        self.write(|c| {
            let exists = c
                .query_row("SELECT 1 FROM teams WHERE team_id = ?1", [team_id], |_| Ok(()))
                .optional()
                .db()?
                .is_some();
            if !exists {
                return Err(VaultError::NotFound(format!("team {team_id}")));
            }
            let owner = get_user_in(c, fallback_owner)?
                .ok_or_else(|| VaultError::NotFound(format!("user {fallback_owner}")))?;
            c.execute(
                "UPDATE documents SET owner_kind = 'user', owner_id = ?2, owner_name = ?3
                 WHERE owner_kind = 'team' AND owner_id = ?1",
                params![team_id, owner.user_id, owner.email],
            )
            .db()?;
            c.execute("DELETE FROM shares WHERE principal_kind = 'team' AND principal_id = ?1", [team_id])
                .db()?;
            c.execute("DELETE FROM teams WHERE team_id = ?1", [team_id]).db()?;
            Ok(())
        })
    }

    /// Adds or changes a member. Demoting the last Admin is refused (`Invalid`).
    pub(crate) fn set_team_member(&self, team_id: &str, user_id: &str, role: TeamRole) -> VaultResult<()> {
        self.write(|c| {
            let exists = c
                .query_row("SELECT 1 FROM teams WHERE team_id = ?1", [team_id], |_| Ok(()))
                .optional()
                .db()?
                .is_some();
            if !exists {
                return Err(VaultError::NotFound(format!("team {team_id}")));
            }
            if get_user_in(c, user_id)?.is_none() {
                return Err(VaultError::NotFound(format!("user {user_id}")));
            }
            let current = team_role_in(c, team_id, user_id)?;
            if current == Some(TeamRole::Admin) && role != TeamRole::Admin && admin_count(c, team_id)? <= 1 {
                return Err(VaultError::Invalid("a team must keep at least one Admin".into()));
            }
            c.execute(
                "INSERT INTO team_members (team_id, user_id, role) VALUES (?1, ?2, ?3)
                 ON CONFLICT(team_id, user_id) DO UPDATE SET role = excluded.role",
                [team_id, user_id, role_to_str(role)],
            )
            .db()?;
            Ok(())
        })
    }

    pub(crate) fn remove_team_member(&self, team_id: &str, user_id: &str) -> VaultResult<()> {
        self.write(|c| {
            let Some(role) = team_role_in(c, team_id, user_id)? else {
                return Err(VaultError::NotFound(format!("user {user_id} is not a member of team {team_id}")));
            };
            if role == TeamRole::Admin && admin_count(c, team_id)? <= 1 {
                return Err(VaultError::Invalid("cannot remove the last Admin of a team".into()));
            }
            c.execute("DELETE FROM team_members WHERE team_id = ?1 AND user_id = ?2", [team_id, user_id])
                .db()?;
            Ok(())
        })
    }

    pub(crate) fn team_role(&self, team_id: &str, user_id: &str) -> VaultResult<Option<TeamRole>> {
        team_role_in(&self.lock(), team_id, user_id)
    }

    pub(crate) fn get_team(&self, team_id: &str, viewer: &str) -> VaultResult<Option<TeamInfo>> {
        get_team_in(&self.lock(), team_id, viewer)
    }

    pub(crate) fn teams_for_user(&self, user_id: &str) -> VaultResult<Vec<TeamInfo>> {
        let c = self.lock();
        let is_admin = get_user_in(&c, user_id)?.is_some_and(|u| u.is_server_admin);
        let ids: Vec<String> = if is_admin {
            let mut st = c.prepare_cached("SELECT team_id FROM teams ORDER BY name, team_id").db()?;
            st.query_map([], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()?
        } else {
            let mut st = c
                .prepare_cached(
                    "SELECT t.team_id FROM teams t JOIN team_members m ON m.team_id = t.team_id
                     WHERE m.user_id = ?1 ORDER BY t.name, t.team_id",
                )
                .db()?;
            st.query_map([user_id], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()?
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(t) = get_team_in(&c, &id, user_id)? {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// Every team with its members (`my_role` = `None`), by name.
    pub(crate) fn list_teams(&self) -> VaultResult<Vec<TeamInfo>> {
        let c = self.lock();
        let ids: Vec<String> = {
            let mut st = c.prepare_cached("SELECT team_id FROM teams ORDER BY name, team_id").db()?;
            st.query_map([], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()?
        };
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(t) = get_team_in(&c, &id, "")? {
                out.push(t);
            }
        }
        Ok(out)
    }

    // ---- hub notices (admin tools of another process -> running hub) -----------------------

    /// Appends a notice and prunes notices older than `HUB_NOTICE_TTL_MS`. Returns its id.
    pub(crate) fn push_hub_notice(&self, body: &str) -> VaultResult<i64> {
        self.write(|c| {
            let now = now_ms();
            c.execute("DELETE FROM hub_notices WHERE created_at < ?1", [now - HUB_NOTICE_TTL_MS]).db()?;
            c.execute("INSERT INTO hub_notices (created_at, body) VALUES (?1, ?2)", params![now, body]).db()?;
            Ok(c.last_insert_rowid())
        })
    }

    /// Notices with an id above `after`, oldest first (at most `limit`).
    pub(crate) fn hub_notices_after(&self, after: i64, limit: usize) -> VaultResult<Vec<(i64, String)>> {
        let c = self.lock();
        let mut st = c.prepare_cached("SELECT id, body FROM hub_notices WHERE id > ?1 ORDER BY id LIMIT ?2").db()?;
        st.query_map(params![after, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))
            .db()?
            .collect::<Result<Vec<_>, _>>()
            .db()
    }

    /// Id of the newest notice (0 when there is none).
    pub(crate) fn last_hub_notice_id(&self) -> VaultResult<i64> {
        self.lock().query_row("SELECT COALESCE(MAX(id), 0) FROM hub_notices", [], |r| r.get(0)).db()
    }

    pub(crate) fn team_document_ids(&self, team_id: &str) -> VaultResult<Vec<DocId>> {
        let c = self.lock();
        let mut st = c
            .prepare_cached(
                "SELECT doc_id FROM documents WHERE owner_kind = 'team' AND owner_id = ?1
                 UNION SELECT doc_id FROM shares WHERE principal_kind = 'team' AND principal_id = ?1
                 ORDER BY 1",
            )
            .db()?;
        st.query_map([team_id], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()
    }

    pub(crate) fn team_ids_for_user(&self, user_id: &str) -> VaultResult<Vec<TeamId>> {
        let c = self.lock();
        let mut st = c
            .prepare_cached("SELECT team_id FROM team_members WHERE user_id = ?1 ORDER BY team_id")
            .db()?;
        st.query_map([user_id], |r| r.get(0)).db()?.collect::<Result<Vec<_>, _>>().db()
    }

    // ---- sharing & permissions --------------------------------------------------------------

    pub(crate) fn set_share(&self, doc_id: &str, principal: &Principal, perms: Permissions, granted_by: &str) -> VaultResult<()> {
        self.write(|c| {
            if get_doc_in(c, doc_id)?.is_none() {
                return Err(VaultError::NotFound(format!("document {doc_id}")));
            }
            upsert_share_in(c, doc_id, principal, perms, granted_by)
        })
    }

    pub(crate) fn shares(&self, doc_id: &str) -> VaultResult<Vec<ShareEntry>> {
        let c = self.lock();
        let mut st = c
            .prepare_cached(
                "SELECT s.principal_kind, s.principal_id,
                        COALESCE(CASE s.principal_kind WHEN 'user' THEN u.email WHEN 'team' THEN t.name END, s.principal_name),
                        s.permissions, s.granted_by, s.granted_at
                 FROM shares s
                 LEFT JOIN users u ON s.principal_kind = 'user' AND u.user_id = s.principal_id
                 LEFT JOIN teams t ON s.principal_kind = 'team' AND t.team_id = s.principal_id
                 WHERE s.doc_id = ?1
                 ORDER BY CASE s.principal_kind WHEN 'public' THEN 0 WHEN 'team' THEN 1 ELSE 2 END, 3",
            )
            .db()?;
        st.query_map([doc_id], |r| {
            let kind: String = r.get(0)?;
            let id: String = r.get(1)?;
            let name: String = r.get(2)?;
            let principal = match kind.as_str() {
                "user" => Principal::User { user_id: id, email: name },
                "team" => Principal::Team { team_id: id, name },
                _ => Principal::Public,
            };
            Ok(ShareEntry {
                principal,
                permissions: Permissions(r.get::<_, i64>(3)? as u32),
                granted_by: r.get(4)?,
                granted_at_ms: r.get(5)?,
            })
        })
        .db()?
        .collect::<Result<Vec<_>, _>>()
        .db()
    }

    pub(crate) fn effective_permissions(&self, doc_id: &str, user: Option<&str>) -> VaultResult<Permissions> {
        let Some(user) = user else { return Ok(Permissions::NONE) };
        let c = self.lock();
        let Some(rec) = get_doc_in(&c, doc_id)? else { return Ok(Permissions::NONE) };
        let ctx = perm_ctx(&c, user)?;
        let shares = doc_shares(&c, doc_id)?;
        Ok(compute_perms(&rec, &ctx, &shares))
    }

    pub(crate) fn anonymous_permissions(&self, doc_id: &str) -> VaultResult<Permissions> {
        let c = self.lock();
        let Some(rec) = get_doc_in(&c, doc_id)? else { return Ok(Permissions::NONE) };
        if rec.trashed {
            return Ok(Permissions::NONE);
        }
        let public = doc_shares(&c, doc_id)?
            .iter()
            .filter(|s| s.kind == "public")
            .fold(Permissions::NONE, |acc, s| acc | s.perms);
        let p = public.intersection(ANONYMOUS_PERMISSION_CAP);
        Ok(if p.can_view() { p } else { Permissions::NONE })
    }

    /// Scopes: Recent (newest access first), Mine, SharedWithMe (direct or team share, not
    /// owned by me), Team(id) (owned by or shared to the team), Public, Libraries (LINK
    /// required), Trash (MANAGE required), All. Every scope requires VIEW; all but Trash exclude
    /// trashed documents. `filter.remote_id` is ignored (a hub only holds its own documents).
    /// Non-recent scopes are ordered by modification time, newest first.
    pub(crate) fn list_documents_for(&self, user_id: &str, filter: &DocFilter) -> VaultResult<Vec<(DocRecord, Permissions)>> {
        let c = self.lock();
        let ctx = perm_ctx(&c, user_id)?;
        let docs: Vec<DocRecord> = {
            let mut st = c
                .prepare_cached(&format!("{DOC_SELECT} ORDER BY d.modified_at DESC, d.doc_id"))
                .db()?;
            st.query_map([], doc_from_row).db()?.collect::<Result<Vec<_>, _>>().db()?
        };
        let mut shares: HashMap<String, Vec<ShareRow>> = HashMap::new();
        {
            let mut st = c
                .prepare_cached(
                    "SELECT doc_id, principal_kind, principal_id, permissions FROM shares
                     WHERE principal_kind IN ('public', 'team') OR (principal_kind = 'user' AND principal_id = ?1)",
                )
                .db()?;
            let rows = st
                .query_map([user_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        ShareRow { kind: r.get(1)?, id: r.get(2)?, perms: Permissions(r.get::<_, i64>(3)? as u32) },
                    ))
                })
                .db()?;
            for row in rows {
                let (doc, s) = row.db()?;
                shares.entry(doc).or_default().push(s);
            }
        }
        let recents: HashMap<String, i64> = if filter.scope == DocScope::Recent {
            let mut st = c
                .prepare_cached("SELECT doc_id, accessed_at FROM recents WHERE user_id = ?1")
                .db()?;
            st.query_map([user_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .db()?
                .collect::<Result<HashMap<_, _>, _>>()
                .db()?
        } else {
            HashMap::new()
        };
        let search = filter.search.trim().to_lowercase();
        let empty: Vec<ShareRow> = Vec::new();
        let mut out = Vec::new();
        for rec in docs {
            let doc_shares = shares.get(&rec.doc_id).unwrap_or(&empty);
            let perms = compute_perms(&rec, &ctx, doc_shares);
            if !perms.can_view() {
                continue;
            }
            if filter.scope == DocScope::Trash {
                if !rec.trashed || !perms.contains(Permissions::MANAGE) {
                    continue;
                }
            } else if rec.trashed {
                continue;
            }
            let owned_by_me = matches!(&rec.owner, DocOwner::User { user_id: o, .. } if o == user_id);
            let keep = match &filter.scope {
                DocScope::Recent => recents.contains_key(&rec.doc_id),
                DocScope::Mine => owned_by_me,
                DocScope::SharedWithMe => {
                    !owned_by_me
                        && doc_shares.iter().any(|s| {
                            (s.kind == "user" && s.id == user_id)
                                || (s.kind == "team" && ctx.team_roles.contains_key(&s.id))
                        })
                }
                DocScope::Team(team) => {
                    matches!(&rec.owner, DocOwner::Team { team_id, .. } if team_id == team)
                        || doc_shares.iter().any(|s| s.kind == "team" && s.id == *team)
                }
                DocScope::Public => rec.is_public,
                DocScope::Libraries => rec.is_library && perms.contains(Permissions::LINK),
                DocScope::Trash | DocScope::All => true,
            };
            if !keep {
                continue;
            }
            if !search.is_empty() {
                let owner_name = match &rec.owner {
                    DocOwner::User { email, .. } => email,
                    DocOwner::Team { name, .. } => name,
                };
                let hit = rec.name.to_lowercase().contains(&search)
                    || rec.description.to_lowercase().contains(&search)
                    || owner_name.to_lowercase().contains(&search);
                if !hit {
                    continue;
                }
            }
            out.push((rec, perms));
        }
        if filter.scope == DocScope::Recent {
            out.sort_by_key(|(r, _)| Reverse(recents.get(&r.doc_id).copied().unwrap_or(0)));
        }
        Ok(out)
    }
}

/// Order commit indices so that parents present in the same batch come first (iterative DFS).
fn topo_order(commits: &[(&str, CommitObject)]) -> Vec<usize> {
    let index: HashMap<&str, usize> = commits.iter().enumerate().map(|(i, (h, _))| (*h, i)).collect();
    let mut state = vec![0u8; commits.len()]; // 0 new, 1 in progress, 2 done
    let mut out = Vec::with_capacity(commits.len());
    // Oldest first as a tie-breaker so independent chains get chronological seqs.
    let mut roots: Vec<usize> = (0..commits.len()).collect();
    roots.sort_by_key(|&i| (commits[i].1.timestamp_ms, i));
    for root in roots {
        if state[root] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(root, 0)];
        state[root] = 1;
        while let Some(top) = stack.last_mut() {
            let i = top.0;
            let ps = &commits[i].1.parents;
            if top.1 < ps.len() {
                let p = &ps[top.1];
                top.1 += 1;
                if let Some(&pi) = index.get(p.as_str())
                    && state[pi] == 0
                {
                    state[pi] = 1;
                    stack.push((pi, 0));
                }
            } else {
                state[i] = 2;
                out.push(i);
                stack.pop();
            }
        }
    }
    out
}
