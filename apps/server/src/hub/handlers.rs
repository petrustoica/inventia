//! Request handlers of the hub (auth, teams, documents, objects/refs, subscriptions).
//! Every handler returns a reply body or a [`HubErr`]; nothing here may panic on client input.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use inventia_protocol::cloud::{
    AvatarChange, CLOUD_PROTOCOL_VERSION, DocFilter, DocId, DocOwner, DocSyncState, DocumentInfo, DocumentPatch,
    ObjectHash, ObjectKind, Permissions, PresenceInfo, Principal, ProfilePatch, RefOp, SyncErrorCode, SyncEvent,
    SyncReplyBody, SyncRequest, SyncRequestBody, TeamRole, UserId, UserInfo, WireObject,
};
use inventia_vault::{DocRecord, VaultError, auth, now_ms};
use log::{info, warn};

use super::throttle::{ThrottleKey, auth_keys};
use super::{Conn, Hub, avatar, event, lock};

/// Max commits one `UpdateRefs` may add to a document's history.
const MAX_NEW_COMMITS: usize = 1_000_000;
/// Max total payload of one `PutObjects`.
pub(crate) const MAX_PUT_BYTES: usize = 64 * 1024 * 1024;
/// Max total payload returned by one `FetchObjects` (the rest is omitted with `more = true`).
const MAX_FETCH_BYTES: usize = 256 * 1024 * 1024;
const MAX_FETCH_HASHES: usize = 100_000;
/// Max `heads` of one `FetchCommits`.
const MAX_FETCH_HEADS: usize = 256;
const MAX_HAVE: usize = 10_000;
const MAX_FETCH_COMMITS: u32 = 10_000;
const DEFAULT_FETCH_COMMITS: u32 = 1_000;
pub(crate) const MAX_SUBSCRIPTIONS: usize = 10_000;
pub(crate) const MAX_NAME_LEN: usize = 256;
pub(crate) const MAX_TEXT_LEN: usize = 16 * 1024;

pub(crate) struct HubErr {
    code: SyncErrorCode,
    message: String,
}

impl HubErr {
    fn new(code: SyncErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }
    fn forbidden(message: impl Into<String>) -> Self {
        Self::new(SyncErrorCode::Forbidden, message)
    }
    fn not_found(message: impl Into<String>) -> Self {
        Self::new(SyncErrorCode::NotFound, message)
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(SyncErrorCode::InvalidObject, message)
    }
}

impl From<VaultError> for HubErr {
    fn from(e: VaultError) -> Self {
        let code = match &e {
            VaultError::Db(_) | VaultError::Serde(_) => {
                warn!("Hub: vault error: {e}");
                SyncErrorCode::Internal
            }
            VaultError::MissingObject(_) => SyncErrorCode::MissingObjects,
            VaultError::HashMismatch { .. } => SyncErrorCode::InvalidObject,
            VaultError::NotFound(_) => SyncErrorCode::NotFound,
            VaultError::AlreadyExists(_) => SyncErrorCode::AlreadyExists,
            VaultError::Invalid(_) | VaultError::Forbidden(_) => SyncErrorCode::Forbidden,
            VaultError::Conflict { .. } => SyncErrorCode::Forbidden,
        };
        Self { code, message: e.to_string() }
    }
}

type HResult = Result<SyncReplyBody, HubErr>;
/// A document and the permissions some users had on it before a change.
pub(crate) type DocAccess = (DocId, HashMap<UserId, Permissions>);

/// Entry point for one decoded `SyncRequest` (Hello already validated by the reader loop).
pub(crate) fn handle_request(hub: &Hub, conn: &mut Conn, req: SyncRequest) {
    let req_id = req.req_id;
    let fire_and_forget = matches!(req.body, SyncRequestBody::Presence { .. }) && req_id == 0;
    let result = dispatch(hub, conn, req.body);
    let body = match result {
        Ok(b) => b,
        Err(e) => SyncReplyBody::Error { code: e.code, message: e.message },
    };
    if !fire_and_forget {
        conn.reply(req_id, body);
    }
}

