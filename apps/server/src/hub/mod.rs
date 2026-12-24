//! Hub service: authoritative cloud store (accounts, teams, ACLs, documents, objects, refs),
//! speaking `ClientRequest::Sync` / `ServerResponse::Sync` (see `inventia_protocol::cloud` and
//! `docs/collaboration.md` sections 2, 4, 6). The hub never evaluates geometry.
//!
//! # Transport
//! Loopback peers may connect in plaintext (or TLS); every non-loopback peer must use TLS
//! (`inventia_protocol::transport::accept`; plaintext gets one error frame and is closed). The
//! certificate is the configured PEM pair (`[tls] cert_file` / `key_file`, e.g. Let's Encrypt
//! `fullchain.pem` / `privkey.pem`, read at start) or a self-signed pair generated once in the
//! hub data directory (nodes pin it on first use). See [`start_hub_with_tls`].
//!
//! # Threads
//! * one accept thread (`start_hub`),
//! * per connection: a reader thread (decodes frames, runs handlers) and a writer thread fed by
//!   an unbounded `mpsc` channel. Replies and events for a connection all go through that
//!   channel, so they are written in order and a slow socket never blocks other connections.
//!
//! # Locking
//! * [`Vault`] is internally synchronized (no hub-level lock around it).
//! * `Hub::registry` (connections, their user and subscriptions) is a **leaf** lock: it is never
//!   held while calling into the vault or doing socket I/O. Code snapshots what it needs
//!   (ids + channel senders), releases the lock, does vault work, then sends (an `mpsc` send never
//!   blocks).
//! * `Hub::tab_cache` is another independent leaf lock (never held together with `registry`).

pub mod admin;
mod avatar;
mod handlers;
mod notices;
#[cfg(test)]
mod tests;
pub mod throttle;

use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read as _};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};

use inventia_protocol::transport::{self, AcceptError, TlsFiles, TlsServer};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use inventia_protocol::cloud::{
    CLOUD_PROTOCOL_VERSION, DocId, ObjectHash, SyncErrorCode, SyncEvent, SyncReplyBody, SyncRequest,
    SyncRequestBody, SyncResponse, UserId, UserInfo,
};
use inventia_protocol::{
    ClientRequest, MAX_FRAME_BYTES, PRE_AUTH_MAX_FRAME_BYTES, ServerResponse, WireError, read_frame_limited, write_frame,
};
use inventia_vault::Vault;
use log::{error, info, warn};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct HubConfig {
    /// e.g. "0.0.0.0" for LAN / internet, "127.0.0.1" for this machine only.
    pub bind_addr: String,
    pub port: u16,
    /// Directory holding `hub.sqlite3`.
    pub data_dir: String,
    pub hub_name: String,
    /// Anyone who can reach the hub may create an account (the first account is admin).
    /// When false only the first account may self-register; admins add others.
    pub registration_open: bool,
    pub session_ttl_days: u32,
    /// Simultaneous connections (`[network] max_clients`; each costs two threads).
    pub max_clients: usize,
    /// Simultaneous connections per peer IP address (`[hub] max_clients_per_ip`). Loopback peers
    /// (this machine, e.g. the web gateway's account nodes) only count toward `max_clients`.
    pub max_clients_per_ip: usize,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0".into(),
            port: inventia_protocol::cloud::DEFAULT_HUB_PORT,
            data_dir: "./inventia_hub".into(),
            hub_name: "Inventia Hub".into(),
            registration_open: true,
            session_ttl_days: 30,
            max_clients: DEFAULT_MAX_CLIENTS,
            max_clients_per_ip: DEFAULT_MAX_CLIENTS_PER_IP,
        }
    }
}

/// Default of [`HubConfig::max_clients`].
pub const DEFAULT_MAX_CLIENTS: usize = 4096;
/// Default of [`HubConfig::max_clients_per_ip`].
pub const DEFAULT_MAX_CLIENTS_PER_IP: usize = 64;

/// Why [`ConnLimits::try_admit`] refused a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnRefusal {
    /// `max_clients` connections are open.
    Full,
    /// `max_clients_per_ip` connections from this address are open.
    PerIp,
}

impl ConnRefusal {
    /// Text of the `Error` frame the refused peer gets.
    pub fn message(self) -> &'static str {
        match self {
            ConnRefusal::Full => "the hub has too many connections; retry later",
            ConnRefusal::PerIp => "too many connections from your address; close some or retry later",
        }
    }
}

/// Connection caps of a hub: total and per peer IP (loopback exempt from the latter).
/// [`ConnLimits::try_admit`] hands out a [`ConnPermit`] that releases its slot when dropped.
pub struct ConnLimits {
    max_total: usize,
    max_per_ip: usize,
    /// (open connections, open connections per non-loopback IP).
    state: Mutex<(usize, HashMap<IpAddr, usize>)>,
}

