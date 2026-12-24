# `inventia-vault`

Durable content-addressed document store shared by the local node and the hub (`apps/server`): one SQLite file (WAL for file vaults) holding a blake3 Merkle DAG (`Commit -> Tree -> Tab -> Feature`), refs, document metadata, accounts/sessions, teams, ACLs and recents; plus a 3-way item-level merge engine and the salted `IdAllocator`. `lib.rs` is a CONTRACT surface used by `inventia-server`: change signatures only together with all callers.

## Public API (by file)
- **`lib.rs`** - `Vault` (cheap to share in an `Arc`, internally a `Mutex<Connection>`):
  - open / kv: `open`, `open_in_memory`, `kv_get`, `kv_set`.
  - objects: `put_object`, `put_wire_objects`, `get_object`, `has_object`, `missing_objects`, `export_objects`, `commit_content_hashes`, `missing_closure`.
  - states & history: `write_state`, `read_tree`, `state_at`, `read_commit`, `commit_by_seq`, `commit_state`, `log`, `merge_base`, `is_ancestor`, `commits_between`.
  - refs: `refs`, `branch_head`, `apply_ref_ops`, `remote_refs`, `set_remote_refs` (node-only remote-tracking refs); hub-only document history: `apply_ref_ops_recording`, `new_doc_commits`, `doc_has_commit`, `doc_has_object`.
  - documents: `create_document`, `upsert_document`, `get_document`, `update_document`, `touch_document`, `list_documents`, `delete_document`, `gc`, `touch_recent`; node-only per-account permission cache: `cached_permissions`, `set_cached_permissions`.
  - users/sessions: `create_user`, `create_user_with_temporary_password`, `create_first_admin`, `server_admin_count`, `verify_password`, `create_session`, `session_user`, `delete_session`, `get_user`, `find_user_by_email`, `search_users`, `user_count`, `list_accounts` (admin tools: every account as `AccountSummary { user, disabled, created_at_ms, live_sessions }`, never the hash); account management (hub handlers and the `inventia-server admin` tools): `change_password`, `reset_password`, `update_profile`, `revoke_sessions`, `set_user_disabled`, `set_server_admin`, `delete_user`.
  - teams: `create_team`, `update_team`, `delete_team`, `set_team_member`, `remove_team_member`, `team_role`, `get_team`, `teams_for_user`, `team_ids_for_user`, `team_document_ids` (documents owned by or shared with a team; the hub re-announces them on member changes), `list_teams` (admin tools: every team, `my_role` = `None`).
  - hub notices: `push_hub_notice` (prunes rows older than 1 h), `hub_notices_after`, `last_hub_notice_id`: the `inventia-server admin` tools queue JSON notices in `hub_notices` that the running hub polls and pushes to live connections.
  - ACL: `set_share`, `shares`, `effective_permissions`, `anonymous_permissions`, `list_documents_for`.
  - Free functions `now_ms`, `hash_bytes` (blake3 hex), `random_id` (128-bit, 32 hex). Types `DocRecord`, `AccountSummary`, `CommitMeta`, `CommitInfo`, `VaultResult<T>`, `VaultError` (`Db`, `Serde`, `MissingObject`, `HashMismatch`, `NotFound`, `AlreadyExists`, `Invalid`, `Forbidden`, `Conflict`). Re-exports `IdAllocator`, `MergeResult`, `diff_states`, `merge_states`, `preview_merge`.
- **`auth.rs`** (pub) - `MIN_PASSWORD_LEN`, `MAX_PASSWORD_BYTES` (re-exported from `inventia_protocol::cloud`), `random_bytes`, `hash_password`, `verify_password_hash`, `dummy_verify`, `new_token`, `token_hash`, `normalize_email`, `validate_email`, `validate_password`.
- **`ids.rs`** (pub) - `IdAllocator` (`new_random`, `with_salt`, `salt`, `next_id`, `observe`), `derived_part_id`.
- **`merge.rs`** (pub) - `MergeResult` (`state`, `resolved_conflicts`, `applied`), `diff_states`, `preview_merge`, `merge_states`; logic in private `merge_impl.rs`.
- Private: `store.rs` (all SQL, `Store`), `schema.rs` (`SCHEMA`, `SCHEMA_VERSION`, `configure`, `init_schema`), `objects.rs` (JSON encodings).