fn dispatch(hub: &Hub, conn: &mut Conn, body: SyncRequestBody) -> HResult {
    use SyncRequestBody as R;
    match body {
        R::Hello { .. } => Ok(SyncReplyBody::Welcome {
            protocol_version: CLOUD_PROTOCOL_VERSION,
            hub_id: hub.hub_id.clone(),
            hub_name: hub.config.hub_name.clone(),
            registration_open: hub.config.registration_open,
        }),
        R::Ping => {
            // A Ping keeps the socket open, never a session: a signed-in connection re-checks it.
            if conn.user.is_some() {
                let _ = revalidate_session(hub, conn);
            }
            Ok(SyncReplyBody::Pong)
        }
        R::Register { email, display_name, password } => register(hub, conn, &email, &display_name, &password),
        R::Login { email, password } => login(hub, conn, &email, &password),
        R::ResumeSession { token } => resume(hub, conn, &token),
        R::Logout => logout(hub, conn),
        R::ChangePassword { current_password, new_password } => {
            change_password(hub, conn, &current_password, &new_password)
        }
        other => {
            if conn.user.is_none() {
                return anonymous(hub, conn, other);
            }
            let user = revalidate_session(hub, conn)?;
            if user.must_change_password {
                return Err(HubErr::new(
                    SyncErrorCode::PasswordChangeRequired,
                    "this account has a temporary password; change it before doing anything else",
                ));
            }
            let token = conn.token.clone();
            let cx = Cx { hub, conn_id: conn.id, user: &user, token: token.as_deref() };
            cx.authed(other)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Anonymous (no session) requests: document links to public documents
// ---------------------------------------------------------------------------------------------

/// A connection without a session may only READ documents whose `Public` entry grants VIEW
/// (`Vault::anonymous_permissions`, capped at `ANONYMOUS_PERMISSION_CAP`), and follow them live
/// (`Subscribe`, strictly limited). Everything else - listing, editing, sharing, managing,
/// teams, users, presence - needs a session.
fn anonymous(hub: &Hub, conn: &mut Conn, body: SyncRequestBody) -> HResult {
    use SyncRequestBody as R;
    match body {
        R::GetDocument { doc_id } => {
            let (rec, perms) = anonymous_doc(hub, &doc_id)?;
            Ok(SyncReplyBody::Document(hub.doc_info(&rec, perms)))
        }
        R::GetRefs { doc_id } => {
            anonymous_doc(hub, &doc_id)?;
            Ok(SyncReplyBody::Refs(hub.vault.refs(&doc_id)?))
        }
        R::FetchCommits { doc_id, heads, have, limit } => {
            anonymous_doc(hub, &doc_id)?;
            hub.read_commits(&doc_id, &heads, &have, limit)
        }
        R::FetchObjects { doc_id, hashes } => {
            anonymous_doc(hub, &doc_id)?;
            hub.read_objects(&doc_id, &hashes)
        }
        R::Subscribe { doc_ids } => {
            let limited = |m: String| HubErr::new(SyncErrorCode::RateLimited, m);
            // Rate first: the checks below cost vault queries.
            let (start, count) = &mut conn.anon_subscribes;
            if start.elapsed() >= Duration::from_secs(60) {
                *start = std::time::Instant::now();
                *count = 0;
            }
            if *count >= super::ANON_SUBSCRIBES_PER_MINUTE {
                return Err(limited("too many subscribe requests; retry in a minute".into()));
            }
            *count += 1;
            if doc_ids.is_empty() || doc_ids.len() > super::ANON_MAX_DOCS_PER_CONN {
                return Err(limited(format!("subscribe to 1 to {} documents", super::ANON_MAX_DOCS_PER_CONN)));
            }
            // One private, trashed or missing document refuses the whole request.
            for d in &doc_ids {
                anonymous_doc(hub, d)?;
            }
            hub.subscribe_anonymous(conn.id, &doc_ids).map_err(limited)?;
            Ok(SyncReplyBody::Ok)
        }
        R::Unsubscribe { doc_ids } => {
            check_doc_ids(&doc_ids)?;
            hub.unsubscribe(conn.id, &doc_ids);
            Ok(SyncReplyBody::Ok)
        }
        _ => Err(HubErr::new(SyncErrorCode::NotAuthenticated, "sign in first")),
    }
}

/// Public document readable without a session. Missing, private and trashed documents all give
/// the same `NotAuthenticated` answer (existence is not revealed).
fn anonymous_doc(hub: &Hub, doc_id: &str) -> Result<(DocRecord, Permissions), HubErr> {
    check_doc_id(doc_id)?;
    let refused = || HubErr::new(SyncErrorCode::NotAuthenticated, "this document is not public; sign in to open it");
    let perms = hub.vault.anonymous_permissions(doc_id)?;
    if !perms.can_view() {
        return Err(refused());
    }
    let rec = hub.vault.get_document(doc_id)?.ok_or_else(refused)?;
    Ok((rec, perms))
}

// ---------------------------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------------------------

/// Slow down brute force: each failed attempt on a connection costs more time.
fn auth_failed(conn: &mut Conn) -> HubErr {
    conn.failed_auth = conn.failed_auth.saturating_add(1);
    let delay = Duration::from_millis(200u64.saturating_mul(conn.failed_auth as u64).min(3_000));
    warn!("Hub: failed authentication #{} on connection {} ({})", conn.failed_auth, conn.id, conn.peer);
    std::thread::sleep(delay);
    HubErr::new(SyncErrorCode::InvalidCredentials, "invalid email or password")
}

/// `RateLimited` answer for a blocked sign-in / registration (`wait` until it is allowed again).
fn rate_limited(what: &str, wait: Duration) -> HubErr {
    let secs = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
    HubErr::new(SyncErrorCode::RateLimited, format!("{what}; try again in {secs} s"))
}

/// A password-hashing slot; `RateLimited` when the hub stays busy for `HASH_WAIT`.
fn hash_permit(hub: &Hub) -> Result<super::throttle::HashPermit<'_>, HubErr> {
    hub.hash_gate.acquire(super::throttle::HASH_WAIT).ok_or_else(|| {
        warn!("Hub: password hashing is saturated; refusing a request");
        HubErr::new(SyncErrorCode::RateLimited, "the server is busy; try again in a few seconds")
    })
}

/// Refuses an attempt while one of `keys` is in backoff, before any password hashing.
fn check_backoff(hub: &Hub, keys: &[ThrottleKey]) -> Result<(), HubErr> {
    hub.throttle.check(keys).map_err(|wait| rate_limited("too many failed sign-in attempts", wait))
}

fn signed_in(hub: &Hub, conn: &mut Conn, user: UserInfo, token: String) -> HResult {
    if let Some(old) = &conn.user
        && old.user_id != user.user_id {
            info!("Hub: connection {} switches account", conn.id);
        }
    // The session this connection held is replaced, not left valid behind it.
    if let Some(old) = conn.token.take()
        && old != token
    {
        hub.vault.delete_session(&old)?;
    }
    hub.set_conn_user(conn.id, Some(user.user_id.clone()));
    conn.user = Some(user.clone());
    conn.token = Some(token.clone());
    conn.failed_auth = 0;
    Ok(SyncReplyBody::AuthOk { token, user })
}

fn register(hub: &Hub, conn: &mut Conn, email: &str, display_name: &str, password: &str) -> HResult {
    // The vault's own rules (shared `MIN_PASSWORD_LEN`), checked before anything else and
    // answered as a validation error, never `Forbidden`.
    let invalid = |e: VaultError| match e {
        VaultError::Invalid(m) => HubErr::new(SyncErrorCode::InvalidCredentials, m),
        other => HubErr::from(other),
    };
    let normalized = auth::normalize_email(email);
    auth::validate_email(&normalized).map_err(invalid)?;
    auth::validate_password(password).map_err(invalid)?;
    let email = email.trim();
    let display_name = check_display_name(display_name)?;
    // Self-registration only. It never creates a server admin (the first admin is made on
    // the hub machine, `create_first_admin`), so there is no "first account" exception to race
    // for; admins create accounts for others with `CreateAccount`.
    if !hub.config.registration_open {
        return Err(HubErr::new(SyncErrorCode::RegistrationClosed, "registration on this hub is invite-only"));
    }
    // Every registration costs a password hash and an account; limited per address
    // (loopback included: the web gateway never registers).
    if let Some(ip) = conn.ip {
        hub.throttle.check_registration(ip).map_err(|wait| rate_limited("too many registrations from your address", wait))?;
    }
    let display_name = if display_name.is_empty() { email.split('@').next().unwrap_or(email) } else { display_name };
    let user = {
        let _permit = hash_permit(hub)?;
        hub.vault.create_user(email, display_name, password).map_err(invalid)?
    };
    info!("Hub: registered {}", user.email);
    let token = hub.vault.create_session(&user.user_id, hub.config.session_ttl_days)?;
    signed_in(hub, conn, user, token)
}

fn login(hub: &Hub, conn: &mut Conn, email: &str, password: &str) -> HResult {
    if email.len() > MAX_NAME_LEN {
        return Err(auth_failed(conn));
    }
    // Backoff per account and per address, kept across connections.
    let keys = auth_keys(Some(email), conn.ip);
    check_backoff(hub, &keys)?;
    let verified = {
        let _permit = hash_permit(hub)?;
        hub.vault.verify_password(email.trim(), password)?
    };
    match verified {
        Some(user) => {
            hub.throttle.record_success(&keys[0]);
            let token = hub.vault.create_session(&user.user_id, hub.config.session_ttl_days)?;
            info!("Hub: {} signed in on connection {}", user.email, conn.id);
            signed_in(hub, conn, user, token)
        }
        None => {
            hub.throttle.record_failure(&keys);
            Err(auth_failed(conn))
        }
    }
}

fn resume(hub: &Hub, conn: &mut Conn, token: &str) -> HResult {
    // Guessing tokens is throttled per address (there is no account to key on).
    let keys = auth_keys(None, conn.ip);
    check_backoff(hub, &keys)?;
    let user = if token.is_empty() || token.len() > 512 { None } else { hub.vault.session_user(token)? };
    match user {
        Some(user) => signed_in(hub, conn, user, token.to_string()),
        None => {
            hub.throttle.record_failure(&keys);
            let mut e = auth_failed(conn);
            e.message = "session expired or revoked".into();
            Err(e)
        }
    }
}

/// Re-checks the session of a signed-in connection against the vault: it must still
/// exist, not be expired, and its account must exist and not be disabled. On success the
/// connection's cached account is replaced by the fresh row, so admin flags, names and the
/// temporary-password flag are never stale. On failure the connection is signed out
/// (unbound, `SyncEvent::SignedOut` unless the hub already sent one) and the request is refused
/// with `NotAuthenticated` instead of falling back to anonymous access.
fn revalidate_session(hub: &Hub, conn: &mut Conn) -> Result<UserInfo, HubErr> {
    let fresh = match conn.token.as_deref() {
        Some(token) => hub.vault.session_user(token)?,
        None => None,
    };
    match fresh {
        Some(user) if conn.user.as_ref().is_some_and(|u| u.user_id == user.user_id) => {
            hub.set_conn_user(conn.id, Some(user.user_id.clone()));
            conn.user = Some(user.clone());
            Ok(user)
        }
        _ => {
            let already_told = hub.conn_user(conn.id).is_none();
            conn.user = None;
            conn.token = None;
            hub.set_conn_user(conn.id, None);
            let reason = "your session has ended (expired, revoked or account disabled); sign in again";
            if !already_told {
                let _ = conn.tx.send(event(SyncEvent::SignedOut { reason: reason.into() }));
            }
            info!("Hub: connection {} lost its session", conn.id);
            Err(HubErr::new(SyncErrorCode::NotAuthenticated, reason))
        }
    }
}

/// Self-service password change of the signed-in account (also the only request a session with
/// a temporary password may make). Keeps this connection's session; every other session of the
/// account is deleted by the vault.
fn change_password(hub: &Hub, conn: &mut Conn, current: &str, new: &str) -> HResult {
    if conn.user.is_none() {
        return Err(HubErr::new(SyncErrorCode::NotAuthenticated, "sign in first"));
    }
    let user = revalidate_session(hub, conn)?;
    let token = conn.token.clone().unwrap_or_default();
    auth::validate_password(new).map_err(|e| match e {
        VaultError::Invalid(m) => HubErr::new(SyncErrorCode::InvalidCredentials, m),
        other => HubErr::from(other),
    })?;
    if new == current {
        return Err(HubErr::new(SyncErrorCode::InvalidCredentials, "the new password must differ from the current one"));
    }
    // Guessing the current password through a stolen session backs off like a sign-in.
    let keys = auth_keys(Some(&user.email), conn.ip);
    check_backoff(hub, &keys)?;
    let changed = {
        let _permit = hash_permit(hub)?;
        hub.vault.change_password(&user.user_id, current, new, Some(&token))?
    };
    if changed.is_none() {
        hub.throttle.record_failure(&keys);
    } else {
        hub.throttle.record_success(&keys[0]);
    }
    match changed {
        Some(fresh) => {
            info!("Hub: {} changed their password on connection {}", fresh.email, conn.id);
            hub.sign_out_user(&fresh.user_id, Some(conn.id), "your password was changed; sign in again");
            conn.user = Some(fresh.clone());
            conn.failed_auth = 0;
            Ok(SyncReplyBody::AuthOk { token, user: fresh })
        }
        None => {
            let mut e = auth_failed(conn);
            e.message = "the current password is wrong".into();
            Err(e)
        }
    }
}

fn logout(hub: &Hub, conn: &mut Conn) -> HResult {
    if let Some(token) = conn.token.take() {
        hub.vault.delete_session(&token)?;
    }
    conn.user = None;
    hub.set_conn_user(conn.id, None);
    Ok(SyncReplyBody::Ok)
}

// ---------------------------------------------------------------------------------------------
// Authenticated requests
// ---------------------------------------------------------------------------------------------

/// Context of an authenticated request.
struct Cx<'a> {
    hub: &'a Hub,
    conn_id: u64,
    user: &'a UserInfo,
    /// This connection's session token.
    token: Option<&'a str>,
}

fn check_name(name: &str, what: &str) -> Result<String, HubErr> {
    let n = name.trim();
    if n.is_empty() {
        return Err(HubErr::invalid(format!("{what} must not be empty")));
    }
    if n.len() > MAX_NAME_LEN || n.chars().any(char::is_control) {
        return Err(HubErr::invalid(format!("invalid {what}")));
    }
    Ok(n.to_string())
}

fn check_text(text: &str, what: &str) -> Result<(), HubErr> {
    if text.len() > MAX_TEXT_LEN {
        return Err(HubErr::invalid(format!("{what} too long")));
    }
    Ok(())
}

/// Every handler that takes a document id checks it first: `is_valid_doc_id`.
fn check_doc_id(doc_id: &str) -> Result<(), HubErr> {
    if !inventia_protocol::cloud::is_valid_doc_id(doc_id) {
        return Err(HubErr::invalid("invalid document id"));
    }
    Ok(())
}

fn check_doc_ids(doc_ids: &[DocId]) -> Result<(), HubErr> {
    doc_ids.iter().try_for_each(|d| check_doc_id(d))
}

/// Display name of `Register` / `CreateAccount`, trimmed: empty (the email's local part is used)
/// or the shared `display_name_problem` rule (no control characters).
fn check_display_name(name: &str) -> Result<&str, HubErr> {
    let name = name.trim();
    if !name.is_empty()
        && let Some(problem) = inventia_protocol::cloud::display_name_problem(name)
    {
        return Err(HubErr::new(SyncErrorCode::InvalidCredentials, problem));
    }
    Ok(name)
}

/// Branch / version names: 1..=`MAX_NAME_LEN` bytes, equal to their trimmed form, no
/// control characters, not a local-only branch.
fn check_ref_name(name: &str) -> Result<(), HubErr> {
    if name.trim().is_empty()
        || name.trim() != name
        || name.len() > MAX_NAME_LEN
        || name.chars().any(char::is_control)
        || name.starts_with(inventia_protocol::cloud::LOCAL_BRANCH_PREFIX)
    {
        return Err(HubErr::invalid(format!("invalid ref name {name:?}")));
    }
    Ok(())
}

/// Why a `PresenceInfo` is refused (`None` = fine): strings over `MAX_NAME_LEN` bytes or with
/// control characters, non-finite numbers. Identity fields are overwritten by the hub anyway.
fn presence_problem(p: &PresenceInfo) -> Option<&'static str> {
    let bad_str = |s: &str| s.len() > MAX_NAME_LEN || s.chars().any(char::is_control);
    if bad_str(&p.branch) || bad_str(&p.tab_name) || bad_str(&p.session_id) {
        return Some("presence text too long or with control characters");
    }
    let vectors = [Some(p.eye_mm), Some(p.target_mm), Some(p.up), p.cursor_world_mm];
    let finite = vectors.iter().flatten().flatten().all(|v| v.is_finite()) && p.ortho_scale.is_finite();
    if !finite {
        return Some("presence numbers must be finite");
    }
    None
}

