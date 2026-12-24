//! SQLite schema.
//!
//! The schema version is stored in `PRAGMA user_version`. There are NO migrations (pre-release
//! policy, see AGENTS.md section 0): a database written by any other schema version is refused
//! with an error naming the file; it is never modified or deleted. Bump [`SCHEMA_VERSION`]
//! whenever the schema or the persisted object format changes.
use rusqlite::Connection;

use crate::store::db_err;
use crate::{VaultError, VaultResult};

/// The complete schema of [`SCHEMA_VERSION`].
const SCHEMA: &str = r#"
    CREATE TABLE kv (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );

    -- Content-addressed objects. kind: 0 Feature, 1 Tab, 2 Tree, 3 Commit.
    CREATE TABLE objects (
        hash       TEXT PRIMARY KEY,
        kind       INTEGER NOT NULL,
        bytes      BLOB NOT NULL,
        created_at INTEGER NOT NULL
    );

    -- Commit index: vault-local sequence numbers + fast DAG walks.
    -- complete = 1 once the commit's content and all its ancestors are known to be present.
    CREATE TABLE commits (
        seq          INTEGER PRIMARY KEY AUTOINCREMENT,
        hash         TEXT NOT NULL UNIQUE,
        tree         TEXT NOT NULL,
        timestamp_ms INTEGER NOT NULL,
        complete     INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE commit_parents (
        child  TEXT NOT NULL,
        idx    INTEGER NOT NULL,
        parent TEXT NOT NULL,
        PRIMARY KEY (child, idx)
    ) WITHOUT ROWID;

    -- Branches (kind = 'branch') and immutable named versions (kind = 'version').
    CREATE TABLE refs (
        doc_id      TEXT NOT NULL,
        kind        TEXT NOT NULL,
        name        TEXT NOT NULL,
        commit_hash TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        created_by  TEXT NOT NULL DEFAULT '',
        created_at  INTEGER NOT NULL DEFAULT 0,
        branch      TEXT NOT NULL DEFAULT '',
        PRIMARY KEY (doc_id, kind, name)
    ) WITHOUT ROWID;

    -- Node only: last known refs of the hub (RefsSnapshot JSON).
    CREATE TABLE remote_refs (
        doc_id TEXT PRIMARY KEY,
        json   TEXT NOT NULL
    );

    CREATE TABLE users (
        user_id         TEXT PRIMARY KEY,
        email           TEXT NOT NULL UNIQUE,
        display_name    TEXT NOT NULL,
        password_hash   TEXT NOT NULL,
        is_server_admin INTEGER NOT NULL DEFAULT 0,
        -- 1 = temporary password set by an admin; must be changed at first sign-in.
        must_change_password INTEGER NOT NULL DEFAULT 0,
        -- Profile picture: square PNG re-encoded by the hub (NULL = initials).
        avatar_png      BLOB,
        -- 1 = disabled by an admin: no sign-in, every session refused.
        disabled        INTEGER NOT NULL DEFAULT 0,
        created_at      INTEGER NOT NULL
    );

    CREATE TABLE sessions (
        token_hash TEXT PRIMARY KEY,
        user_id    TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
        created_at INTEGER NOT NULL,
        expires_at INTEGER NOT NULL
    );
    CREATE INDEX sessions_user ON sessions(user_id);

    CREATE TABLE teams (
        team_id     TEXT PRIMARY KEY,
        name        TEXT NOT NULL,
        description TEXT NOT NULL DEFAULT '',
        created_at  INTEGER NOT NULL
    );
    CREATE TABLE team_members (
        team_id TEXT NOT NULL REFERENCES teams(team_id) ON DELETE CASCADE,
        user_id TEXT NOT NULL REFERENCES users(user_id) ON DELETE CASCADE,
        role    TEXT NOT NULL,
        PRIMARY KEY (team_id, user_id)
    ) WITHOUT ROWID;
    CREATE INDEX team_members_user ON team_members(user_id);

    -- owner_kind: 'user' | 'team'. owner_name caches the email / team name.
    CREATE TABLE documents (
        doc_id             TEXT PRIMARY KEY,
        name               TEXT NOT NULL,
        description        TEXT NOT NULL DEFAULT '',
        owner_kind         TEXT NOT NULL,
        owner_id           TEXT NOT NULL,
        owner_name         TEXT NOT NULL DEFAULT '',
        remote_id          TEXT NOT NULL,
        created_at         INTEGER NOT NULL,
        modified_at        INTEGER NOT NULL,
        modified_by        TEXT NOT NULL DEFAULT '',
        is_public          INTEGER NOT NULL DEFAULT 0,
        is_library         INTEGER NOT NULL DEFAULT 0,
        trashed            INTEGER NOT NULL DEFAULT 0,
        default_branch     TEXT NOT NULL DEFAULT 'main',
        available_offline  INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX documents_owner ON documents(owner_kind, owner_id);

    -- principal_kind: 'user' | 'team' | 'public' (principal_id '' for public).
    CREATE TABLE shares (
        doc_id         TEXT NOT NULL REFERENCES documents(doc_id) ON DELETE CASCADE,
        principal_kind TEXT NOT NULL,
        principal_id   TEXT NOT NULL,
        principal_name TEXT NOT NULL DEFAULT '',
        permissions    INTEGER NOT NULL,
        granted_by     TEXT NOT NULL DEFAULT '',
        granted_at     INTEGER NOT NULL,
        PRIMARY KEY (doc_id, principal_kind, principal_id)
    ) WITHOUT ROWID;
    CREATE INDEX shares_principal ON shares(principal_kind, principal_id);

    -- Hub only: every commit that belongs to a document's history (reachable from a ref it ever
    -- had). Invariant: a recorded commit's ancestors are recorded too.
    CREATE TABLE doc_commits (
        doc_id      TEXT NOT NULL,
        commit_hash TEXT NOT NULL,
        PRIMARY KEY (doc_id, commit_hash)
    ) WITHOUT ROWID;

    -- Hub only: tree / tab / feature hashes of the commits in doc_commits (same transaction), so
    -- FetchObjects serves only objects of the named document's history.
    CREATE TABLE doc_objects (
        doc_id TEXT NOT NULL,
        hash   TEXT NOT NULL,
        PRIMARY KEY (doc_id, hash)
    ) WITHOUT ROWID;

    -- Node only: permissions the hub reported for one account (account '' = signed out).
    CREATE TABLE doc_permissions (
        doc_id      TEXT NOT NULL REFERENCES documents(doc_id) ON DELETE CASCADE,
        remote_id   TEXT NOT NULL,
        account     TEXT NOT NULL,
        permissions INTEGER NOT NULL,
        PRIMARY KEY (doc_id, remote_id, account)
    ) WITHOUT ROWID;

    -- Hub only: changes made by the admin tools of another process (`inventia-server admin`)
    -- that the running hub must push to live connections. body = JSON; the hub polls
    -- rows above the last id it saw. Rows older than an hour are pruned.
    CREATE TABLE hub_notices (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        created_at INTEGER NOT NULL,
        body       TEXT NOT NULL
    );

    CREATE TABLE recents (
        user_id     TEXT NOT NULL,
        doc_id      TEXT NOT NULL REFERENCES documents(doc_id) ON DELETE CASCADE,
        accessed_at INTEGER NOT NULL,
        PRIMARY KEY (user_id, doc_id)
    ) WITHOUT ROWID;
    "#;

/// The only schema version this build reads or writes.
pub(crate) const SCHEMA_VERSION: i64 = 16;

/// `kv` entry with the Inventia version that created the database.
pub(crate) const APP_VERSION_KEY: &str = "created_by_version";

/// Apply connection pragmas (WAL, synchronous=NORMAL, foreign keys, busy timeout).
pub(crate) fn configure(conn: &Connection, in_memory: bool) -> VaultResult<()> {
    conn.busy_timeout(std::time::Duration::from_secs(10)).map_err(db_err)?;
    if !in_memory {
        // journal_mode returns a row; use query_row.
        let mode: String = conn
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .map_err(db_err)?;
        if !mode.eq_ignore_ascii_case("wal") {
            log::warn!("vault: WAL journal mode unavailable (got {mode})");
        }
    }
    conn.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;")
        .map_err(db_err)?;
    Ok(())
}

/// Create the schema in an empty database, accept a database of exactly [`SCHEMA_VERSION`],
/// refuse anything else (`what` names the file in the error).
pub(crate) fn init_schema(conn: &mut Connection, what: &str) -> VaultResult<()> {
    let current: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(db_err)?;
    if current == SCHEMA_VERSION {
        return Ok(());
    }
    let tables: i64 = conn
        .query_row("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'", [], |r| r.get(0))
        .map_err(db_err)?;
    if current != 0 || tables != 0 {
        return Err(VaultError::Invalid(format!(
            "{what} uses vault schema version {current}, Inventia {} only supports version {SCHEMA_VERSION}. Old vaults are not migrated: move the file away (it is left untouched) and start again.",
            inventia_protocol::APP_VERSION_LABEL
        )));
    }
    let tx = conn.transaction().map_err(db_err)?;
    tx.execute_batch(SCHEMA).map_err(db_err)?;
    // For people (and bug reports): the Inventia version that created the file.
    tx.execute("INSERT INTO kv (key, value) VALUES (?1, ?2)", (APP_VERSION_KEY, inventia_protocol::APP_VERSION)).map_err(db_err)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION).map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(())
}