## Object model & hashing (`objects.rs`, `schema.rs`)
- Object kinds stored as `objects.kind`: 0 Feature, 1 Tab, 2 Tree, 3 Commit. Hash = blake3 hex of the exact stored bytes.
- Feature = JSON `FeatureNode`; Tab = `TabObject { meta: SavedStudioTab with features emptied, feature_hashes }`; Tree = `TreeObject { tabs, active_tab_id, custom_scripts }`; Commit = JSON `CommitObject`. Only changed features/tabs yield new objects.
- `write_state` / `commit_state` call `DocumentState::canonicalize()` before encoding, and `serde_json` has `float_roundtrip` (`Cargo.toml`), so equal states give equal hashes.
- Tables: `kv`, `objects`, `commits` (vault-local `seq`, `complete` flag) + `commit_parents` (DAG walks never parse commit JSON), `refs` (`kind` = `branch` or immutable `version`), `remote_refs`, `doc_commits` + `doc_objects` + `hub_notices` (hub), documents, `doc_permissions` (node), users, sessions, teams, shares, recents.

## Auth / teams / ACL
- Passwords: `validate_password` applies `inventia_protocol::cloud::password_problem` (the ONE rule shared with the hub and the client: at least `MIN_PASSWORD_LEN` = 8 characters, at most `MAX_PASSWORD_BYTES` = 1024 bytes; error text "password must be at least 8 characters"). Never add a second length constant elsewhere. Hashed as argon2id PHC with a 16-byte random salt and `Argon2::default()` (`#[cfg(test)]` uses `m=256,t=1,p=1`). Unknown emails run `dummy_verify` (a full Argon2 verify against a cached real hash; it returns `Err` if that hash cannot be made, so the request fails closed and never takes a fast path) so timing does not leak; emails are trimmed + lowercased.
- Sessions: `new_token` = 32 random bytes hex (64 chars); only `token_hash` (blake3) is stored. `create_user` (self-registration) never makes a server admin; `create_first_admin` makes a hub's first one (temporary password; `AlreadyExists` when an admin exists, checked inside the insert transaction, so concurrent calls make exactly one) and `set_server_admin` any later one (both only from the `inventia-server admin` tools on the hub machine). `session_user` returns `None` for unknown, expired (row deleted) or disabled-account sessions; the hub calls it on every signed-in request, so any session change made here (even from another process on the same file) reaches live connections.
- Accounts (`users`: `must_change_password`, `avatar_png`, `disabled`): `create_user_with_temporary_password` / `reset_password` set `must_change_password` (reset also deletes all sessions); `change_password(user, current, new, keep_token)` returns `Ok(None)` for a wrong current password, clears the flag and deletes every other session; `update_profile` applies `display_name_problem` and stores only a PNG of at most 256 KiB (`MAX_STORED_AVATAR_BYTES`; the hub re-encodes uploads); `set_user_disabled(true)` deletes all sessions and makes `verify_password` fail; `delete_user(user, heir)` moves owned documents to `heir`, deletes direct shares and recents (sessions and team memberships cascade). The last server admin cannot be demoted, disabled or deleted (`VaultError::Invalid`).
- `Permissions` bits come from `inventia-protocol` (`crates/protocol/src/cloud.rs`): `VIEW`=1, `COMMENT`=2, `COPY`=4, `EXPORT`=8, `LINK`=16, `EDIT`=32, `SHARE`=64, `MANAGE`=128, `ALL`=`0xFF`; presets via `ShareRole::base_permissions`.
- `effective_permissions` = server admin -> `ALL`; user owner -> `ALL`; else (a `user_id` with no `users` row, e.g. a deleted account, gets `NONE`) union of team-ownership role (`role_permissions` in `store.rs`: `Admin` `ALL`, `Member` Editor preset, `Guest` `VIEW`; on an `is_library` document a `Member` gets `ShareRole::ViewerImport` = `VIEW|COPY|LINK|EXPORT`), direct user shares, shares to the user's teams, and the `Public` share. `None` user -> `NONE`.
- `anonymous_permissions`: `Public` share intersected with `ANONYMOUS_PERMISSION_CAP` (`VIEW|COPY|LINK|EXPORT`); `NONE` unless that includes `VIEW`, and for missing or trashed documents.
- Default public share: making a document public via `DocumentPatch` (or `create_document` with `is_public`) writes `inventia_protocol::cloud::PUBLIC_DEFAULT_PERMISSIONS` (`VIEW|COMMENT|COPY|EXPORT|LINK`, the one constant the hub uses too) unless a `Public` entry exists (its `granted_by` is the `modified_by` email, not a user id); `set_share(.., Permissions::NONE, ..)` removes an entry and the `Public` entry drives `is_public`.
- Teams: creator becomes `Admin`; demoting or removing the last `Admin` is refused (`VaultError::Invalid`); `delete_team` hands team documents to `fallback_owner`.

## Merge (`merge.rs`, `merge_impl.rs`)
Per `MergeItemKey` (base B, target T, source S): T==B -> S; S==B -> T; T==S -> T; otherwise a conflict, resolved by `resolutions` or the conflict's default side (`MergeSide::Source`). Feature order is a 3-way merge of id sequences (`FeatureOrder` conflict on clashing reorders). `base = None` treats base as empty. Keys: `Tab`, `TabMeta`, `Feature`, `FeatureOrder`, `Variable`, `Instance`, `Mate`, `MateReference`, `Folder`, `PartAppearance`, `CustomScript`.