fn owner_matches(a: &DocOwner, b: &DocOwner) -> bool {
    match (a, b) {
        (DocOwner::User { user_id: x, .. }, DocOwner::User { user_id: y, .. }) => x == y,
        (DocOwner::Team { team_id: x, .. }, DocOwner::Team { team_id: y, .. }) => x == y,
        _ => false,
    }
}

impl Cx<'_> {
    fn uid(&self) -> &str {
        &self.user.user_id
    }

    fn authed(&self, body: SyncRequestBody) -> HResult {
        use SyncRequestBody as R;
        match body {
            R::ListTeams => Ok(SyncReplyBody::Teams(self.hub.vault.teams_for_user(self.uid())?)),
            R::CreateTeam { name, description } => self.create_team(&name, &description),
            R::UpdateTeam { team_id, name, description } => self.update_team(&team_id, &name, &description),
            R::DeleteTeam { team_id } => self.delete_team(&team_id),
            R::AddTeamMember { team_id, email, role } => self.add_member(&team_id, &email, role),
            R::SetTeamMemberRole { team_id, user_id, role } => self.set_member_role(&team_id, &user_id, role),
            R::RemoveTeamMember { team_id, user_id } => self.remove_member(&team_id, &user_id),
            R::UpdateProfile { patch } => self.update_profile(patch),
            R::ResetPassword { user_id, temporary_password } => self.reset_password(&user_id, &temporary_password),
            R::RevokeSessions { user_id } => self.revoke_sessions(&user_id),
            R::DeleteUser { user_id } => self.delete_user(&user_id),
            R::CreateAccount { email, display_name, temporary_password } => {
                self.create_account(&email, &display_name, &temporary_password)
            }
            R::SearchUsers { query } => {
                let q = query.trim();
                if q.is_empty() || q.len() > MAX_NAME_LEN {
                    return Ok(SyncReplyBody::Users(Vec::new()));
                }
                // Only server admins search by prefix (email / name); everyone
                // else finds an account by its exact email, so emails cannot be listed.
                if self.user.is_server_admin {
                    return Ok(SyncReplyBody::Users(self.hub.vault.search_users(q, 20)?));
                }
                Ok(SyncReplyBody::Users(self.hub.vault.find_user_by_email(q)?.into_iter().collect()))
            }

            R::ListDocuments { filter } => self.list_documents(&filter),
            R::GetDocument { doc_id } => {
                let (rec, perms) = self.doc_with(&doc_id, Permissions::VIEW)?;
                Ok(SyncReplyBody::Document(self.hub.doc_info(&rec, perms)))
            }
            R::CreateDocument { doc_id, name, description, owner } => {
                self.create_document(&doc_id, &name, &description, owner)
            }
            R::UpdateDocument { doc_id, patch } => self.update_document(&doc_id, patch),
            R::PurgeDocument { doc_id } => self.purge_document(&doc_id),
            R::GetShares { doc_id } => {
                // The list (collaborators' emails, who granted what) is for
                // people who can share; viewers see only their own permissions.
                let (rec, _) = self.doc_with(&doc_id, Permissions::SHARE)?;
                let entries = self.hub.vault.shares(&doc_id)?;
                Ok(SyncReplyBody::Shares { doc_id, owner: rec.owner, entries })
            }
            R::SetShare { doc_id, principal, permissions } => self.set_share(&doc_id, principal, permissions),

            R::GetRefs { doc_id } => {
                self.doc_with(&doc_id, Permissions::VIEW)?;
                Ok(SyncReplyBody::Refs(self.hub.vault.refs(&doc_id)?))
            }
            R::FetchCommits { doc_id, heads, have, limit } => self.fetch_commits(&doc_id, &heads, &have, limit),
            R::FetchObjects { doc_id, hashes } => self.fetch_objects(&doc_id, &hashes),
            R::PutObjects { doc_id, objects } => self.put_objects(&doc_id, &objects),
            R::UpdateRefs { doc_id, ops } => self.update_refs(&doc_id, &ops),

            R::Subscribe { doc_ids } => {
                check_doc_ids(&doc_ids)?;
                let too_many = || {
                    HubErr::new(
                        SyncErrorCode::RateLimited,
                        format!("a connection may follow at most {MAX_SUBSCRIPTIONS} documents; unsubscribe some first"),
                    )
                };
                if doc_ids.len() > MAX_SUBSCRIPTIONS {
                    return Err(too_many());
                }
                // Documents without VIEW are skipped (the reply does not reveal which).
                let mut allowed = Vec::new();
                for d in doc_ids {
                    let can_view = self
                        .hub
                        .vault
                        .effective_permissions(&d, Some(self.uid()))
                        .is_ok_and(|p| p.can_view());
                    if can_view {
                        allowed.push(d);
                    }
                }
                if !self.hub.subscribe(self.conn_id, &allowed) {
                    return Err(too_many());
                }
                Ok(SyncReplyBody::Ok)
            }
            R::Unsubscribe { doc_ids } => {
                check_doc_ids(&doc_ids)?;
                self.hub.unsubscribe(self.conn_id, &doc_ids);
                Ok(SyncReplyBody::Ok)
            }
            R::Presence { doc_id, presence } => self.presence(&doc_id, presence),

            // Handled before authentication.
            R::Hello { .. } | R::Ping | R::Register { .. } | R::Login { .. } | R::ResumeSession { .. }
            | R::Logout | R::ChangePassword { .. } => Err(HubErr::new(SyncErrorCode::Internal, "unreachable")),
        }
    }

    // ---- helpers ------------------------------------------------------------------------------

    /// Loads a document and checks that the caller holds `need`.
    fn doc_with(&self, doc_id: &str, need: Permissions) -> Result<(DocRecord, Permissions), HubErr> {
        check_doc_id(doc_id)?;
        let rec = self.hub.vault.get_document(doc_id)?.ok_or_else(|| HubErr::not_found("document not found"))?;
        let perms = self.hub.vault.effective_permissions(doc_id, Some(self.uid()))?;
        if !perms.can_view() {
            // Do not reveal more than existence to strangers.
            return Err(HubErr::forbidden("you do not have access to this document"));
        }
        if !perms.contains(need) {
            return Err(HubErr::forbidden("insufficient permissions for this document"));
        }
        Ok((rec, perms))
    }

    fn team_admin_check(&self, team_id: &str) -> Result<(), HubErr> {
        self.hub.vault.get_team(team_id, self.uid())?.ok_or_else(|| HubErr::not_found("team not found"))?;
        if self.user.is_server_admin {
            return Ok(());
        }
        match self.hub.vault.team_role(team_id, self.uid())? {
            Some(TeamRole::Admin) => Ok(()),
            _ => Err(HubErr::forbidden("team admin rights required")),
        }
    }

    fn team_member_ids(&self, team_id: &str) -> Result<Vec<UserId>, HubErr> {
        Ok(self
            .hub
            .vault
            .get_team(team_id, self.uid())?
            .map(|t| t.members.into_iter().map(|m| m.user_id).collect())
            .unwrap_or_default())
    }

    // ---- account administration (server admin) -----------------------------------------------

    /// `self.user` is the vault row read for THIS request (`revalidate_session`), so a revoked
    /// admin flag is refused at once.
    fn require_server_admin(&self) -> Result<(), HubErr> {
        if self.user.is_server_admin {
            Ok(())
        } else {
            Err(HubErr::forbidden("server admin rights required"))
        }
    }

    /// Admin: a new account with a temporary password the admin hands out; it must be changed at
    /// the account's first sign-in. The admin stays signed in as themselves.
    fn create_account(&self, email: &str, display_name: &str, temporary_password: &str) -> HResult {
        self.require_server_admin()?;
        let invalid = |e: VaultError| match e {
            VaultError::Invalid(m) => HubErr::new(SyncErrorCode::InvalidCredentials, m),
            other => HubErr::from(other),
        };
        auth::validate_email(&auth::normalize_email(email)).map_err(invalid)?;
        auth::validate_password(temporary_password).map_err(invalid)?;
        let display_name = check_display_name(display_name)?;
        let user = {
            let _permit = hash_permit(self.hub)?;
            self.hub.vault.create_user_with_temporary_password(email.trim(), display_name, temporary_password).map_err(invalid)?
        };
        info!("Hub: {} created the account {} (temporary password)", self.user.email, user.email);
        Ok(SyncReplyBody::AccountCreated { user })
    }

    fn reset_password(&self, user_id: &str, temporary_password: &str) -> HResult {
        self.require_server_admin()?;
        let _permit = hash_permit(self.hub)?;
        let user = self.hub.vault.reset_password(user_id, temporary_password).map_err(|e| match e {
            VaultError::Invalid(m) => HubErr::new(SyncErrorCode::InvalidCredentials, m),
            other => HubErr::from(other),
        })?;
        info!("Hub: {} reset the password of {}", self.user.email, user.email);
        self.hub.sign_out_user(user_id, None, "an administrator reset your password; sign in with the new one");
        Ok(SyncReplyBody::Users(vec![user]))
    }

    /// Admin: all sessions of `user_id`. Self: every other session (this one stays).
    fn revoke_sessions(&self, user_id: &str) -> HResult {
        let own = user_id == self.uid();
        if !own {
            self.require_server_admin()?;
            self.hub.vault.get_user(user_id)?.ok_or_else(|| HubErr::not_found("user not found"))?;
        }
        let keep_token = if own { self.token } else { None };
        let n = self.hub.vault.revoke_sessions(user_id, keep_token)?;
        let keep_conn = if own { Some(self.conn_id) } else { None };
        self.hub.sign_out_user(user_id, keep_conn, "your session was revoked; sign in again");
        info!("Hub: {} revoked {n} session(s) of user {user_id}", self.user.email);
        Ok(SyncReplyBody::Ok)
    }

    /// Admin: delete another account; its documents move to the admin.
    fn delete_user(&self, user_id: &str) -> HResult {
        self.require_server_admin()?;
        if user_id == self.uid() {
            return Err(HubErr::forbidden("you cannot delete your own account"));
        }
        let target = self.hub.vault.get_user(user_id)?.ok_or_else(|| HubErr::not_found("user not found"))?;
        let owned: Vec<DocId> = self
            .hub
            .vault
            .list_documents()?
            .into_iter()
            .filter(|d| matches!(&d.owner, DocOwner::User { user_id: u, .. } if u == user_id))
            .map(|d| d.doc_id)
            .collect();
        let before: Vec<_> = owned.iter().map(|d| (d.clone(), self.hub.perms_of_connected(d))).collect();
        let teams = self.hub.vault.teams_for_user(user_id)?;
        self.hub.vault.delete_user(user_id, self.uid())?;
        info!("Hub: {} deleted the account {}", self.user.email, target.email);
        self.hub.sign_out_user(user_id, None, "your account was deleted");
        for (doc_id, before) in before {
            self.hub.broadcast_doc_changed(&doc_id, &before, Some(self.conn_id));
        }
        let mates: Vec<UserId> = teams.into_iter().flat_map(|t| t.members.into_iter().map(|m| m.user_id)).collect();
        self.hub.notify_teams_changed(&mates, None);
        Ok(SyncReplyBody::Ok)
    }

    // ---- profile ------------------------------------------------------------------------------

    /// Display name (shared `display_name_problem` rule) and picture (re-encoded by
    /// `avatar::normalize_avatar`). Team-mates are told through `TeamsChanged` (their member lists
    /// show the name); everyone else sees the new profile in the next `UserInfo` they fetch.
    fn update_profile(&self, patch: ProfilePatch) -> HResult {
        let invalid = |m: String| HubErr::new(SyncErrorCode::InvalidObject, m);
        if let Some(n) = &patch.display_name
            && let Some(problem) = inventia_protocol::cloud::display_name_problem(n)
        {
            return Err(invalid(problem));
        }
        let png = match &patch.avatar {
            AvatarChange::Set(bytes) => Some(Some(avatar::normalize_avatar(bytes).map_err(invalid)?)),
            AvatarChange::Remove => Some(None),
            AvatarChange::Keep => None,
        };
        let avatar = png.as_ref().map(|p| p.as_deref());
        let fresh = self.hub.vault.update_profile(self.uid(), patch.display_name.as_deref(), avatar).map_err(|e| match e {
            VaultError::Invalid(m) => invalid(m),
            other => HubErr::from(other),
        })?;
        info!("Hub: {} updated their profile", fresh.email);
        let mut mates: Vec<UserId> = Vec::new();
        for t in self.hub.vault.teams_for_user(self.uid())? {
            mates.extend(t.members.into_iter().map(|m| m.user_id));
        }
        mates.push(self.uid().to_string());
        self.hub.notify_teams_changed(&mates, Some(self.conn_id));
        Ok(SyncReplyBody::Users(vec![fresh]))
    }

    // ---- teams --------------------------------------------------------------------------------

    fn create_team(&self, name: &str, description: &str) -> HResult {
        let name = check_name(name, "team name")?;
        check_text(description, "description")?;
        let team = self.hub.vault.create_team(self.uid(), &name, description.trim())?;
        info!("Hub: {} created team {} ({})", self.user.email, team.name, team.team_id);
        self.hub.notify_teams_changed(&[self.uid().to_string()], Some(self.conn_id));
        Ok(SyncReplyBody::Ok)
    }

    fn update_team(&self, team_id: &str, name: &str, description: &str) -> HResult {
        self.team_admin_check(team_id)?;
        let name = check_name(name, "team name")?;
        check_text(description, "description")?;
        self.hub.vault.update_team(team_id, &name, description.trim())?;
        let members = self.team_member_ids(team_id)?;
        self.hub.notify_teams_changed(&members, Some(self.conn_id));
        Ok(SyncReplyBody::Ok)
    }

    /// Team documents (owned by or shared with the team) and the access `users` have to
    /// each now; pass the result to [`Hub::announce_access`] after changing the team.
    fn team_access_before(&self, team_id: &str, users: &HashSet<UserId>) -> Result<Vec<DocAccess>, HubErr> {
        Ok(self
            .hub
            .vault
            .team_document_ids(team_id)?
            .into_iter()
            .map(|d| {
                let before = self.hub.perms_of(&d, users);
                (d, before)
            })
            .collect())
    }

    fn delete_team(&self, team_id: &str) -> HResult {
        self.team_admin_check(team_id)?;
        let members = self.team_member_ids(team_id)?;
        // Team-owned documents move to the deleting admin (everyone who sees them is told the new
        // owner); members lose what the team's shares gave them.
        let affected: HashSet<UserId> = members.iter().cloned().collect();
        let mut owned = Vec::new();
        let mut shared = Vec::new();
        for (doc_id, before) in self.team_access_before(team_id, &affected)? {
            let team_owned = self
                .hub
                .vault
                .get_document(&doc_id)?
                .is_some_and(|d| matches!(&d.owner, DocOwner::Team { team_id: t, .. } if t == team_id));
            if team_owned {
                let before = self.hub.perms_of_connected(&doc_id);
                owned.push((doc_id, before));
            } else {
                shared.push((doc_id, before));
            }
        }
        self.hub.vault.delete_team(team_id, self.uid())?;
        info!("Hub: {} deleted team {team_id}", self.user.email);
        self.hub.notify_teams_changed(&members, Some(self.conn_id));
        for (doc_id, before) in owned {
            self.hub.broadcast_doc_changed(&doc_id, &before, Some(self.conn_id));
        }
        self.hub.announce_access(&shared, &affected, Some(self.conn_id));
        Ok(SyncReplyBody::Ok)
    }

    fn add_member(&self, team_id: &str, email: &str, role: TeamRole) -> HResult {
        self.team_admin_check(team_id)?;
        let target = self
            .hub
            .vault
            .find_user_by_email(email.trim())?
            .ok_or_else(|| HubErr::not_found(format!("no account with email {}", email.trim())))?;
        if self.hub.vault.team_role(team_id, &target.user_id)?.is_some() {
            return Err(HubErr::new(SyncErrorCode::AlreadyExists, "already a member of this team"));
        }
        let affected = HashSet::from([target.user_id.clone()]);
        let before = self.team_access_before(team_id, &affected)?;
        self.hub.vault.set_team_member(team_id, &target.user_id, role)?;
        let members = self.team_member_ids(team_id)?;
        self.hub.notify_teams_changed(&members, Some(self.conn_id));
        self.hub.announce_access(&before, &affected, Some(self.conn_id));
        Ok(SyncReplyBody::Ok)
    }

    fn set_member_role(&self, team_id: &str, user_id: &str, role: TeamRole) -> HResult {
        self.team_admin_check(team_id)?;
        let current = self
            .hub
            .vault
            .team_role(team_id, user_id)?
            .ok_or_else(|| HubErr::not_found("not a member of this team"))?;
        if current == TeamRole::Admin && role != TeamRole::Admin {
            let team = self.hub.vault.get_team(team_id, self.uid())?.ok_or_else(|| HubErr::not_found("team not found"))?;
            let admins = team.members.iter().filter(|m| m.role == TeamRole::Admin).count();
            if admins <= 1 {
                return Err(HubErr::forbidden("a team needs at least one admin"));
            }
        }
        let affected = HashSet::from([user_id.to_string()]);
        let before = self.team_access_before(team_id, &affected)?;
        self.hub.vault.set_team_member(team_id, user_id, role)?;
        let members = self.team_member_ids(team_id)?;
        self.hub.notify_teams_changed(&members, Some(self.conn_id));
        self.hub.announce_access(&before, &affected, Some(self.conn_id));
        Ok(SyncReplyBody::Ok)
    }

    fn remove_member(&self, team_id: &str, user_id: &str) -> HResult {
        if user_id != self.uid() {
            self.team_admin_check(team_id)?;
        }
        if self.hub.vault.team_role(team_id, user_id)?.is_none() {
            return Err(HubErr::not_found("not a member of this team"));
        }
        let mut members = self.team_member_ids(team_id)?;
        let removed = HashSet::from([user_id.to_string()]);
        let before = self.team_access_before(team_id, &removed)?;
        self.hub.vault.remove_team_member(team_id, user_id)?;
        if !members.iter().any(|u| u == user_id) {
            members.push(user_id.to_string());
        }
        self.hub.notify_teams_changed(&members, Some(self.conn_id));
        // The removed member's connections lose the team's documents (subscriptions dropped).
        self.hub.announce_access(&before, &removed, Some(self.conn_id));
        Ok(SyncReplyBody::Ok)
    }

    // ---- documents ----------------------------------------------------------------------------

    fn list_documents(&self, filter: &DocFilter) -> HResult {
        let docs = self
            .hub
            .vault
            .list_documents_for(self.uid(), filter)?
            .into_iter()
            .map(|(rec, perms)| self.hub.doc_info(&rec, perms))
            .collect();
        Ok(SyncReplyBody::Documents(docs))
    }

    /// Validates a requested owner and fills in its display fields. `transfer_of`: the document
    /// whose ownership moves (`None` when creating one). A document moves only
    /// to a team the caller administers or to a user who can already VIEW it (no consent step,
    /// so never to a stranger).
    fn resolve_owner(&self, owner: DocOwner, transfer_of: Option<&str>) -> Result<DocOwner, HubErr> {
        let allow_other_users = transfer_of.is_some();
        match owner {
            DocOwner::User { user_id, .. } => {
                let uid = if user_id.is_empty() { self.uid().to_string() } else { user_id };
                if uid == self.uid() {
                    return Ok(DocOwner::User { user_id: uid, email: self.user.email.clone() });
                }
                let Some(doc_id) = transfer_of else {
                    return Err(HubErr::forbidden("documents can only be created for yourself or your teams"));
                };
                let u = self.hub.vault.get_user(&uid)?.ok_or_else(|| HubErr::not_found("user not found"))?;
                if !self.hub.vault.effective_permissions(doc_id, Some(&u.user_id))?.can_view() {
                    return Err(HubErr::forbidden(
                        "a document can only be transferred to someone who already has access to it; share it first",
                    ));
                }
                Ok(DocOwner::User { user_id: u.user_id, email: u.email })
            }
            DocOwner::Team { team_id, .. } => {
                let team =
                    self.hub.vault.get_team(&team_id, self.uid())?.ok_or_else(|| HubErr::not_found("team not found"))?;
                let role = self.hub.vault.team_role(&team_id, self.uid())?;
                let ok = if allow_other_users {
                    // Moving a document into a team: caller must administer the team.
                    self.user.is_server_admin || role == Some(TeamRole::Admin)
                } else {
                    self.user.is_server_admin || matches!(role, Some(TeamRole::Admin | TeamRole::Member))
                };
                if !ok {
                    return Err(HubErr::forbidden("insufficient team role for this owner"));
                }
                Ok(DocOwner::Team { team_id: team.team_id, name: team.name })
            }
        }
    }

    fn create_document(&self, doc_id: &str, name: &str, description: &str, owner: DocOwner) -> HResult {
        check_doc_id(doc_id)?;
        let name = check_name(name, "document name")?;
        check_text(description, "description")?;
        let owner = self.resolve_owner(owner, None)?;
        if let Some(existing) = self.hub.vault.get_document(doc_id)? {
            // Idempotent retry by the creator only: a document owned by the caller, or a
            // team document the caller created and nobody touched since.
            let perms = self.hub.vault.effective_permissions(doc_id, Some(self.uid()))?;
            let same_creator = match &existing.owner {
                DocOwner::User { user_id, .. } => user_id == self.uid(),
                DocOwner::Team { .. } => {
                    existing.modified_by == self.user.email && existing.modified_at_ms == existing.created_at_ms
                }
            };
            if owner_matches(&existing.owner, &owner) && same_creator && perms.can_view() {
                return Ok(SyncReplyBody::Document(self.hub.doc_info(&existing, perms)));
            }
            return Err(HubErr::new(SyncErrorCode::AlreadyExists, "a document with this id already exists"));
        }
        let now = now_ms();
        let rec = DocRecord {
            doc_id: doc_id.to_string(),
            name,
            description: description.trim().to_string(),
            owner,
            remote_id: inventia_protocol::cloud::LOCAL_REMOTE_ID.to_string(),
            created_at_ms: now,
            modified_at_ms: now,
            modified_by: self.user.email.clone(),
            is_public: false,
            is_library: false,
            trashed: false,
            default_branch: "main".into(),
            available_offline: false,
        };
        let before = HashMap::new();
        self.hub.vault.create_document(&rec)?;
        info!("Hub: {} created document {} ({doc_id})", self.user.email, rec.name);
        let rec = self.hub.vault.get_document(doc_id)?.unwrap_or(rec);
        let perms = self.hub.vault.effective_permissions(doc_id, Some(self.uid()))?;
        self.hub.broadcast_doc_changed(doc_id, &before, Some(self.conn_id));
        Ok(SyncReplyBody::Document(self.hub.doc_info(&rec, perms)))
    }

    fn update_document(&self, doc_id: &str, mut patch: DocumentPatch) -> HResult {
        self.doc_with(doc_id, Permissions::MANAGE)?;
        if let Some(n) = &patch.name {
            patch.name = Some(check_name(n, "document name")?);
        }
        if let Some(d) = &patch.description {
            check_text(d, "description")?;
        }
        if let Some(b) = &patch.default_branch {
            check_ref_name(b)?;
        }
        if let Some(owner) = patch.owner.take() {
            patch.owner = Some(self.resolve_owner(owner, Some(doc_id))?);
        }
        let before = self.hub.perms_of_connected(doc_id);
        // `is_public` is applied by the vault: `PUBLIC_DEFAULT_PERMISSIONS` unless a public grant
        // exists, or the `Public` entry removed.
        self.hub.vault.update_document(doc_id, &patch, &self.user.email)?;
        self.hub.broadcast_doc_changed(doc_id, &before, Some(self.conn_id));
        let rec = self.hub.vault.get_document(doc_id)?.ok_or_else(|| HubErr::not_found("document not found"))?;
        let perms = self.hub.vault.effective_permissions(doc_id, Some(self.uid()))?;
        Ok(SyncReplyBody::Document(self.hub.doc_info(&rec, perms)))
    }

    fn purge_document(&self, doc_id: &str) -> HResult {
        let (rec, _) = self.doc_with(doc_id, Permissions::MANAGE)?;
        if !rec.trashed {
            return Err(HubErr::forbidden("move the document to the trash before deleting it permanently"));
        }
        let before = self.hub.perms_of_connected(doc_id);
        self.hub.vault.delete_document(doc_id)?;
        info!("Hub: {} purged document {doc_id}", self.user.email);
        self.hub.broadcast_doc_changed(doc_id, &before, Some(self.conn_id));
        self.hub.drop_subscriptions(doc_id, None);
        Ok(SyncReplyBody::Ok)
    }

    fn set_share(&self, doc_id: &str, principal: Principal, permissions: Permissions) -> HResult {
        let (rec, mine) = self.doc_with(doc_id, Permissions::SHARE)?;
        // Unknown bits are refused (never silently read as NONE = remove); any grant
        // implies VIEW.
        if permissions.intersection(Permissions(!Permissions::ALL.0)) != Permissions::NONE {
            return Err(HubErr::invalid(format!("unknown permission bits {:#x}", permissions.0 & !Permissions::ALL.0)));
        }
        let mut permissions = permissions;
        if permissions != Permissions::NONE {
            permissions = permissions | Permissions::VIEW;
        }
        if !mine.contains(permissions) {
            return Err(HubErr::forbidden("cannot grant permissions you do not have"));
        }
        let principal = match principal {
            Principal::Public => {
                if !mine.contains(Permissions::MANAGE) {
                    return Err(HubErr::forbidden("making a document public requires manage rights"));
                }
                Principal::Public
            }
            Principal::User { user_id, email } => {
                let u = if !user_id.is_empty() {
                    self.hub.vault.get_user(&user_id)?
                } else {
                    self.hub.vault.find_user_by_email(email.trim())?
                }
                .ok_or_else(|| HubErr::not_found("user not found"))?;
                if matches!(&rec.owner, DocOwner::User { user_id, .. } if *user_id == u.user_id) {
                    return Err(HubErr::forbidden("cannot change the owner's access"));
                }
                Principal::User { user_id: u.user_id, email: u.email }
            }
            Principal::Team { team_id, .. } => {
                if matches!(&rec.owner, DocOwner::Team { team_id: t, .. } if *t == team_id) {
                    return Err(HubErr::forbidden("cannot change the owning team's access"));
                }
                // Only teams you belong to (server admins: any), or a team that already has
                // an entry on this document (so it can be changed / removed). Anything else is
                // "not found", so team ids do not reveal team names.
                let not_found = || HubErr::not_found("team not found");
                let member = self.user.is_server_admin || self.hub.vault.team_role(&team_id, self.uid())?.is_some();
                if !member {
                    let listed = self
                        .hub
                        .vault
                        .shares(doc_id)?
                        .iter()
                        .any(|s| matches!(&s.principal, Principal::Team { team_id: t, .. } if *t == team_id));
                    if !listed {
                        return Err(not_found());
                    }
                }
                let t = self.hub.vault.get_team(&team_id, self.uid())?.ok_or_else(not_found)?;
                Principal::Team { team_id: t.team_id, name: t.name }
            }
        };
        // Changing someone who holds more than you requires MANAGE (a user's EFFECTIVE
        // permissions, team and public grants included; a team's own entry).
        if !mine.contains(Permissions::MANAGE) {
            let theirs = match &principal {
                Principal::User { user_id, .. } => self.hub.vault.effective_permissions(doc_id, Some(user_id))?,
                other => self
                    .hub
                    .vault
                    .shares(doc_id)?
                    .into_iter()
                    .find(|s| s.principal == *other)
                    .map_or(Permissions::NONE, |s| s.permissions),
            };
            if !mine.contains(theirs) {
                return Err(HubErr::forbidden("cannot change access of someone with more rights than you"));
            }
        }
        let before = self.hub.perms_of_connected(doc_id);
        self.hub.vault.set_share(doc_id, &principal, permissions, self.uid())?;
        self.hub.broadcast_doc_changed(doc_id, &before, Some(self.conn_id));
        Ok(SyncReplyBody::Ok)
    }

    // ---- objects & refs -----------------------------------------------------------------------

    fn fetch_commits(&self, doc_id: &str, heads: &[ObjectHash], have: &[ObjectHash], limit: u32) -> HResult {
        self.doc_with(doc_id, Permissions::VIEW)?;
        self.hub.read_commits(doc_id, heads, have, limit)
    }

    fn fetch_objects(&self, doc_id: &str, hashes: &[ObjectHash]) -> HResult {
        self.doc_with(doc_id, Permissions::VIEW)?;
        self.hub.read_objects(doc_id, hashes)
    }

    fn put_objects(&self, doc_id: &str, objects: &[WireObject]) -> HResult {
        self.doc_with(doc_id, Permissions::EDIT)?;
        let total: usize = objects.iter().map(|o| o.bytes.len()).sum();
        if total > MAX_PUT_BYTES {
            return Err(HubErr::invalid(format!(
                "upload of {total} bytes exceeds the {MAX_PUT_BYTES} byte limit per request; split it"
            )));
        }
        match self.hub.vault.put_wire_objects(objects) {
            Ok(()) => {
                let commits = objects.iter().filter(|o| o.kind == ObjectKind::Commit).map(|o| o.hash.clone());
                if !self.hub.note_uploads(self.conn_id, doc_id, commits) {
                    return Err(HubErr::invalid("too many uploaded commits without a ref update; update refs first"));
                }
                Ok(SyncReplyBody::Ok)
            }
            Err(VaultError::Invalid(m)) => Err(HubErr::invalid(m)),
            Err(VaultError::Serde(m)) => Err(HubErr::invalid(m)),
            Err(e) => Err(e.into()),
        }
    }

    fn update_refs(&self, doc_id: &str, ops: &[RefOp]) -> HResult {
        let (rec, _) = self.doc_with(doc_id, Permissions::EDIT)?;
        if ops.is_empty() {
            return Ok(SyncReplyBody::Ok);
        }
        if ops.len() > 1024 {
            return Err(HubErr::invalid("too many ref operations"));
        }
        for op in ops {
            match op {
                RefOp::SetBranch { name, .. } => check_ref_name(name)?,
                RefOp::DeleteBranch { name, .. } => {
                    check_ref_name(name)?;
                    if *name == rec.default_branch {
                        return Err(HubErr::forbidden("cannot delete the default branch"));
                    }
                }
                RefOp::CreateVersion { version } => {
                    check_ref_name(&version.name)?;
                    check_text(&version.description, "version description")?;
                }
            }
        }
        // Commits the new refs bring into this document: only the pusher's own, or ones
        // made offline with nobody signed in. Commits already in the document's history (merges,
        // other people's branches) are not new.
        let targets: Vec<ObjectHash> = ops
            .iter()
            .filter_map(|op| match op {
                RefOp::SetBranch { new, .. } => Some(new.clone()),
                RefOp::CreateVersion { version } => Some(version.commit.clone()),
                RefOp::DeleteBranch { .. } => None,
            })
            .collect();
        let new_commits = match self.hub.vault.new_doc_commits(doc_id, &targets, MAX_NEW_COMMITS) {
            Ok(n) => n,
            Err(VaultError::MissingObject(h)) => {
                return Err(HubErr::new(SyncErrorCode::MissingObjects, format!("object {h} has not been uploaded")));
            }
            Err(VaultError::Invalid(m)) => return Err(HubErr::invalid(m)),
            Err(e) => return Err(e.into()),
        };
        if let Some((h, _)) =
            new_commits.iter().find(|(_, author)| author != self.uid() && author != inventia_protocol::cloud::LOCAL_AUTHOR_ID)
        {
            return Err(HubErr::forbidden(format!("commit {h} was made by another account; only your own changes can be pushed")));
        }
        // A commit that is not yet part of this document must have been uploaded for it
        // on this connection (no pointing refs at other documents' history).
        let new_hashes: Vec<ObjectHash> = new_commits.into_iter().map(|(h, _)| h).collect();
        if let Some(h) = self.hub.first_not_uploaded(self.conn_id, doc_id, &new_hashes) {
            return Err(HubErr::new(
                SyncErrorCode::MissingObjects,
                format!("commit {h} is not part of this document and was not uploaded for it"),
            ));
        }
        // Version metadata is the hub's, never the client's.
        let ops: Vec<RefOp> = ops
            .iter()
            .cloned()
            .map(|op| match op {
                RefOp::CreateVersion { mut version } => {
                    version.created_by = self.user.email.clone();
                    version.created_at_ms = now_ms();
                    RefOp::CreateVersion { version }
                }
                other => other,
            })
            .collect();
        match self.hub.vault.apply_ref_ops_recording(doc_id, &ops) {
            Ok(Ok(())) => {
                self.hub.clear_uploads(self.conn_id, doc_id);
                self.hub.vault.touch_document(doc_id, &self.user.email)?;
                let refs = self.hub.vault.refs(doc_id)?;
                self.hub.broadcast_to_subscribers(doc_id, Some(self.conn_id), SyncEvent::RefsChanged(refs));
                Ok(SyncReplyBody::Ok)
            }
            Ok(Err(current)) => Ok(SyncReplyBody::RefsRejected {
                reason: "a ref was changed concurrently (expected head does not match)".into(),
                current,
            }),
            Err(VaultError::MissingObject(h)) => {
                Err(HubErr::new(SyncErrorCode::MissingObjects, format!("object {h} has not been uploaded")))
            }
            Err(VaultError::Conflict { expected, actual }) => {
                let current = self.hub.vault.refs(doc_id)?;
                Ok(SyncReplyBody::RefsRejected {
                    reason: format!("branch head moved (expected {expected:?}, actual {actual:?})"),
                    current,
                })
            }
            Err(VaultError::Invalid(m)) => Err(HubErr::invalid(m)),
            Err(e) => Err(e.into()),
        }
    }

    /// Only from a connection subscribed to the document (it sees the others' presence
    /// too), with bounded strings and finite numbers.
    fn presence(&self, doc_id: &str, mut presence: PresenceInfo) -> HResult {
        self.doc_with(doc_id, Permissions::VIEW)?;
        if !self.hub.is_subscribed(self.conn_id, doc_id) {
            return Err(HubErr::forbidden("subscribe to the document before sending presence"));
        }
        if let Some(problem) = presence_problem(&presence) {
            return Err(HubErr::invalid(problem));
        }
        self.hub.note_opened(self.uid(), doc_id);
        // Never trust the claimed identity.
        presence.user_email = self.user.email.clone();
        presence.display_name = self.user.display_name.clone();
        self.hub.broadcast_to_subscribers(
            doc_id,
            Some(self.conn_id),
            SyncEvent::Presence { doc_id: doc_id.to_string(), presence },
        );
        Ok(SyncReplyBody::Ok)
    }
}