/// One admitted connection; dropping it frees the slot.
pub struct ConnPermit {
    limits: Arc<ConnLimits>,
    ip: Option<IpAddr>,
}

impl ConnLimits {
    pub fn new(max_total: usize, max_per_ip: usize) -> Arc<Self> {
        Arc::new(Self { max_total, max_per_ip, state: Mutex::new((0, HashMap::new())) })
    }

    /// Admits a connection from `ip` (`None` = unknown address: only the total counts).
    pub fn try_admit(self: &Arc<Self>, ip: Option<IpAddr>) -> Result<ConnPermit, ConnRefusal> {
        let per_ip = ip.filter(|a| !a.is_loopback());
        let mut st = lock(&self.state);
        if st.0 >= self.max_total {
            return Err(ConnRefusal::Full);
        }
        if let Some(a) = per_ip {
            let n = st.1.entry(a).or_insert(0);
            if *n >= self.max_per_ip {
                return Err(ConnRefusal::PerIp);
            }
            *n += 1;
        }
        st.0 += 1;
        Ok(ConnPermit { limits: Arc::clone(self), ip: per_ip })
    }

    /// Open connections.
    pub fn active(&self) -> usize {
        lock(&self.state).0
    }
}

impl Drop for ConnPermit {
    fn drop(&mut self) {
        let mut st = lock(&self.limits.state);
        st.0 = st.0.saturating_sub(1);
        if let Some(a) = self.ip
            && let Some(n) = st.1.get_mut(&a)
        {
            *n -= 1;
            if *n == 0 {
                st.1.remove(&a);
            }
        }
    }
}

/// Running hub (accept loop on a background thread).
pub struct HubHandle {
    pub local_addr: SocketAddr,
    /// SHA-256 of the certificate served to TLS peers (what self-signed hubs get pinned by).
    pub tls_fingerprint: String,
    pub join: std::thread::JoinHandle<()>,
}

/// Time a fresh connection has to send `Hello`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// Idle connections (no frame at all, not even `Ping`) are closed after this.
const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// A peer that does not drain its socket for this long is disconnected.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// Refused peers being told why at once (each holds a short-lived thread); beyond this they are
/// dropped without a message.
const MAX_REFUSING: usize = 32;
/// Time a refused peer has for its TLS handshake / first bytes before it is dropped.
const REFUSAL_TIMEOUT: Duration = Duration::from_secs(5);
const HUB_ID_KEY: &str = "hub.hub_id";
/// Max commit hashes one connection may have uploaded without a ref update referencing them.
const MAX_PENDING_UPLOADS: usize = 1_000_000;

// Live public links: limits for connections without a session that `Subscribe`.
/// Documents one anonymous connection may follow at once.
pub(crate) const ANON_MAX_DOCS_PER_CONN: usize = 4;
/// Anonymous `Subscribe` requests one connection may make per minute.
pub(crate) const ANON_SUBSCRIBES_PER_MINUTE: u32 = 10;
/// Anonymous connections with at least one subscription, per peer IP address.
pub(crate) const ANON_MAX_LIVE_CONNS_PER_IP: usize = 4;
/// Anonymous connections with at least one subscription, in total.
pub(crate) const ANON_MAX_LIVE_CONNS: usize = 256;

/// Bind and start serving in the background with the self-signed certificate of the data
/// directory. Port 0 picks a free port (tests).
pub fn start_hub(config: HubConfig) -> std::io::Result<HubHandle> {
    start_hub_with_tls(config, &TlsFiles::default())
}

/// [`start_hub`] with a configured certificate / key (`tls`; unset = self-signed pair kept in
/// the data directory). Unreadable or invalid TLS files fail the start.
pub fn start_hub_with_tls(config: HubConfig, tls: &TlsFiles) -> std::io::Result<HubHandle> {
    start_hub_with_clock(config, tls, Arc::new(throttle::SystemClock))
}