## Node permission cache & hub document history
- `DocRecord` has no permissions field. A node stores what the hub reported per account in `doc_permissions (doc_id, remote_id, account)` (`account` = hub user id, `""` = signed out): `cached_permissions` returns `None` for an account never asked. Rows need the document row and go with `delete_document`.
- Hub `doc_commits (doc_id, commit_hash)`: every commit a ref of the document ever reached; `doc_objects (doc_id, hash)`: the tree / tab / feature hashes of those commits (same transaction), so `doc_has_object` answers "is this object part of the document" for `FetchObjects`; `gc` drops rows of deleted objects. Invariant: a recorded commit's ancestors are recorded. `apply_ref_ops_recording` records the closure of the new targets in the same transaction (the hub's `UpdateRefs`); `new_doc_commits(doc, targets, limit)` lists commits not yet recorded, with author ids (`MissingObject` for a commit not stored, `Invalid` above `limit`). `gc` drops rows of collected commits. The node's `apply_ref_ops` never touches the table.

## Invariants & rules
- `#![forbid(unsafe_code)]`. Schema lock: `SCHEMA_VERSION = 16` in `PRAGMA user_version`; NO migrations. `Vault::open` runs `init_schema` before `configure` (WAL): an empty file gets the schema, any other version is refused with `VaultError::Invalid` naming the file, never modified. Bump the version whenever the schema or object encoding changes. A new database also records the Inventia version that created it (`kv` key `created_by_version`).
- Every multi-step write is one `IMMEDIATE` transaction; argon2 runs outside the lock. `put_wire_objects` verifies every hash before writing (all-or-nothing). `apply_ref_ops` is an atomic CAS over all ops (`Ok(Err(current))` on a failed expectation) and requires each target commit's closure (`VaultError::MissingObject`).
- `commit_state` is CAS on the branch head (`VaultError::Conflict`); an unchanged state returns the head without a new commit. Amend (`AMEND_WINDOW_MS` = 3_000 ms) only when `amend`, no `extra_parents`, head is not `CommitKind::Merge`, same author and message, and `0 <= age < 3000`; callers must only amend unpushed commits.
- DAG walks (`log`, `merge_base`, `missing_closure`, `gc`, `topo_order`) are iterative; `is_ancestor` is a recursive CTE.
- `IdAllocator`: `(salt << 32) | counter`, salt masked to 21 bits and non-zero (ids < 2^53); never cast feature ids to `u32`. `derived_part_id` sets bit `0x8000_0000`.

## Gotchas
- `gc` keeps objects reachable from refs, remote refs and versions, and anything younger than `GC_GRACE_MS` (1 h). Re-putting or reporting an object present refreshes its `created_at`, so the grace counts from last use.
- `effective_permissions` / `list_documents_for` give `NONE` to an id with no `users` row (`PermCtx.exists`), so a stale id never gets Public bits. `VaultError::Forbidden` is never constructed here (callers enforce ACLs).
- `commit_state` / `refs` do not require a `documents` row; `delete_document` removes row, refs, shares, recents, cached permissions, `doc_commits` and `doc_objects` but leaves objects for `gc`.
- `list_documents_for` ignores `filter.remote_id`; trash scope only lists trashed docs the user can `MANAGE`. `search_users` (prefix) caps at 100 rows; the hub offers it to server admins only, others get `find_user_by_email`; recents keep 200 per user.
- Merge granularity: all per-part appearance fields (visible, color, material, transparent, name) share one `PartAppearance` key; tab kind, `drawing`, `simulation`, `datum_display` and `hidden_connectors` merge as one `TabMeta` item. `merge_list` (variables, instances, mates, connectors, folders) resolves order clashes to `MergeSide::Target` silently.
- `merge_impl::json` maps a serialization error to empty bytes (`unwrap_or_default`).

## Tests
In-crate under `src/tests/` (`store_tests.rs`, `merge_tests.rs`, `material_tests.rs`, `simulation_tests.rs`, helpers in `mod.rs`), plus unit tests in `auth.rs` and `ids.rs`, `tests/password_rule.rs` (shared password rule through `Vault::create_user`) and `tests/permission_and_timing.rs` (unknown user id gets `NONE`).
```powershell
cargo test -p inventia-vault
```

## Dependencies and dependents
Depends on `inventia-math`, `inventia-protocol` (all cloud DTOs incl. `Permissions`, `DocumentState`), `rusqlite` (bundled), `blake3`, `argon2`, `getrandom`, `hex`, `serde_json`, `thiserror`, `log`. Used by `inventia-server` (`apps/server`).