// ---------------------------------------------------------------------------------------------
// Hub-level helpers (event routing, DocumentInfo construction)
// ---------------------------------------------------------------------------------------------

/// An open document is written to the "Recent" list at most this often (presence arrives several
/// times a second).
const RECENT_MARK_EVERY: Duration = Duration::from_secs(60);

impl Hub {
    /// The account has the document open: it goes to the top of its "Recent" list.
    fn note_opened(&self, user_id: &str, doc_id: &str) {
        let key = (user_id.to_string(), doc_id.to_string());
        {
            let mut marks = super::lock(&self.recent_marks);
            if marks.get(&key).is_some_and(|t| t.elapsed() < RECENT_MARK_EVERY) {
                return;
            }
            marks.retain(|_, t| t.elapsed() < RECENT_MARK_EVERY);
            marks.insert(key, std::time::Instant::now());
        }
        if let Err(e) = self.vault.touch_recent(user_id, doc_id) {
            log::warn!("Cannot note {doc_id} as recently opened: {e}");
        }
    }

    /// `FetchCommits` body; the caller has checked VIEW on `doc_id`. Only commits of the
    /// document's recorded history are served (never another document's).
    /// Oversized requests are refused, never cut; `limit` is clamped to
    /// `MAX_FETCH_COMMITS` and a cut history says `more`.
    fn read_commits(&self, doc_id: &str, heads: &[ObjectHash], have: &[ObjectHash], limit: u32) -> HResult {
        if heads.len() > MAX_FETCH_HEADS {
            return Err(HubErr::invalid(format!("at most {MAX_FETCH_HEADS} heads per FetchCommits")));
        }
        if have.len() > MAX_HAVE {
            return Err(HubErr::invalid(format!("at most {MAX_HAVE} known commits (have) per FetchCommits")));
        }
        let mut checked = Vec::with_capacity(heads.len());
        for h in heads {
            if self.vault.doc_has_commit(doc_id, h)? {
                checked.push(h.clone());
            } else {
                return Err(HubErr::not_found(format!("commit {h} is not part of this document")));
            }
        }
        let have: Vec<ObjectHash> = have.to_vec();
        let limit = if limit == 0 { DEFAULT_FETCH_COMMITS } else { limit.min(MAX_FETCH_COMMITS) };
        let (objects, more) = self.vault.commits_between(&checked, &have, limit as usize)?;
        Ok(SyncReplyBody::Commits { objects, more })
    }