/// [`start_hub_with_tls`] with the clock of the sign-in backoff and registration limits
/// ([`throttle::AuthThrottle`]); tests pass a [`throttle::FakeClock`].
pub fn start_hub_with_clock(config: HubConfig, tls: &TlsFiles, clock: Arc<dyn throttle::Clock>) -> std::io::Result<HubHandle> {
    let data_dir = std::path::PathBuf::from(&config.data_dir);
    std::fs::create_dir_all(&data_dir)?;
    let tls = TlsServer::load(tls, &data_dir, &["localhost", "inventia-hub"]).map_err(std::io::Error::other)?;
    info!("Hub TLS certificate {} (SHA-256 {})", tls.source(), tls.fingerprint());
    let tls_fingerprint = tls.fingerprint().to_string();
    let vault = Vault::open(&data_dir.join("hub.sqlite3"))
        .map_err(|e| std::io::Error::other(format!("cannot open hub vault: {e}")))?;
    let hub_id = match vault.kv_get(HUB_ID_KEY).map_err(std::io::Error::other)? {
        Some(id) if !id.is_empty() => id,
        _ => {
            let id = inventia_vault::random_id();
            vault.kv_set(HUB_ID_KEY, Some(&id)).map_err(std::io::Error::other)?;
            id
        }
    };

    if vault.server_admin_count().map_err(std::io::Error::other)? == 0 {
        warn!(
            "Hub has no server admin; create one on this machine with `inventia-server admin --data {} user create <email> --admin`",
            config.data_dir
        );
    }

    // Admin-tool notices queued before this start are stale (their changes are in the vault).
    let notices_after = vault.last_hub_notice_id().map_err(std::io::Error::other)?;

    let listener = TcpListener::bind((config.bind_addr.as_str(), config.port))?;
    let local_addr = listener.local_addr()?;
    info!("Hub '{}' ({hub_id}) listening on {local_addr}", config.hub_name);

    let limits = ConnLimits::new(config.max_clients.max(1), config.max_clients_per_ip.max(1));
    let hub = Arc::new(Hub {
        vault,
        config,
        hub_id,
        registry: Mutex::new(Registry::default()),
        tab_cache: Mutex::new(HashMap::new()),
        next_conn_id: AtomicU64::new(1),
        refusing: Arc::new(AtomicUsize::new(0)),
        tls,
        throttle: throttle::AuthThrottle::new(clock),
        recent_marks: Mutex::new(HashMap::new()),
        hash_gate: throttle::HashGate::new(throttle::HashGate::default_permits()),
    });

    notices::spawn_poller(Arc::clone(&hub), notices_after)?;

    let join = thread::Builder::new().name("hub-accept".into()).spawn(move || {
        for incoming in listener.incoming() {
            match incoming {
                Ok(stream) => {
                    let ip = stream.peer_addr().ok().map(|a| a.ip());
                    let permit = match limits.try_admit(ip) {
                        Ok(p) => p,
                        Err(why) => {
                            refuse_connection(&hub, stream, why);
                            continue;
                        }
                    };
                    let hub2 = Arc::clone(&hub);
                    let spawned = thread::Builder::new().name("hub-conn".into()).spawn(move || {
                        let _permit = permit;
                        handle_connection(&hub2, stream);
                    });
                    if let Err(e) = spawned {
                        error!("Hub: cannot spawn connection thread: {e}");
                    }
                }
                Err(e) => {
                    warn!("Hub: accept failed: {e}");
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    })?;

    Ok(HubHandle { local_addr, tls_fingerprint, join })
}

/// Tells a peer over a connection cap why it is refused: one `Error` frame after the
/// transport handshake (TLS or loopback plaintext, so the peer can read it), then close. Runs on
/// a short-lived thread; with [`MAX_REFUSING`] already busy the socket is just closed.
fn refuse_connection(hub: &Arc<Hub>, tcp: TcpStream, why: ConnRefusal) {
    let peer = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "?".into());
    warn!("Hub: refusing connection from {peer}: {}", why.message());
    if hub.refusing.fetch_add(1, Ordering::SeqCst) >= MAX_REFUSING {
        hub.refusing.fetch_sub(1, Ordering::SeqCst);
        let _ = tcp.shutdown(Shutdown::Both);
        return;
    }
    let hub2 = Arc::clone(hub);
    let refusing = Arc::clone(&hub.refusing);
    let spawned = thread::Builder::new().name("hub-refuse".into()).spawn(move || {
        let _ = tcp.set_read_timeout(Some(REFUSAL_TIMEOUT));
        let _ = tcp.set_write_timeout(Some(REFUSAL_TIMEOUT));
        let error = ServerResponse::Error { message: why.message().into() };
        match transport::accept(tcp, &hub2.tls) {
            Ok(mut s) => {
                let _ = s.set_write_timeout(Some(REFUSAL_TIMEOUT));
                let _ = write_frame(&mut s, &error);
                let _ = s.shutdown(Shutdown::Write);
                // Closing with the peer's own bytes unread resets the connection, and a reset
                // can discard the message before the peer reads it: wait for the peer to close.
                let _ = s.set_read_timeout(Some(REFUSAL_TIMEOUT));
                let deadline = Instant::now() + REFUSAL_TIMEOUT;
                let mut sink = [0u8; 4096];
                while Instant::now() < deadline && s.read(&mut sink).is_ok_and(|n| n > 0) {}
                let _ = s.shutdown(Shutdown::Both);
            }
            Err(AcceptError::PlaintextRefused(mut tcp)) => {
                let _ = write_frame(&mut tcp, &ServerResponse::Error { message: transport::PLAINTEXT_REFUSED_MESSAGE.into() });
                let _ = tcp.shutdown(Shutdown::Both);
            }
            Err(AcceptError::Io(_)) => {}
        }
        refusing.fetch_sub(1, Ordering::SeqCst);
    });
    if spawned.is_err() {
        hub.refusing.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Creates the hub's first server admin with a random temporary password, which the account
/// must change at its first sign-in (only on the hub machine, never over the
/// network). Refused when the hub already has a server admin (checked inside the vault's insert
/// transaction, so concurrent calls make exactly one). Returns the account and the temporary
/// password (show it once; it is not stored). `inventia-server admin user create <email> --admin`
/// uses it on a hub without an admin ([`admin`]).
pub fn create_first_admin(vault: &Vault, email: &str, display_name: &str) -> Result<(UserInfo, String), String> {
    let temporary = inventia_vault::random_id();
    match vault.create_first_admin(email, display_name, &temporary) {
        Ok(user) => {
            info!("Hub: created the first server admin {}", user.email);
            Ok((user, temporary))
        }
        Err(inventia_vault::VaultError::AlreadyExists(m)) => Err(format!("{m}; grant admin rights with `admin user admin grant` instead")),
        Err(e) => Err(e.to_string()),
    }
}

/// Blocking: start and join.
pub fn serve_hub(config: HubConfig) -> std::io::Result<()> {
    let h = start_hub(config)?;
    let _ = h.join.join();
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------------------------

pub(crate) struct ConnEntry {
    pub user_id: Option<UserId>,
    /// Peer IP address (per-IP caps of anonymous live links).
    pub ip: Option<IpAddr>,
    pub tx: mpsc::Sender<ServerResponse>,
    pub subs: HashSet<DocId>,
    /// Commit hashes this connection uploaded per document since its last accepted
    /// `UpdateRefs` of that document.
    pub uploads: HashMap<DocId, HashSet<ObjectHash>>,
}

#[derive(Default)]
pub(crate) struct Registry {
    pub conns: HashMap<u64, ConnEntry>,
}

pub(crate) struct Hub {
    pub vault: Vault,
    pub config: HubConfig,
    pub hub_id: String,
    /// Leaf lock: never held across vault calls or blocking I/O.
    registry: Mutex<Registry>,
    /// tree hash -> tab count (immutable key, so never stale). Leaf lock.
    pub tab_cache: Mutex<HashMap<String, u32>>,
    next_conn_id: AtomicU64,
    /// Threads currently telling refused peers why (`refuse_connection`).
    refusing: Arc<AtomicUsize>,
    /// Certificate served to TLS peers.
    tls: TlsServer,
    /// Sign-in backoff and registration rate.
    pub throttle: throttle::AuthThrottle,
    /// When an open document was last noted for an account's "Recent" list (`note_opened`).
    recent_marks: Mutex<HashMap<(UserId, DocId), std::time::Instant>>,
    /// Bounds concurrent password hashes.
    pub hash_gate: throttle::HashGate,
}

/// Snapshot of one connection used for routing events outside the registry lock.
pub(crate) struct ConnTarget {
    pub conn_id: u64,
    pub user_id: UserId,
    pub tx: mpsc::Sender<ServerResponse>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub(crate) fn event(ev: SyncEvent) -> ServerResponse {
    ServerResponse::Sync(SyncResponse::Event(ev))
}

impl Hub {
    pub(crate) fn registry(&self) -> MutexGuard<'_, Registry> {
        lock(&self.registry)
    }

    fn register_conn(&self, tx: mpsc::Sender<ServerResponse>, ip: Option<IpAddr>) -> u64 {
        let id = self.next_conn_id.fetch_add(1, Ordering::SeqCst);
        self.registry().conns.insert(id, ConnEntry { user_id: None, ip, tx, subs: HashSet::new(), uploads: HashMap::new() });
        id
    }

    /// Remember commits `conn_id` uploaded for `doc_id`. `false` when the connection already
    /// holds `MAX_PENDING_UPLOADS` unreferenced commit hashes.
    pub(crate) fn note_uploads(&self, conn_id: u64, doc_id: &str, commits: impl IntoIterator<Item = ObjectHash>) -> bool {
        let mut reg = self.registry();
        let Some(e) = reg.conns.get_mut(&conn_id) else { return false };
        let total: usize = e.uploads.values().map(HashSet::len).sum();
        let set = e.uploads.entry(doc_id.to_string()).or_default();
        let mut room = MAX_PENDING_UPLOADS.saturating_sub(total);
        for c in commits {
            if set.contains(&c) {
                continue;
            }
            if room == 0 {
                return false;
            }
            set.insert(c);
            room -= 1;
        }
        true
    }

    /// The first of `commits` that `conn_id` did not upload for `doc_id`.
    pub(crate) fn first_not_uploaded<'a>(&self, conn_id: u64, doc_id: &str, commits: &'a [ObjectHash]) -> Option<&'a ObjectHash> {
        let reg = self.registry();
        let set = reg.conns.get(&conn_id).and_then(|e| e.uploads.get(doc_id));
        commits.iter().find(|c| !set.is_some_and(|s| s.contains(*c)))
    }

    pub(crate) fn clear_uploads(&self, conn_id: u64, doc_id: &str) {
        if let Some(e) = self.registry().conns.get_mut(&conn_id) {
            e.uploads.remove(doc_id);
        }
    }

    fn unregister_conn(&self, conn_id: u64) {
        self.registry().conns.remove(&conn_id);
    }

    /// Binds (or unbinds) a user to a connection; subscriptions are dropped on identity change.
    pub(crate) fn set_conn_user(&self, conn_id: u64, user_id: Option<UserId>) {
        let mut reg = self.registry();
        if let Some(c) = reg.conns.get_mut(&conn_id) {
            if c.user_id != user_id {
                c.subs.clear();
            }
            c.user_id = user_id;
        }
    }

    /// User bound to a connection in the registry (`None`: anonymous, or signed out by
    /// [`Hub::sign_out_user`]).
    pub(crate) fn conn_user(&self, conn_id: u64) -> Option<UserId> {
        self.registry().conns.get(&conn_id).and_then(|c| c.user_id.clone())
    }

    /// Ends every live connection of `user_id` (except `keep_conn`): unbinds it (subscriptions
    /// dropped, no more events) and sends `SyncEvent::SignedOut { reason }`. Their next request is
    /// refused with `NotAuthenticated`. Call after deleting the user's sessions in the vault
    /// (password change / reset, revoke, account deletion). Returns how many were signed out.
    pub(crate) fn sign_out_user(&self, user_id: &str, keep_conn: Option<u64>, reason: &str) -> usize {
        let targets: Vec<mpsc::Sender<ServerResponse>> = {
            let mut reg = self.registry();
            reg.conns
                .iter_mut()
                .filter(|(id, c)| Some(**id) != keep_conn && c.user_id.as_deref() == Some(user_id))
                .map(|(_, c)| {
                    c.user_id = None;
                    c.subs.clear();
                    c.tx.clone()
                })
                .collect()
        };
        for tx in &targets {
            let _ = tx.send(event(SyncEvent::SignedOut { reason: reason.to_string() }));
        }
        if !targets.is_empty() {
            info!("Hub: signed out {} connection(s) of user {user_id}: {reason}", targets.len());
        }
        targets.len()
    }

    /// All authenticated connections, optionally excluding one.
    pub(crate) fn authed_conns(&self, exclude: Option<u64>) -> Vec<ConnTarget> {
        let reg = self.registry();
        reg.conns
            .iter()
            .filter(|(id, _)| Some(**id) != exclude)
            .filter_map(|(id, c)| {
                c.user_id.as_ref().map(|u| ConnTarget { conn_id: *id, user_id: u.clone(), tx: c.tx.clone() })
            })
            .collect()
    }

    /// Authenticated connections subscribed to `doc_id`, optionally excluding one.
    pub(crate) fn subscribers(&self, doc_id: &str, exclude: Option<u64>) -> Vec<ConnTarget> {
        let reg = self.registry();
        reg.conns
            .iter()
            .filter(|(id, c)| Some(**id) != exclude && c.subs.contains(doc_id))
            .filter_map(|(id, c)| {
                c.user_id.as_ref().map(|u| ConnTarget { conn_id: *id, user_id: u.clone(), tx: c.tx.clone() })
            })
            .collect()
    }

    /// Subscribes a signed-in connection to `doc_ids` (VIEW already checked). `false` (nothing
    /// subscribed) when the connection would follow more than `MAX_SUBSCRIPTIONS` documents.
    pub(crate) fn subscribe(&self, conn_id: u64, doc_ids: &[DocId]) -> bool {
        let mut reg = self.registry();
        let Some(c) = reg.conns.get_mut(&conn_id) else { return true };
        let new = doc_ids.iter().filter(|d| !c.subs.contains(*d)).collect::<HashSet<_>>().len();
        if c.subs.len() + new > handlers::MAX_SUBSCRIPTIONS {
            return false;
        }
        c.subs.extend(doc_ids.iter().cloned());
        true
    }

    /// Whether `conn_id` follows `doc_id` (presence senders must).
    pub(crate) fn is_subscribed(&self, conn_id: u64, doc_id: &str) -> bool {
        self.registry().conns.get(&conn_id).is_some_and(|c| c.subs.contains(doc_id))
    }

    /// Subscribes an anonymous connection (no session) to public documents the caller already
    /// checked. Refused (nothing subscribed) when the connection would follow more than
    /// [`ANON_MAX_DOCS_PER_CONN`] documents, or when it would become one more live anonymous
    /// connection beyond [`ANON_MAX_LIVE_CONNS_PER_IP`] for its IP or [`ANON_MAX_LIVE_CONNS`].
    pub(crate) fn subscribe_anonymous(&self, conn_id: u64, doc_ids: &[DocId]) -> Result<(), String> {
        let mut reg = self.registry();
        let Some(me) = reg.conns.get(&conn_id) else { return Err("connection closed".into()) };
        if me.user_id.is_some() {
            return Err("signed-in connection".into());
        }
        let ip = me.ip;
        let mut wanted: HashSet<&DocId> = me.subs.iter().collect();
        wanted.extend(doc_ids);
        if wanted.len() > ANON_MAX_DOCS_PER_CONN {
            return Err(format!("a link viewer may follow at most {ANON_MAX_DOCS_PER_CONN} documents per connection"));
        }
        if me.subs.is_empty() {
            let live = reg.conns.iter().filter(|(id, c)| **id != conn_id && c.user_id.is_none() && !c.subs.is_empty());
            let (mut total, mut same_ip) = (0usize, 0usize);
            for (_, c) in live {
                total += 1;
                if c.ip.is_some() && c.ip == ip {
                    same_ip += 1;
                }
            }
            if same_ip >= ANON_MAX_LIVE_CONNS_PER_IP {
                return Err(format!("at most {ANON_MAX_LIVE_CONNS_PER_IP} live link viewers per address; sign in or retry later"));
            }
            if total >= ANON_MAX_LIVE_CONNS {
                return Err("this hub follows too many anonymous link viewers; sign in or retry later".into());
            }
        }
        if let Some(c) = reg.conns.get_mut(&conn_id) {
            c.subs.extend(doc_ids.iter().cloned());
        }
        Ok(())
    }

    /// Anonymous connections (no session) subscribed to `doc_id`, optionally excluding one.
    pub(crate) fn anonymous_subscribers(&self, doc_id: &str, exclude: Option<u64>) -> Vec<(u64, mpsc::Sender<ServerResponse>)> {
        let reg = self.registry();
        reg.conns
            .iter()
            .filter(|(id, c)| Some(**id) != exclude && c.user_id.is_none() && c.subs.contains(doc_id))
            .map(|(id, c)| (*id, c.tx.clone()))
            .collect()
    }

    pub(crate) fn unsubscribe(&self, conn_id: u64, doc_ids: &[DocId]) {
        let mut reg = self.registry();
        if let Some(c) = reg.conns.get_mut(&conn_id) {
            for d in doc_ids {
                c.subs.remove(d);
            }
        }
    }

    /// Drop `doc_id` from every connection of `user_id` (lost access) or of everyone (`None`).
    pub(crate) fn drop_subscriptions(&self, doc_id: &str, user_id: Option<&str>) {
        let mut reg = self.registry();
        for c in reg.conns.values_mut() {
            if user_id.is_none() || c.user_id.as_deref() == user_id {
                c.subs.remove(doc_id);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------------------------

/// Per-connection state owned by the reader thread.
pub(crate) struct Conn {
    pub id: u64,
    pub peer: String,
    /// Peer IP address (sign-in backoff and registration limits).
    pub ip: Option<IpAddr>,
    pub hello_done: bool,
    pub user: Option<UserInfo>,
    pub token: Option<String>,
    pub failed_auth: u32,
    /// Anonymous `Subscribe` rate window: (window start, requests in it).
    pub anon_subscribes: (std::time::Instant, u32),
    pub tx: mpsc::Sender<ServerResponse>,
    /// Weight ([`reply_weight`]) of this connection's replies queued for the writer and not
    /// written yet (backpressure, see [`MAX_REPLY_BACKLOG`]).
    pub backlog: Arc<AtomicUsize>,
}

impl Conn {
    pub(crate) fn reply(&self, req_id: u64, body: SyncReplyBody) {
        let w = reply_weight(&body);
        self.backlog.fetch_add(w, Ordering::SeqCst);
        if self.tx.send(ServerResponse::Sync(SyncResponse::Reply { req_id, body })).is_err() {
            self.backlog.fetch_sub(w, Ordering::SeqCst);
        }
    }
}

/// Replies of one connection waiting for its socket before the hub reads its next request:
/// a peer that sends requests but never reads the answers stalls itself instead of
/// making the hub buffer reply after reply (up to `MAX_FETCH_BYTES` each) until it runs out of
/// memory. One reply may exceed it (the check is before each read).
pub(crate) const MAX_REPLY_BACKLOG: usize = 64 * 1024 * 1024;

/// Memory weight of a reply for [`MAX_REPLY_BACKLOG`]: object payloads plus a fixed overhead.
pub(crate) fn reply_weight(body: &SyncReplyBody) -> usize {
    const OVERHEAD: usize = 1024;
    match body {
        SyncReplyBody::Objects { objects, .. } | SyncReplyBody::Commits { objects, .. } => {
            objects.iter().map(|o| o.bytes.len() + o.hash.len() + 16).sum::<usize>() + OVERHEAD
        }
        _ => OVERHEAD,
    }
}

/// Waits until `backlog` is at most [`MAX_REPLY_BACKLOG`]. `false` when the writer ended or
/// the peer did not drain its replies within [`WRITE_TIMEOUT`] (close the connection).
fn wait_for_backlog(backlog: &AtomicUsize, writer: &thread::JoinHandle<()>) -> bool {
    let start = std::time::Instant::now();
    while backlog.load(Ordering::SeqCst) > MAX_REPLY_BACKLOG {
        if writer.is_finished() || start.elapsed() > WRITE_TIMEOUT {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
    true
}

/// Longest `node_id` a `Hello` may carry.
const MAX_NODE_ID_LEN: usize = 128;
/// Longest `node_name` (bytes) a `Hello` may carry.
const MAX_NODE_NAME_BYTES: usize = 256;

/// Why a `Hello`'s node identity is refused: `node_id` is 1..=128 characters of
/// `[A-Za-z0-9._:-]`, `node_name` 1..=256 bytes without control characters (both end up in logs).
fn node_identity_problem(node_id: &str, node_name: &str) -> Option<String> {
    let id_ok = !node_id.is_empty()
        && node_id.len() <= MAX_NODE_ID_LEN
        && node_id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'));
    if !id_ok {
        return Some(format!("invalid node id (1 to {MAX_NODE_ID_LEN} characters of A-Z a-z 0-9 . _ : -)"));
    }
    if node_name.trim().is_empty() || node_name.len() > MAX_NODE_NAME_BYTES || node_name.chars().any(char::is_control) {
        return Some(format!("invalid node name (1 to {MAX_NODE_NAME_BYTES} bytes, no control characters)"));
    }
    None
}

fn handle_connection(hub: &Arc<Hub>, tcp: TcpStream) {
    let peer_ip = tcp.peer_addr().ok().map(|a| a.ip());
    let peer = tcp.peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| "?".into());
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let stream = match transport::accept(tcp, &hub.tls) {
        Ok(s) => s,
        Err(AcceptError::PlaintextRefused(mut tcp)) => {
            warn!("Hub: refused plaintext connection from {peer}: non-loopback peers must use TLS");
            let _ = write_frame(&mut tcp, &ServerResponse::Error { message: transport::PLAINTEXT_REFUSED_MESSAGE.into() });
            let _ = tcp.shutdown(Shutdown::Both);
            return;
        }
        Err(AcceptError::Io(e)) => {
            info!("Hub: TLS handshake with {peer} failed: {e}");
            return;
        }
    };
    let mut write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            warn!("Hub: cannot clone stream of {peer}: {e}");
            return;
        }
    };
    let _ = write_stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let (tx, rx) = mpsc::channel::<ServerResponse>();
    let writer_peer = peer.clone();
    let backlog = Arc::new(AtomicUsize::new(0));
    let writer_backlog = Arc::clone(&backlog);
    let writer = thread::Builder::new().name("hub-writer".into()).spawn(move || {
        while let Ok(msg) = rx.recv() {
            let written = write_frame(&mut write_stream, &msg);
            if let ServerResponse::Sync(SyncResponse::Reply { body, .. }) = &msg {
                writer_backlog.fetch_sub(reply_weight(body), Ordering::SeqCst);
            }
            if let Err(e) = written {
                warn!("Hub: write to {writer_peer} failed: {e}");
                // Unblock the reader too: the connection is unusable.
                let _ = write_stream.shutdown(Shutdown::Both);
                break;
            }
        }
    });
    let writer = match writer {
        Ok(w) => w,
        Err(e) => {
            error!("Hub: cannot spawn writer thread: {e}");
            return;
        }
    };

    let conn_id = hub.register_conn(tx.clone(), peer_ip);
    info!("Hub: connection {conn_id} from {peer}");
    let mut conn = Conn {
        id: conn_id,
        peer: peer.clone(),
        ip: peer_ip,
        hello_done: false,
        user: None,
        token: None,
        failed_auth: 0,
        anon_subscribes: (std::time::Instant::now(), 0),
        tx,
        backlog,
    };
    let mut reader = stream;

    loop {
        if !wait_for_backlog(&conn.backlog, &writer) {
            warn!("Hub: connection {conn_id} ({peer}) does not read its replies; closing");
            break;
        }
        // Until the connection signs in, frames are capped small: a 4-byte header must not
        // make an anonymous peer cost the hub memory or a reader thread.
        let max_frame = if conn.user.is_some() { MAX_FRAME_BYTES } else { PRE_AUTH_MAX_FRAME_BYTES };
        let req: ClientRequest = match read_frame_limited(&mut reader, max_frame) {
            Ok(r) => r,
            Err(WireError::Io(e)) => {
                match e.kind() {
                    ErrorKind::WouldBlock | ErrorKind::TimedOut => {
                        info!("Hub: connection {conn_id} ({peer}) timed out");
                    }
                    ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe => {
                        info!("Hub: connection {conn_id} ({peer}) closed");
                    }
                    _ => warn!("Hub: read error on connection {conn_id} ({peer}): {e}"),
                }
                break;
            }
            Err(e) => {
                warn!("Hub: bad frame from connection {conn_id} ({peer}): {e}");
                let _ = conn.tx.send(ServerResponse::Error { message: format!("malformed frame: {e}") });
                break;
            }
        };

        let sync_req: SyncRequest = match req {
            ClientRequest::Sync(r) => r,
            _ => {
                let _ = conn.tx.send(ServerResponse::Error {
                    message: "This address is a hub, not a node. Start the client without an address (it runs \
                              its own node), then add this hub under Servers & accounts."
                        .into(),
                });
                break;
            }
        };

        if conn.hello_done {
            // The handshake happens once; a later Hello would skip the version check.
            if matches!(sync_req.body, SyncRequestBody::Hello { .. }) {
                warn!("Hub: connection {conn_id} ({peer}) sent a second Hello; closing");
                conn.reply(
                    sync_req.req_id,
                    SyncReplyBody::Error {
                        code: SyncErrorCode::ProtocolMismatch,
                        message: "Hello was already received on this connection".into(),
                    },
                );
                break;
            }
        } else {
            match &sync_req.body {
                SyncRequestBody::Hello { protocol_version, node_id, node_name }
                    if *protocol_version == CLOUD_PROTOCOL_VERSION =>
                {
                    if let Some(problem) = node_identity_problem(node_id, node_name) {
                        warn!("Hub: connection {conn_id} ({peer}) refused: {problem}");
                        conn.reply(
                            sync_req.req_id,
                            SyncReplyBody::Error { code: SyncErrorCode::ProtocolMismatch, message: problem },
                        );
                        break;
                    }
                    // Validated (no control characters), still logged escaped.
                    info!("Hub: connection {conn_id} is node {node_name:?} ({node_id})");
                    conn.hello_done = true;
                    let _ = reader.set_read_timeout(Some(IDLE_TIMEOUT));
                }
                SyncRequestBody::Hello { protocol_version, .. } => {
                    conn.reply(
                        sync_req.req_id,
                        SyncReplyBody::Error {
                            code: SyncErrorCode::ProtocolMismatch,
                            message: format!(
                                "hub speaks cloud protocol {CLOUD_PROTOCOL_VERSION}, node speaks {protocol_version}"
                            ),
                        },
                    );
                    break;
                }
                _ => {
                    conn.reply(
                        sync_req.req_id,
                        SyncReplyBody::Error {
                            code: SyncErrorCode::ProtocolMismatch,
                            message: "first message must be Hello".into(),
                        },
                    );
                    break;
                }
            }
        }

        // Handlers must never take down the hub: a panic (bug, or an unimplemented vault
        // method) only closes this connection.
        let req_id = sync_req.req_id;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handlers::handle_request(hub, &mut conn, sync_req)
        }));
        if outcome.is_err() {
            error!("Hub: handler panicked on connection {conn_id} ({peer})");
            conn.reply(
                req_id,
                SyncReplyBody::Error { code: SyncErrorCode::Internal, message: "internal hub error".into() },
            );
            break;
        }
    }

    // Cleanup: drop registry entry (its sender clone) and ours so the writer drains and exits.
    hub.unregister_conn(conn_id);
    let Conn { tx, .. } = conn;
    drop(tx);
    let _ = writer.join();
    let _ = reader.shutdown(Shutdown::Both);
    info!("Hub: connection {conn_id} ({peer}) cleaned up");
}