    /// `FetchObjects` body; the caller has checked VIEW on `doc_id`. Only objects of that
    /// document's recorded history are served (`Vault::doc_has_object`); other hashes are
    /// omitted exactly like missing ones, so foreign objects are neither served nor confirmed.
    /// More than `MAX_FETCH_HASHES` hashes are refused; a reply cut at `MAX_FETCH_BYTES` says
    /// `more`.
    fn read_objects(&self, doc_id: &str, hashes: &[ObjectHash]) -> HResult {
        if hashes.len() > MAX_FETCH_HASHES {
            return Err(HubErr::invalid(format!("at most {MAX_FETCH_HASHES} hashes per FetchObjects")));
        }
        let mut seen = HashSet::new();
        let mut wanted: Vec<ObjectHash> = Vec::new();
        for h in hashes.iter().filter(|h| seen.insert(h.as_str())) {
            if self.vault.doc_has_object(doc_id, h)? {
                wanted.push(h.clone());
            }
        }
        let mut out = Vec::new();
        let mut total = 0usize;
        for chunk in wanted.chunks(512) {
            for obj in self.vault.export_objects(chunk)? {
                total += obj.bytes.len() + obj.hash.len() + 16;
                if total > MAX_FETCH_BYTES && !out.is_empty() {
                    return Ok(SyncReplyBody::Objects { objects: out, more: true });
                }
                out.push(obj);
            }
        }
        Ok(SyncReplyBody::Objects { objects: out, more: false })
    }

    /// Builds the wire `DocumentInfo` for a viewer with `perms`.
    pub(crate) fn doc_info(&self, rec: &DocRecord, perms: Permissions) -> DocumentInfo {
        let (tab_count, latest_version) = self.doc_summary(rec);
        DocumentInfo {
            doc_id: rec.doc_id.clone(),
            name: rec.name.clone(),
            description: rec.description.clone(),
            owner: rec.owner.clone(),
            remote_id: inventia_protocol::cloud::LOCAL_REMOTE_ID.to_string(),
            created_at_ms: rec.created_at_ms,
            modified_at_ms: rec.modified_at_ms,
            modified_by: rec.modified_by.clone(),
            is_public: rec.is_public,
            is_library: rec.is_library,
            trashed: rec.trashed,
            default_branch: rec.default_branch.clone(),
            my_permissions: perms,
            sync: DocSyncState::Synced,
            available_offline: false,
            tab_count,
            latest_version,
        }
    }

    /// Tab count of the default branch head (from the tree object, cached by tree hash) and the
    /// newest version name. Best effort: errors yield `(0, None)`.
    fn doc_summary(&self, rec: &DocRecord) -> (u32, Option<String>) {
        let Ok(refs) = self.vault.refs(&rec.doc_id) else { return (0, None) };
        let latest_version = refs.versions.iter().max_by_key(|v| v.created_at_ms).map(|v| v.name.clone());
        let head = refs
            .branches
            .iter()
            .find(|(n, _)| *n == rec.default_branch)
            .or_else(|| refs.branches.first())
            .map(|(_, h)| h.clone());
        let tab_count = head.and_then(|h| self.tab_count_at(&h)).unwrap_or(0);
        (tab_count, latest_version)
    }

    fn tab_count_at(&self, commit: &str) -> Option<u32> {
        let tree = self.vault.read_commit(commit).ok()?.commit.tree;
        if let Some(n) = lock(&self.tab_cache).get(&tree) {
            return Some(*n);
        }
        let (_, bytes) = self.vault.get_object(&tree).ok()??;
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let obj = value.as_object()?;
        // The tree stores an ordered list of tab hashes; accept the usual field names.
        let n = ["tabs", "tab_hashes", "tab_ids"]
            .iter()
            .find_map(|k| obj.get(*k).and_then(|v| v.as_array()).map(|a| a.len() as u32))
            .or_else(|| {
                obj.iter().find(|(k, v)| k.contains("tab") && v.is_array()).and_then(|(_, v)| v.as_array()).map(|a| a.len() as u32)
            })?;
        let mut cache = lock(&self.tab_cache);
        if cache.len() > 100_000 {
            cache.clear();
        }
        cache.insert(tree, n);
        Some(n)
    }

    /// Effective permissions on `doc_id` of every currently signed-in user.
    pub(crate) fn perms_of_connected(&self, doc_id: &str) -> HashMap<UserId, Permissions> {
        let users: HashSet<UserId> = self.authed_conns(None).into_iter().map(|c| c.user_id).collect();
        self.perms_of(doc_id, &users)
    }

    /// Effective permissions on `doc_id` of `users`.
    pub(crate) fn perms_of(&self, doc_id: &str, users: &HashSet<UserId>) -> HashMap<UserId, Permissions> {
        users
            .iter()
            .map(|u| {
                let p = self.vault.effective_permissions(doc_id, Some(u)).unwrap_or(Permissions::NONE);
                (u.clone(), p)
            })
            .collect()
    }

    /// `DocumentChanged` for each document of `before` (from `team_access_before`) to the
    /// connections of `users` only (whose access a team change altered): info when they can
    /// see it now, `None` (and their subscriptions dropped) when they lost it.
    pub(crate) fn announce_access(&self, before: &[DocAccess], users: &HashSet<UserId>, exclude_conn: Option<u64>) {
        for (doc_id, before) in before {
            self.broadcast_doc_changed_among(doc_id, before, Some(users), exclude_conn);
        }
    }

    /// Sends `DocumentChanged` to every connected user who can see the document now (with info
    /// computed for them) or could see it before (`info = None`: access lost / deleted).
    pub(crate) fn broadcast_doc_changed(
        &self,
        doc_id: &str,
        before: &HashMap<UserId, Permissions>,
        exclude_conn: Option<u64>,
    ) {
        self.broadcast_doc_changed_among(doc_id, before, None, exclude_conn);
    }

    /// [`Hub::broadcast_doc_changed`] limited to the connections of `only` when given (anonymous
    /// link viewers are then not told: a team change never alters public access).
    fn broadcast_doc_changed_among(
        &self,
        doc_id: &str,
        before: &HashMap<UserId, Permissions>,
        only: Option<&HashSet<UserId>>,
        exclude_conn: Option<u64>,
    ) {
        let mut targets = self.authed_conns(exclude_conn);
        if let Some(only) = only {
            targets.retain(|t| only.contains(&t.user_id));
        }
        let rec = self.vault.get_document(doc_id).ok().flatten();
        let mut per_user: HashMap<UserId, Option<Option<DocumentInfo>>> = HashMap::new();
        for t in &targets {
            if per_user.contains_key(&t.user_id) {
                continue;
            }
            let now = match &rec {
                Some(_) => self.vault.effective_permissions(doc_id, Some(&t.user_id)).unwrap_or(Permissions::NONE),
                None => Permissions::NONE,
            };
            let had = before.get(&t.user_id).copied().unwrap_or(Permissions::NONE);
            let decision = match &rec {
                // Team changes (`only`) tell just the users whose access changed.
                _ if only.is_some() && now == had => None,
                Some(r) if now.can_view() => Some(Some(self.doc_info(r, now))),
                _ if had.can_view() => Some(None),
                _ => None,
            };
            per_user.insert(t.user_id.clone(), decision);
        }
        for (user, decision) in &per_user {
            if let Some(None) = decision {
                self.drop_subscriptions(doc_id, Some(user));
            }
        }
        for t in targets {
            if let Some(Some(info)) = per_user.get(&t.user_id) {
                let _ = t.tx.send(event(SyncEvent::DocumentChanged { doc_id: doc_id.to_string(), info: info.clone() }));
            }
        }
        if only.is_some() {
            return;
        }
        // Anonymous link viewers: the info they may see, or `None` once the document is
        // no longer public (their subscription ends).
        let anon = self.anonymous_subscribers(doc_id, exclude_conn);
        if !anon.is_empty() {
            let info = anonymous_doc(self, doc_id).ok().map(|(rec, perms)| self.doc_info(&rec, perms));
            for (conn_id, tx) in anon {
                if info.is_none() {
                    self.unsubscribe(conn_id, &[doc_id.to_string()]);
                }
                let _ = tx.send(event(SyncEvent::DocumentChanged { doc_id: doc_id.to_string(), info: info.clone() }));
            }
        }
    }

    /// Sends `ev` to the subscribers of `doc_id` (except `exclude_conn`) who can still VIEW it;
    /// subscribers that lost access are unsubscribed.
    pub(crate) fn broadcast_to_subscribers(&self, doc_id: &str, exclude_conn: Option<u64>, ev: SyncEvent) {
        let targets = self.subscribers(doc_id, exclude_conn);
        let mut can_view: HashMap<UserId, bool> = HashMap::new();
        for t in &targets {
            if !can_view.contains_key(&t.user_id) {
                let ok = self
                    .vault
                    .effective_permissions(doc_id, Some(&t.user_id))
                    .map(|p| p.can_view())
                    .unwrap_or(false);
                can_view.insert(t.user_id.clone(), ok);
            }
        }
        for t in targets {
            if can_view.get(&t.user_id).copied().unwrap_or(false) {
                let _ = t.tx.send(event(ev.clone()));
            } else {
                self.unsubscribe(t.conn_id, &[doc_id.to_string()]);
            }
        }
        // Anonymous link viewers get ref moves only (never presence: names / emails of the
        // editors stay private), and only while the document is still public.
        if matches!(ev, SyncEvent::RefsChanged(_)) {
            let anon = self.anonymous_subscribers(doc_id, exclude_conn);
            if !anon.is_empty() {
                let public = anonymous_doc(self, doc_id).is_ok();
                for (conn_id, tx) in anon {
                    if public {
                        let _ = tx.send(event(ev.clone()));
                    } else {
                        self.unsubscribe(conn_id, &[doc_id.to_string()]);
                    }
                }
            }
        }
    }

    /// `TeamsChanged` to every connection of the given users (except `exclude_conn`).
    pub(crate) fn notify_teams_changed(&self, users: &[UserId], exclude_conn: Option<u64>) {
        let users: HashSet<&str> = users.iter().map(String::as_str).collect();
        for t in self.authed_conns(exclude_conn) {
            if users.contains(t.user_id.as_str()) {
                let _ = t.tx.send(event(SyncEvent::TeamsChanged));
            }
        }
    }
}
