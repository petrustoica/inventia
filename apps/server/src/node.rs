//! The local **node**: TCP front-end for desktop clients, registry of document sessions, vault
//! storage, cross-document resolver and the hub sync manager.
//!
//! Threading / lock order (never violated):
//!   registry (`sessions`) -> session (`DocSession`) ; `conns` and sync-internal locks are leaves.
//! * The registry lock is only held for map lookups/inserts (sessions are built and rebuilt
//!   outside it).
//! * No network I/O while a session lock is held (hub fetches happen before locking; misses
//!   inside rebuilds become background fetches).
//! * Cross-session work (reloads after sync, reference updates) runs on the node event thread,
//!   which locks one session at a time.
//!
//! Binding: the node listens on `ServerConfig::bind_addr:port`, `127.0.0.1:7878`
//! by default (desktop clients, auto-spawned, plaintext). A non-loopback bind needs
//! `ServerConfig::allow_remote` + `remote_hub`, else `start_node` refuses to start; a failed bind
//! is an error (no fallback). Loopback clients act as the node's user. Every non-loopback client
//! must use TLS (`transport::accept`, plaintext refused with one error frame; node certificate =
//! `ServerConfig::tls` files or a self-signed pair in the data directory, pinned on first use)
//! and then sign in with an account of `remote_hub` (`remote_clients::AccountHost`, shared with
//! the web gateway): it runs as that account on that account's node, never as the node's user.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use inventia_kernel::{CadKernel, OcctKernel};
use inventia_protocol::cloud::{
    CloudRequest, CloudResponse, CommitKind, DocFilter, DocId, DocOwner, DocScope, DocSyncState, DocumentInfo, DocumentLink,
    DocumentOutline, DocumentState, ExternalDocRef, LOCAL_REMOTE_ID, MergeItemKey, MergeSide, OpenTarget, Permissions,
    PresenceInfo, RefOp, RemoteId, SyncErrorCode, SyncReplyBody, SyncRequestBody, VersionInfo, VersionRef,
};
use inventia_protocol::transport::{self, AcceptError, ClientTls, NetStream, PinStore, TlsServer};
use inventia_protocol::{
    ClientRequest, CustomScriptManifest, FeatureNode, HistoryEntry, MAX_FRAME_BYTES, MaterialRequest, PartMaterial, ServerResponse, StudioTabId, WireError,
    read_frame_limited, write_frame,
};
use inventia_vault::{CommitMeta, DocRecord, Vault, merge_states, preview_merge};
use log::{info, warn};

use crate::mesh_ledger::MeshLedger;
use crate::remote_clients::{AccountHost, AccountHostConfig};
use crate::clients::{CollabHub, WorkKind};
use crate::session::{Busy, DocSession, Session, SessionKey, TargetKey};
use crate::sync::{REQUEST_TIMEOUT, SyncManager, SyncNotice};
use crate::xref::Resolver;
use crate::{ServerConfig, ServerEngine, util};

type SessionRef = Arc<Session>;

/// A document that opens faster than this is shown complete at once.
const OPEN_PATIENCE: Duration = Duration::from_millis(800);
/// Longest wait for a running computation before the last known state is shown instead.
const VIEW_PATIENCE: Duration = Duration::from_millis(150);
const REPORT_EVERY: Duration = Duration::from_millis(500);
/// Requests slower than this are written to the log.
const SLOW_REQUEST: Duration = Duration::from_millis(250);

/// Closed documents whose computed geometry is kept.
const WARM_DOCUMENTS: usize = 3;
const PRESENCE_INTERVAL: Duration = Duration::from_millis(50);
const PRESENCE_EXPIRY_MS: i64 = 30_000;
/// Certificate pins of self-signed hubs (TOFU), in the node data directory.
pub const HUB_PINS_FILE: &str = "known_hubs.json";

/// Identity used for local-only documents and when not signed in to a hub.
pub fn local_profile_email() -> String {
    std::env::var("INVENTIA_USER_EMAIL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(inventia_protocol::scene::default_user_email)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub enum NodeEvent {
    Sync(SyncNotice),
    /// Refs of `doc` changed locally (commit, branch, version, merge). `origin` = session that
    /// already refreshed itself.
    DocRefsChanged { doc: DocId, origin: Option<SessionKey> },
    /// A simulation worker of this session reported progress or finished: poll + broadcast.
    Simulation(SessionKey),
    /// A client left while the document was computed: tidy up behind it.
    Left(SessionKey),
}

struct ConnEntry {
    tx: mpsc::Sender<ServerResponse>,
    key: Option<SessionKey>,
}

pub struct Node {
    me: Weak<Node>,
    pub config: ServerConfig,
    pub vault: Arc<Vault>,
    pub resolver: Arc<Resolver>,
    pub sync: Arc<SyncManager>,
    pub node_id: String,
    sessions: Mutex<HashMap<SessionKey, SessionRef>>,
    /// Computed geometry of the documents closed last (newest at the end), so that opening one
    /// again does not compute it again.
    warm: Mutex<Vec<(String, crate::Kernels)>>,
    conns: Mutex<HashMap<u64, ConnEntry>>,
    next_client_id: AtomicU64,
    events: Mutex<Option<mpsc::Sender<NodeEvent>>>,
    local_hub: Mutex<Option<std::process::Child>>,
    kernel_version: String,
    stop: AtomicBool,
    /// Certificate served to TLS clients (every non-loopback client); `None` for a node
    /// without a listener (account node of a remote client).
    tls: Option<TlsServer>,
    /// Open client connections of the listener (after the transport handshake).
    open_conns: AtomicUsize,
    /// Connection threads now running and ever started, counted before the handshake so a
    /// client that has not sent anything yet counts too ([`NodeHandle::wait_until_unused`]).
    live_conns: AtomicUsize,
    total_conns: AtomicU64,
}

pub struct NodeHandle {
    pub local_addr: SocketAddr,
    pub node: Arc<Node>,
    /// Account nodes of signed-in remote clients (`ServerConfig::allow_remote`).
    remote: Option<Arc<AccountHost>>,
    accept: Option<thread::JoinHandle<()>>,
}

impl NodeHandle {
    /// Block until the accept loop ends.
    pub fn join(mut self) {
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }

    /// Stop accepting connections and stop sync workers (existing connections finish; remote
    /// clients are disconnected).
    pub fn shutdown(&self) {
        self.node.stop();
        if let Some(r) = &self.remote {
            r.shutdown();
        }
        let _ = TcpStream::connect_timeout(&loopback_of(self.local_addr), Duration::from_secs(1));
    }

    /// Block until nobody uses the node: no connection for `grace` after the last one closed, or
    /// for `first_client` when none ever came. A hub started with `StartLocalHub` counts as
    /// use, since others may be connected to it.
    pub fn wait_until_unused(&self, first_client: Duration, grace: Duration) {
        let mut idle_since = Instant::now();
        let mut seen = 0;
        loop {
            let total = self.node.total_conns.load(Ordering::SeqCst);
            if total != seen || self.node.live_conns.load(Ordering::SeqCst) > 0 || self.node.hosts_hub() {
                seen = total;
                idle_since = Instant::now();
            }
            if idle_since.elapsed() >= if seen == 0 { first_client } else { grace } {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Hub accounts of remote clients whose account node is running (0 without `allow_remote`).
    pub fn remote_account_count(&self) -> usize {
        self.remote.as_ref().map_or(0, |r| r.account_count())
    }
}

/// `true` when `bind_addr` only accepts connections from this machine.
pub fn is_loopback_bind(bind_addr: &str) -> bool {
    match bind_addr.trim().trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => bind_addr.trim().eq_ignore_ascii_case("localhost"),
    }
}

/// Why `config` may not start: a non-loopback bind without `allow_remote`, or
/// `allow_remote` without `remote_hub`.
pub fn exposure_error(config: &ServerConfig) -> Option<String> {
    if !config.allow_remote && !is_loopback_bind(&config.bind_addr) {
        return Some(format!(
            "binding {} would let other machines use this node: start it with --allow-remote --remote-hub <hub host:port> \
             (remote clients then sign in with an account of that hub) or bind 127.0.0.1",
            config.bind_addr
        ));
    }
    if config.allow_remote && config.remote_hub.as_deref().is_none_or(|h| h.trim().is_empty()) {
        return Some("--allow-remote needs --remote-hub <hub host:port>: remote clients sign in with an account of that hub".into());
    }
    None
}

fn loopback_of(addr: SocketAddr) -> SocketAddr {
    if addr.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], addr.port()))
    } else {
        addr
    }
}

/// Open the vault, start sync workers and the accept loop.
pub fn start_node(config: ServerConfig) -> std::io::Result<NodeHandle> {
    if let Some(e) = exposure_error(&config) {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, e));
    }
    let data_dir = config.resolved_data_dir();
    std::fs::create_dir_all(&data_dir)?;
    let tls = TlsServer::load(&config.tls, &data_dir, &["localhost", "inventia-node"]).map_err(std::io::Error::other)?;
    info!("Node TLS certificate {} (SHA-256 {})", tls.source(), tls.fingerprint());
    let hub_pins = PinStore::open(data_dir.join(HUB_PINS_FILE)).map_err(std::io::Error::other)?;
    let hub_tls = ClientTls::webpki_or_pinned(hub_pins);
    let addr = config.socket_addr_string();
    // No fallback address: a node that cannot listen where it was told to must not start.
    let listener = TcpListener::bind(&addr).map_err(|e| std::io::Error::new(e.kind(), format!("cannot listen on {addr}: {e}")))?;
    let local_addr = listener.local_addr()?;
    let node = Node::open(config.clone(), Some(tls), hub_tls.clone())?;
    let vault_path = data_dir.join("node.sqlite3");
    let remote = match (&config.allow_remote, &config.remote_hub) {
        (true, Some(hub)) => Some(AccountHost::start(AccountHostConfig {
            hub_address: hub.trim().to_string(),
            hub_name: "Hub".into(),
            accounts_dir: data_dir.join("remote-accounts"),
            node_name: format!("{} (remote client)", config.node_name),
            location: "Remote clients".into(),
            max_clients: config.max_clients,
            hub_tls,
            clock: Arc::new(crate::hub::throttle::SystemClock),
            pre_auth_deadline: crate::remote_clients::PRE_AUTH_DEADLINE,
        })?),
        _ => None,
    };
    info!(
        "inventia-server node listening on {local_addr} [{}] ({}) vault {}",
        config.node_name,
        node.kernel_version,
        vault_path.display()
    );
    if let Some(hub) = config.remote_hub.as_deref().filter(|_| remote.is_some()) {
        info!("Remote clients allowed: TLS + sign-in with an account of hub {hub} (Python scripts and STEP file imports disabled)");
    }
    let accept_node = Arc::clone(&node);
    let accept_remote = remote.clone();
    let accept = thread::Builder::new().name("node-accept".into()).spawn(move || {
        for incoming in listener.incoming() {
            if accept_node.stop.load(Ordering::SeqCst) {
                break;
            }
            match incoming {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    // A client on another machine needs a pre-auth slot before it gets a
                    // thread (bounded per address and in total); loopback clients are this
                    // computer's user.
                    let loopback = stream.peer_addr().is_ok_and(|a| a.ip().is_loopback());
                    let permit = match &accept_remote {
                        Some(host) if !loopback => match host.admit(&stream) {
                            Some(p) => Some(p),
                            None => continue,
                        },
                        _ => None,
                    };
                    let n = Arc::clone(&accept_node);
                    let r = accept_remote.clone();
                    let _ = thread::Builder::new()
                        .name("node-client".into())
                        .spawn(move || handle_connection(&n, r.as_deref(), stream, permit));
                }
                Err(err) => warn!("Accept error: {err}"),
            }
        }
    })?;
    Ok(NodeHandle { local_addr, node, remote, accept: Some(accept) })
}

impl Node {
    /// Open the vault and start the event thread and sync workers, without a listener. `tls`
    /// is the certificate served to TLS clients (`None`: the node never accepts TCP clients,
    /// e.g. a web gateway account node); `hub_tls` verifies its hubs.
    pub fn open(config: ServerConfig, tls: Option<TlsServer>, hub_tls: ClientTls) -> std::io::Result<Arc<Node>> {
        let data_dir = config.resolved_data_dir();
        std::fs::create_dir_all(&data_dir)?;
        let vault_path = data_dir.join("node.sqlite3");
        let vault = Arc::new(
            Vault::open(&vault_path).map_err(|e| std::io::Error::other(format!("opening vault {}: {e}", vault_path.display())))?,
        );
        let node_id = match vault.kv_get("node_id").ok().flatten() {
            Some(id) => id,
            None => {
                let id = inventia_vault::random_id();
                let _ = vault.kv_set("node_id", Some(&id));
                id
            }
        };
        let trusted = vault.kv_get(TRUSTED_SCRIPTS_KEY).ok().flatten().unwrap_or_default();
        inventia_script::runner::trust_hashes(trusted.lines().map(str::to_string));
        let resolver = Arc::new(Resolver::new(Arc::clone(&vault)));
        let sync = SyncManager::new(Arc::clone(&vault), node_id.clone(), config.node_name.clone(), hub_tls);
        let kernel_version = OcctKernel::default().version();
        let node = Arc::new_cyclic(|me| Node {
            me: Weak::clone(me),
            config: config.clone(),
            vault,
            resolver,
            sync,
            node_id,
            sessions: Mutex::new(HashMap::new()),
            warm: Mutex::new(Vec::new()),
            conns: Mutex::new(HashMap::new()),
            next_client_id: AtomicU64::new(1),
            events: Mutex::new(None),
            local_hub: Mutex::new(None),
            kernel_version,
            stop: AtomicBool::new(false),
            tls,
            open_conns: AtomicUsize::new(0),
            live_conns: AtomicUsize::new(0),
            total_conns: AtomicU64::new(0),
        });

        // Event thread (+ forwarder for sync notices).
        let (ev_tx, ev_rx) = mpsc::channel::<NodeEvent>();
        *lock(&node.events) = Some(ev_tx.clone());
        let (sn_tx, sn_rx) = mpsc::channel::<SyncNotice>();
        node.sync.set_notifier(sn_tx);
        {
            let fwd = ev_tx.clone();
            thread::Builder::new().name("node-sync-notices".into()).spawn(move || {
                while let Ok(n) = sn_rx.recv() {
                    if fwd.send(NodeEvent::Sync(n)).is_err() {
                        break;
                    }
                }
            })?;
        }
        {
            let weak = Arc::downgrade(&node);
            thread::Builder::new().name("node-events".into()).spawn(move || {
                let mut last_tick = Instant::now();
                // Events for documents that are being computed, in order.
                let mut waiting: Vec<NodeEvent> = Vec::new();
                loop {
                    let ev = ev_rx.recv_timeout(Duration::from_millis(if waiting.is_empty() { 5000 } else { 200 }));
                    let Some(node) = weak.upgrade() else { break };
                    if node.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    match ev {
                        Ok(ev) => waiting.push(ev),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    for ev in std::mem::take(&mut waiting) {
                        if node.concerns_busy(&ev) {
                            waiting.push(ev);
                            continue;
                        }
                        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| node.process_event(ev)));
                        if r.is_err() {
                            warn!("Node event handler panicked (isolated)");
                        }
                    }
                    if last_tick.elapsed() > Duration::from_secs(30) {
                        last_tick = Instant::now();
                        node.sweep();
                    }
                }
            })?;
            let weak = Arc::downgrade(&node);
            thread::Builder::new().name("node-progress".into()).spawn(move || {
                loop {
                    thread::sleep(REPORT_EVERY);
                    let Some(node) = weak.upgrade() else { break };
                    if node.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let hubs: Vec<Arc<CollabHub>> = lock(&node.sessions).values().map(|s| Arc::clone(&s.hub)).collect();
                    hubs.iter().for_each(|h| h.report());
                }
            })?;
        }
        {
            let weak_sync = Arc::downgrade(&node.sync);
            node.resolver.set_background_fetcher(Arc::new(move |doc: &str, commit: &str| {
                if let Some(s) = weak_sync.upgrade() {
                    s.fetch_background(doc, commit);
                }
            }));
            let weak_sync = Arc::downgrade(&node.sync);
            node.resolver.set_permission_source(Arc::new(move |rec: &DocRecord| {
                weak_sync.upgrade().map_or(Permissions::NONE, |s| s.permissions_of(rec))
            }));
        }
        node.sync.start();
        Ok(node)
    }

    /// Stop sync workers (and a hub this node started); existing connections end on their
    /// next request.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.sync.shutdown();
        if let Some(child) = lock(&self.local_hub).as_mut() {
            let _ = child.kill();
        }
    }
}

/// Per-connection state.
pub struct Conn {
    pub id: u64,
    tx: mpsc::Sender<ServerResponse>,
    session: Option<SessionRef>,
    key: Option<SessionKey>,
    shared: Arc<ConnShared>,
    active_tab_id: u64,
    last_presence: Instant,
    /// See `ClientRequest::Introduce`.
    agent: Arc<AtomicBool>,
    /// Mesh hashes already written to this client (shared with the writer thread).
    ledger: Arc<Mutex<MeshLedger>>,
    /// Web gateway connection (see `ServeOptions::web`).
    /// Remote client (web gateway tab or LAN client of an `allow_remote` node, on its account
    /// node): `remote_refusal` / `remote_cloud_refusal` apply.
    remote: bool,
}

/// What the thread that receives a client's requests and the one that carries them out share.
#[derive(Default)]
struct ConnShared {
    hub: Mutex<Option<Arc<CollabHub>>>,
    /// Tab changes not carried out yet: older states are not worth sending.
    tab_changes: AtomicUsize,
    /// The client opened something else (or is gone): edits it already sent are still carried
    /// out, but it is told nothing more about them.
    left: AtomicBool,
}

impl Conn {
    fn send(&self, r: ServerResponse) -> bool {
        self.shared.left.load(Ordering::SeqCst) || self.tx.send(r).is_ok()
    }
    fn cloud(&self, r: CloudResponse) -> bool {
        self.send(ServerResponse::Cloud(r))
    }
    fn error(&self, message: impl Into<String>) -> bool {
        self.send(ServerResponse::Error { message: message.into() })
    }
}

/// One tab change was carried out.
struct CountDown(Arc<ConnShared>);

impl Drop for CountDown {
    fn drop(&mut self) {
        let _ = self.0.tab_changes.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)));
    }
}

/// Vault `kv` entry with the hashes of the scripts the user trusts, one per line.
const TRUSTED_SCRIPTS_KEY: &str = "trusted_scripts";
/// Vault `kv` entry with the user's own materials (JSON list).
const MATERIALS_KEY: &str = "materials";
const MAX_MATERIALS: usize = 500;

fn is_mutating(req: &ClientRequest) -> bool {
    !matches!(
        req,
        ClientRequest::Ping
            | ClientRequest::GetSnapshot
            | ClientRequest::SelectTab { .. }
            | ClientRequest::SetPreviewFeature { .. }
            | ClientRequest::ExportStep { .. }
            | ClientRequest::ExportSelectedStep { .. }
            | ClientRequest::ExportFaceDxf { .. }
            | ClientRequest::ExportDrawing { .. }
            | ClientRequest::InspectBodies { .. }
            | ClientRequest::RequestPeersList
            | ClientRequest::Materials(_)
            | ClientRequest::Introduce { .. }
            | ClientRequest::SpectatePeer { .. }
            | ClientRequest::SendViewportState { .. }
            | ClientRequest::SetRollback { .. }
            | ClientRequest::Cloud(_)
            | ClientRequest::Sync(_)
            | ClientRequest::RequestMeshes { .. }
            | ClientRequest::TrustScript { .. }
            | ClientRequest::CancelWork
    )
}

/// The kind of a request for the log (never what is in it).
fn request_name(req: &ClientRequest) -> String {
    match req {
        ClientRequest::UpsertFeature { feature } => format!("UpsertFeature.{}", variant_name(feature)),
        ClientRequest::SetPreviewFeature { feature: Some(feature) } => format!("Preview.{}", variant_name(feature)),
        ClientRequest::Cloud(c) => format!("Cloud.{}", variant_name(c)),
        _ => variant_name(req),
    }
}

fn variant_name(v: &impl std::fmt::Debug) -> String {
    struct Name(String);
    impl std::fmt::Write for Name {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let end = s.find(|c: char| !c.is_ascii_alphanumeric());
            self.0.push_str(&s[..end.unwrap_or(s.len())]);
            // Stops at the first field.
            if end.is_some() { Err(std::fmt::Error) } else { Ok(()) }
        }
    }
    let mut n = Name(String::new());
    let _ = std::fmt::write(&mut n, format_args!("{v:?}"));
    n.0
}

/// Merge `next` into `cur` when it supersedes it (latest-wins backpressure for a slow client):
/// consecutive pose frames of one tab merge per instance, a snapshot replaces a queued
/// snapshot. Returns `next` back when it cannot be merged.
fn coalesce(cur: &mut ServerResponse, next: ServerResponse) -> Option<ServerResponse> {
    match (cur, next) {
        (
            ServerResponse::InstancePosesUpdated { epoch, tab_id, poses },
            ServerResponse::InstancePosesUpdated { epoch: e2, tab_id: t2, poses: p2 },
        ) if *tab_id == t2 => {
            *epoch = e2;
            for p in p2 {
                match poses.iter_mut().find(|x| x.0 == p.0) {
                    Some(x) => *x = p,
                    None => poses.push(p),
                }
            }
            None
        }
        (cur @ ServerResponse::Snapshot(_), next @ ServerResponse::Snapshot(_)) | (cur @ ServerResponse::Progress(_), next @ ServerResponse::Progress(_)) => {
            *cur = next;
            None
        }
        (_, next) => Some(next),
    }
}

/// Body of a connection writer thread: de-duplicates meshes per connection (see
/// `mesh_ledger`) and writes frames until the channel closes or the socket fails. Frames that
/// queued up behind a slow socket are coalesced first (see [`coalesce`]).
pub fn run_conn_writer<W: std::io::Write>(rx: mpsc::Receiver<ServerResponse>, ws: &mut W, ledger: &Mutex<MeshLedger>) {
    run_conn_writer_with(rx, ledger, |msg| write_frame(ws, msg));
}

/// [`run_conn_writer`] with any frame sink (`send` writes one response).
pub(crate) fn run_conn_writer_with(
    rx: mpsc::Receiver<ServerResponse>,
    ledger: &Mutex<MeshLedger>,
    mut send: impl FnMut(&ServerResponse) -> Result<(), WireError>,
) {
    let mut pending: Option<ServerResponse> = None;
    loop {
        let mut msg = match pending.take() {
            Some(m) => m,
            None => match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            },
        };
        while let Ok(next) = rx.try_recv() {
            if let Some(unmerged) = coalesce(&mut msg, next) {
                pending = Some(unmerged);
                break;
            }
        }
        lock(ledger).prepare(&mut msg);
        if let Err(e) = send(&msg) {
            warn!("Client write error: {e}");
            break;
        }
    }
}

/// [assembly drag] Requests that change the engine without creating a history commit.
/// Broadcast but never committed: drag frames, and simulation runs / stops / meshing (results,
/// mesh preview and run status are runtime state). `DetectSimulationContacts` is NOT transient:
/// it edits the study (like the "Detect Contacts" mutation a run records) and is committed.
fn is_transient(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::DragAssemblyInstances { commit: false, .. }
            | ClientRequest::RunSimulation
            | ClientRequest::CancelSimulation { .. }
            | ClientRequest::MeshSimulation { .. }
    )
}

/// Why a remote client (web gateway tab, LAN client) may not send `req`:
/// requests that read or write server file paths or run Python on the server. `None` = allowed.
fn remote_refusal(req: &ClientRequest) -> Option<&'static str> {
    const FILES: &str = "STEP imports read files on the server and are not available to remote clients";
    const SCRIPTS: &str = "Python custom features do not run for remote clients";
    let feature_refusal = |f: &FeatureNode| match f {
        FeatureNode::CustomScript(_) => Some(SCRIPTS),
        FeatureNode::ImportStep(_) => Some(FILES),
        _ => None,
    };
    match req {
        ClientRequest::ImportStep { .. } => Some(FILES),
        ClientRequest::RegisterCustomScript { .. } | ClientRequest::TrustScript { .. } => Some(SCRIPTS),
        ClientRequest::UpsertFeature { feature } => feature_refusal(feature),
        ClientRequest::SetPreviewFeature { feature: Some(feature) } => feature_refusal(feature),
        _ => None,
    }
}

/// Why a remote client may not send cloud request `req`: its account node has
/// exactly one remote (the hub it signed in with) and one account (the one that hub verified),
/// and no local documents. `None` = allowed.
fn remote_cloud_refusal(req: &CloudRequest) -> Option<&'static str> {
    const LOCAL: &str = "Documents of remote clients live on the server's hub; local documents are not available";
    match req {
        CloudRequest::AddRemote { .. } | CloudRequest::RemoveRemote { .. } => {
            Some("A remote connection serves one hub; its server list cannot be changed")
        }
        CloudRequest::Register { .. } | CloudRequest::Login { .. } | CloudRequest::Logout { .. } => {
            Some("Sign in and out in your client; a remote connection cannot switch accounts")
        }
        CloudRequest::StartLocalHub { .. } | CloudRequest::StopLocalHub => Some("Hosting a server is not available to remote clients"),
        CloudRequest::CreateDocument { remote_id, .. } | CloudRequest::CopyDocument { remote_id, .. }
            if remote_id == LOCAL_REMOTE_ID =>
        {
            Some(LOCAL)
        }
        CloudRequest::MoveDocumentToRemote { .. } => Some(LOCAL),
        _ => None,
    }
}

fn is_export(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::ExportStep { .. }
            | ClientRequest::ExportSelectedStep { .. }
            | ClientRequest::ExportFaceDxf { .. }
            | ClientRequest::ExportDrawing { .. }
    )
}

/// A place for one export of a remote client: a fresh folder under the system's temp folder,
/// removed with everything in it when dropped. The client's path only names the file.
struct RemoteExport {
    dir: std::path::PathBuf,
    name: String,
}

impl RemoteExport {
    /// Points `req` (an export request) at the temporary file.
    fn redirect(req: &mut ClientRequest) -> Result<Self, String> {
        let path = match req {
            ClientRequest::ExportStep { path }
            | ClientRequest::ExportSelectedStep { path, .. }
            | ClientRequest::ExportFaceDxf { path, .. }
            | ClientRequest::ExportDrawing { path, .. } => path,
            _ => return Err("not an export".into()),
        };
        let name: String = path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .chars()
            .map(|c| if c.is_control() || r#":*?"<>|"#.contains(c) { '_' } else { c })
            .take(120)
            .collect();
        let known = ["step", "stp", "dxf", "dwg", "pdf"];
        if name.starts_with('.') || !name.rsplit_once('.').is_some_and(|(_, ext)| known.contains(&ext.to_ascii_lowercase().as_str())) {
            return Err(format!("\"{name}\" is not a name for an export (.step, .stp, .dxf, .dwg or .pdf)"));
        }
        let mut salt = [0u8; 16];
        getrandom::getrandom(&mut salt).map_err(|e| e.to_string())?;
        let salt: String = salt.iter().map(|b| format!("{b:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("inventia-export-{salt}"));
        std::fs::create_dir(&dir).map_err(|e| format!("The server cannot store the export: {e}"))?;
        *path = dir.join(&name).to_string_lossy().into_owned();
        Ok(Self { dir, name })
    }

    /// The reply for the client: the file instead of its path on the server.
    fn reply(&self, resp: ServerResponse) -> ServerResponse {
        match resp {
            ServerResponse::StepExported { path, .. } => match std::fs::read(&path) {
                Ok(bytes) => ServerResponse::FileExported { name: self.name.clone(), bytes },
                Err(e) => ServerResponse::Error { message: format!("The server cannot read the export: {e}") },
            },
            other => other,
        }
    }
}

impl Drop for RemoteExport {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Decrements a connection count of the node when a connection thread ends.
struct OpenConn<'a>(&'a AtomicUsize);

impl Drop for OpenConn<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One TCP client of the listener: transport handshake, connection limit, then loopback clients
/// are served as the node's user and every other client must sign in through `remote`.
/// `pre_auth`: the slot a non-loopback client holds until its sign-in ends (see
/// `AccountHost::admit`).
fn handle_connection(node: &Arc<Node>, remote: Option<&AccountHost>, tcp: TcpStream, pre_auth: Option<crate::remote_clients::PreAuth>) {
    node.live_conns.fetch_add(1, Ordering::SeqCst);
    node.total_conns.fetch_add(1, Ordering::SeqCst);
    let _live = OpenConn(&node.live_conns);
    // Loopback: plaintext (or TLS if the client opens with it). Anything else: TLS or refused.
    let peer = tcp.peer_addr().ok();
    let Some(tls) = node.tls.as_ref() else {
        warn!("Node without a listener certificate got a TCP client {peer:?}; closing");
        return;
    };
    let stream: NetStream = match transport::accept(tcp, tls) {
        Ok(s) => s,
        Err(AcceptError::PlaintextRefused(mut tcp)) => {
            warn!("Refused plaintext connection from {peer:?}: non-loopback clients must use TLS");
            let _ = write_frame(&mut tcp, &ServerResponse::Error { message: transport::PLAINTEXT_REFUSED_MESSAGE.into() });
            let _ = tcp.shutdown(std::net::Shutdown::Both);
            return;
        }
        Err(AcceptError::Io(e)) => {
            warn!("TLS handshake with {peer:?} failed: {e}");
            return;
        }
    };
    let (write, ctl) = match (stream.try_clone(), stream.try_clone()) {
        (Ok(w), Ok(c)) => (w, c),
        _ => {
            warn!("Failed to clone the client stream of {peer:?}");
            return;
        }
    };
    let mut link = FrameLink { read: stream, write };
    // Connection limit, checked after the handshake so a TLS client can read the refusal.
    let max = node.config.max_clients.max(1);
    let _open = OpenConn(&node.open_conns);
    if node.open_conns.fetch_add(1, Ordering::SeqCst) >= max {
        warn!("Connection limit ({max}) reached; refusing {peer:?}");
        let _ = link.send_now(&ServerResponse::Error { message: format!("Server busy: connection limit ({max}) reached") });
        let _ = ctl.shutdown(std::net::Shutdown::Both);
        return;
    }
    let loopback_peer = peer.is_some_and(|a| a.ip().is_loopback());
    if loopback_peer {
        serve_client(node, &mut link, ServeOptions { remote: false, end_check: None });
        return;
    }
    // A client on another machine never acts as this node's user. Its frames stay capped
    // at `PRE_AUTH_MAX_FRAME_BYTES` until it signed in with a hub account.
    match remote {
        Some(host) => {
            let Some(pre_auth) = pre_auth else {
                warn!("Remote client {peer:?} without a sign-in slot; closing");
                let _ = ctl.shutdown(std::net::Shutdown::Both);
                return;
            };
            let signed = host.sign_in(&mut link, &ctl, &pre_auth);
            drop(pre_auth);
            if let Some(signed) = signed {
                host.serve(&mut link, signed);
            }
        }
        None => {
            warn!("Refused {peer:?}: this node serves this computer only");
            let _ = link.send_now(&ServerResponse::Error {
                message: "This node serves this computer only (start it with --allow-remote --remote-hub <hub>)".into(),
            });
        }
    }
    let _ = ctl.shutdown(std::net::Shutdown::Both);
}

/// Writer half of a client link (runs on the connection's writer thread).
pub(crate) trait ResponseWriter: Send {
    fn write(&mut self, msg: &ServerResponse) -> Result<(), WireError>;
    /// Close both directions (wakes a reader blocked on the connection).
    fn close(&mut self);
}

/// One client connection: length-prefixed frames over TCP / TLS ([`FrameLink`]) or binary
/// WebSocket messages (`gateway`).
pub(crate) trait ClientLink {
    /// Next request, encoded size at most `max_len`.
    fn recv(&mut self, max_len: usize) -> Result<ClientRequest, WireError>;
    /// Write one response from the reader thread (before the writer thread exists).
    fn send_now(&mut self, msg: &ServerResponse) -> Result<(), WireError>;
    /// Writer half for the connection's writer thread.
    fn writer(&self) -> std::io::Result<Box<dyn ResponseWriter>>;
    fn peer(&self) -> Option<SocketAddr>;
    /// Longest wait of [`Self::recv`]. Set on the handle that reads: on Windows a duplicated
    /// socket keeps its own timeout.
    fn set_read_timeout(&self, d: Option<Duration>) -> std::io::Result<()>;
}

struct FrameLink {
    read: NetStream,
    write: NetStream,
}

struct FrameWriter(NetStream);

impl ResponseWriter for FrameWriter {
    fn write(&mut self, msg: &ServerResponse) -> Result<(), WireError> {
        write_frame(&mut self.0, msg)
    }
    fn close(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

impl ClientLink for FrameLink {
    fn set_read_timeout(&self, d: Option<Duration>) -> std::io::Result<()> {
        self.read.set_read_timeout(d)
    }
    fn recv(&mut self, max_len: usize) -> Result<ClientRequest, WireError> {
        read_frame_limited(&mut self.read, max_len)
    }
    fn send_now(&mut self, msg: &ServerResponse) -> Result<(), WireError> {
        write_frame(&mut self.write, msg)
    }
    fn writer(&self) -> std::io::Result<Box<dyn ResponseWriter>> {
        Ok(Box::new(FrameWriter(self.write.try_clone()?)))
    }
    fn peer(&self) -> Option<SocketAddr> {
        self.read.peer_addr().ok()
    }
}

/// Predicate checked before every request of a connection (see [`ServeOptions::end_check`]).
pub(crate) type EndCheck = Box<dyn Fn() -> Option<String> + Send>;

/// How [`serve_client`] treats one connection (already authenticated: a loopback client of the
/// node, or a remote client after its hub sign-in).
pub(crate) struct ServeOptions {
    /// Remote client on its account node: server file paths, Python scripts, remote / account
    /// changes and local documents are refused (`remote_refusal`, `remote_cloud_refusal`).
    pub remote: bool,
    /// Checked before every request; `Some(reason)` sends that error and ends the connection.
    pub end_check: Option<EndCheck>,
}

/// Carries out the requests of one client in order, on a thread of its own.
struct Lane {
    tx: mpsc::Sender<ClientRequest>,
    waiting: Arc<AtomicUsize>,
    shared: Arc<ConnShared>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Lane {
    fn start(node: &Arc<Node>, mut conn: Conn) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel::<ClientRequest>();
        let waiting = Arc::new(AtomicUsize::new(0));
        let shared = Arc::clone(&conn.shared);
        let node = Arc::clone(node);
        let left = Arc::clone(&waiting);
        let thread = thread::Builder::new().name("node-client-work".into()).spawn(move || {
            while let Ok(req) = rx.recv() {
                let name = request_name(&req);
                let t0 = Instant::now();
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| node.dispatch(&mut conn, req)));
                if r.is_err() {
                    log::error!("Client {}: {name} failed inside the server", conn.id);
                    conn.error("Something went wrong inside the server; the log says more. Nothing else was affected");
                } else if t0.elapsed() >= SLOW_REQUEST {
                    info!("Client {}: {name} took {} ms", conn.id, t0.elapsed().as_millis());
                } else {
                    log::debug!("Client {}: {name} took {} ms", conn.id, t0.elapsed().as_millis());
                }
                left.fetch_sub(1, Ordering::SeqCst);
            }
            node.unbind(&mut conn);
        })?;
        Ok(Self { tx, waiting, shared, thread: Some(thread) })
    }

    fn push(&self, req: ClientRequest) {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send(req);
    }

    /// Still working after a short wait.
    fn is_behind(&self) -> bool {
        let t0 = Instant::now();
        while self.waiting.load(Ordering::SeqCst) > 0 {
            if t0.elapsed() > VIEW_PATIENCE {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        false
    }

    /// The client is not interested in this lane any more.
    fn leave(&self, client_id: u64) {
        self.shared.left.store(true, Ordering::SeqCst);
        if let Some(hub) = lock(&self.shared.hub).take() {
            hub.unregister(client_id);
            hub.broadcast_peers_list();
        }
    }
}

/// Opens or closes a document: possible while the last one is still computed.
fn changes_document(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::Cloud(CloudRequest::OpenDocument { .. } | CloudRequest::OpenDocumentLink { .. } | CloudRequest::CreateDocument { .. } | CloudRequest::CloseDocument)
    )
}

/// Reads lists only, of no particular document.
fn reads_lists(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::Cloud(CloudRequest::ListDocuments { .. } | CloudRequest::ListRemotes | CloudRequest::ListTeams { .. } | CloudRequest::SearchUsers { .. } | CloudRequest::GetShares { .. })
    )
}

/// Receives the requests of one client: registers it on its first non-`Ping` request (own
/// client id, writer thread, mesh ledger) and unregisters it when the link closes. A [`Lane`]
/// carries the requests out in order; what must not wait for a long computation (cancelling,
/// looking at another tab, opening something else) is answered here.
pub(crate) fn serve_client(node: &Arc<Node>, link: &mut dyn ClientLink, opts: ServeOptions) {
    let mut writer: Option<thread::JoinHandle<()>> = None;
    let mut lane: Option<(Lane, u64, Box<dyn Fn() -> Conn>)> = None;
    let mut finishing: Vec<Lane> = Vec::new();

    loop {
        let req: ClientRequest = match link.recv(MAX_FRAME_BYTES) {
            Ok(r) => r,
            Err(WireError::Io(e))
                if matches!(e.kind(), ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe | ErrorKind::ConnectionAborted) =>
            {
                break;
            }
            Err(err) => {
                if lane.is_some() {
                    warn!("Client read error: {err}");
                }
                break;
            }
        };
        if node.stop.load(Ordering::SeqCst) {
            break;
        }
        if let Some(check) = &opts.end_check
            && let Some(reason) = check()
        {
            let msg = ServerResponse::Error { message: reason };
            match &lane {
                Some((_, _, conn)) => {
                    conn().send(msg);
                }
                None => {
                    let _ = link.send_now(&msg);
                }
            }
            break;
        }

        // Ping before registration: answer without registering (client liveness probes).
        if lane.is_none() && matches!(req, ClientRequest::Ping) {
            let pong = ServerResponse::Pong { kernel_version: node.kernel_version.clone(), protocol_version: inventia_protocol::WIRE_PROTOCOL_VERSION };
            if link.send_now(&pong).is_err() {
                break;
            }
            continue;
        }

        if lane.is_none() {
            let (tx, rx) = mpsc::channel::<ServerResponse>();
            let mut w = match link.writer() {
                Ok(w) => w,
                Err(e) => {
                    warn!("Failed to open the client writer: {e}");
                    break;
                }
            };
            // A new connection starts with an empty ledger: the client gets full meshes.
            let ledger = Arc::new(Mutex::new(MeshLedger::new()));
            let writer_ledger = Arc::clone(&ledger);
            writer = thread::Builder::new()
                .name("node-client-writer".into())
                .spawn(move || {
                    run_conn_writer_with(rx, &writer_ledger, |m| w.write(m));
                    // A failed write (e.g. an oversized frame) must not leave the reader
                    // blocked on a half-dead connection: close both directions.
                    w.close();
                })
                .ok();
            let id = node.next_client_id.fetch_add(1, Ordering::Relaxed);
            info!("Client {id} connected{}: {:?}", if opts.remote { " (remote, signed in)" } else { "" }, link.peer());
            lock(&node.conns).insert(id, ConnEntry { tx: tx.clone(), key: None });
            let remote = opts.remote;
            let agent = Arc::<AtomicBool>::default();
            let new_conn = Box::new(move || Conn {
                id,
                tx: tx.clone(),
                session: None,
                key: None,
                shared: Arc::default(),
                active_tab_id: 0,
                last_presence: Instant::now() - PRESENCE_INTERVAL,
                agent: Arc::clone(&agent),
                ledger: Arc::clone(&ledger),
                remote,
            });
            match Lane::start(node, new_conn()) {
                Ok(l) => lane = Some((l, id, new_conn)),
                Err(e) => {
                    warn!("Failed to start the client thread: {e}");
                    break;
                }
            }
        }
        let Some((l, id, new_conn)) = lane.as_mut() else { break };
        let id = *id;
        let hub = lock(&l.shared.hub).clone();
        if let Some(hub) = &hub
            && (is_mutating(&req) || matches!(req, ClientRequest::SetPreviewFeature { .. }))
        {
            hub.cancel_preview(id);
        }
        match req {
            ClientRequest::CancelWork => {
                if let Some(Err(message)) = hub.map(|h| h.cancel(id)) {
                    new_conn().error(message);
                }
            }
            ClientRequest::SelectTab { tab_id } => {
                l.shared.tab_changes.fetch_add(1, Ordering::SeqCst);
                if l.is_behind()
                    && let Some(hub) = hub
                    && hub.show_last(id, tab_id)
                {
                    hub.broadcast_peers_list();
                }
                l.push(req);
            }
            _ if changes_document(&req) && l.is_behind() => {
                l.leave(id);
                match Lane::start(node, new_conn()) {
                    Ok(next) => finishing.push(std::mem::replace(l, next)),
                    Err(e) => warn!("Failed to start the client thread: {e}"),
                }
                l.push(req);
            }
            _ if reads_lists(&req) && l.is_behind() => {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| node.dispatch(&mut new_conn(), req)));
            }
            _ => l.push(req),
        }
        finishing.retain(|l| !l.thread.as_ref().is_some_and(|t| t.is_finished()));
    }

    if let Some((l, id, new_conn)) = lane {
        info!("Client {id} disconnected.");
        if l.waiting.load(Ordering::SeqCst) > 0 {
            l.leave(id);
        }
        lock(&node.conns).remove(&id);
        drop(new_conn);
        finishing.push(l);
    }
    // What the client asked for before it left is finished first.
    for l in finishing {
        drop(l.tx);
        if let Some(t) = l.thread {
            let _ = t.join();
        }
    }
    if let Some(w) = writer {
        let _ = w.join();
    }
}

impl Node {
    /// SHA-256 of the certificate this node serves to TLS clients (what they pin).
    pub fn tls_fingerprint(&self) -> &str {
        self.tls.as_ref().map_or("", |t| t.fingerprint())
    }

    /// Notify callback for the simulation workers of session `key` (see `ServerEngine::sim_notify`).
    pub(crate) fn simulation_notifier(&self, key: SessionKey) -> crate::SimulationNotify {
        let tx = lock(&self.events).clone();
        let tx = Mutex::new(tx);
        Arc::new(move || {
            if let Some(tx) = lock(&tx).as_ref() {
                let _ = tx.send(NodeEvent::Simulation(key.clone()));
            }
        })
    }

    fn post(&self, ev: NodeEvent) {
        if let Some(tx) = lock(&self.events).as_ref() {
            let _ = tx.send(ev);
        }
    }

    // ---- identity & document info ------------------------------------------------------------

    pub fn author_for(&self, rec: &DocRecord) -> (String, String) {
        if rec.remote_id != LOCAL_REMOTE_ID
            && let Some(u) = self.sync.user_of(&rec.remote_id)
        {
            return (u.user_id, u.email);
        }
        ("local".into(), local_profile_email())
    }

    /// Permissions of the account signed in on the document's hub (local documents: all). See
    /// `SyncManager::permissions_of`.
    pub fn permissions_of(&self, rec: &DocRecord) -> Permissions {
        self.sync.permissions_of(rec)
    }

    pub fn doc_info(&self, rec: &DocRecord) -> DocumentInfo {
        let latest_version = self
            .vault
            .refs(&rec.doc_id)
            .ok()
            .and_then(|r| r.versions.into_iter().max_by_key(|v| v.created_at_ms).map(|v| v.name));
        DocumentInfo {
            doc_id: rec.doc_id.clone(),
            name: rec.name.clone(),
            description: rec.description.clone(),
            owner: rec.owner.clone(),
            remote_id: rec.remote_id.clone(),
            created_at_ms: rec.created_at_ms,
            modified_at_ms: rec.modified_at_ms,
            modified_by: rec.modified_by.clone(),
            is_public: rec.is_public,
            is_library: rec.is_library,
            trashed: rec.trashed,
            default_branch: rec.default_branch.clone(),
            my_permissions: self.permissions_of(rec),
            sync: self.sync.doc_state(rec),
            available_offline: rec.available_offline,
            tab_count: 0,
            latest_version,
        }
    }

    /// Called by sessions after a commit moved a branch head.
    pub fn on_local_commit(&self, doc_id: &str, origin: Option<&SessionKey>) {
        self.sync.notify_local_commit(doc_id);
        self.post(NodeEvent::DocRefsChanged { doc: doc_id.to_string(), origin: origin.cloned() });
    }

    // ---- documents ---------------------------------------------------------------------------

    /// Create a document with an initial commit on `main`. Hub documents are uploaded by sync.
    pub fn create_document(
        &self,
        name: &str,
        description: &str,
        remote_id: &str,
        owner: Option<DocOwner>,
        state: &DocumentState,
        message: &str,
    ) -> Result<DocRecord, String> {
        if remote_id != LOCAL_REMOTE_ID && self.sync.remote_info(remote_id).is_none() {
            return Err("Unknown server".into());
        }
        let probe = DocRecord {
            doc_id: String::new(),
            name: String::new(),
            description: String::new(),
            owner: DocOwner::User { user_id: "local".into(), email: String::new() },
            remote_id: remote_id.to_string(),
            created_at_ms: 0,
            modified_at_ms: 0,
            modified_by: String::new(),
            is_public: false,
            is_library: false,
            trashed: false,
            default_branch: "main".into(),
            available_offline: false,
        };
        let (author_id, email) = self.author_for(&probe);
        let now = util::now_ms();
        let rec = DocRecord {
            doc_id: inventia_vault::random_id(),
            name: if name.trim().is_empty() { "Untitled document".into() } else { name.trim().to_string() },
            description: description.to_string(),
            owner: owner.unwrap_or(DocOwner::User { user_id: author_id.clone(), email: email.clone() }),
            created_at_ms: now,
            modified_at_ms: now,
            modified_by: email.clone(),
            available_offline: remote_id != LOCAL_REMOTE_ID,
            ..probe
        };
        self.vault.create_document(&rec).map_err(|e| e.to_string())?;
        let meta = CommitMeta {
            author_id,
            author_email: email,
            message: message.to_string(),
            kind: CommitKind::Initial,
            active_tab_id: state.active_tab_id,
            extra_parents: Vec::new(),
        };
        let mut st = state.clone();
        st.canonicalize();
        self.vault.commit_state(&rec.doc_id, "main", None, &st, meta, false).map_err(|e| e.to_string())?;
        if remote_id != LOCAL_REMOTE_ID {
            self.sync.set_my_permissions(&rec.doc_id, remote_id, Some(Permissions::ALL));
            self.sync.mark_pending_upload(&rec.doc_id);
        }
        Ok(rec)
    }

    /// An event for a document that is being computed waits: other documents go on.
    fn concerns_busy(&self, ev: &NodeEvent) -> bool {
        let busy = |pred: &dyn Fn(&SessionKey) -> bool| lock(&self.sessions).iter().any(|(k, s)| pred(k) && s.hub.is_busy());
        match ev {
            NodeEvent::Simulation(key) | NodeEvent::Left(key) => busy(&|k| k == key),
            NodeEvent::Sync(SyncNotice::DocSyncState(doc) | SyncNotice::Presence(doc, _) | SyncNotice::DocumentChanged(doc)) => busy(&|k| k.doc_id == *doc),
            NodeEvent::Sync(SyncNotice::TeamsChanged(_)) => false,
            NodeEvent::Sync(_) | NodeEvent::DocRefsChanged { .. } => busy(&|_| true),
        }
    }

    fn sessions_of(&self, pred: impl Fn(&SessionKey) -> bool) -> Vec<SessionRef> {
        lock(&self.sessions).iter().filter(|(k, _)| pred(k)).map(|(_, s)| Arc::clone(s)).collect()
    }

    // ---- binding -----------------------------------------------------------------------------

    /// The session of the document this connection opened. Requests sent before any
    /// `OpenDocument` are refused: nothing is opened or created implicitly, so no
    /// phantom "Untitled document" records appear.
    fn ensure_bound(&self, conn: &mut Conn) -> Result<SessionRef, String> {
        conn.session.clone().ok_or_else(|| "No document is open: open or create a document first".to_string())
    }

    fn target_key(&self, doc_id: &str, target: &OpenTarget) -> Result<TargetKey, String> {
        Ok(match target {
            OpenTarget::Branch(b) => TargetKey::Branch(b.clone()),
            OpenTarget::Commit(h) => TargetKey::Commit(h.clone()),
            OpenTarget::Version(name) => {
                let refs = self.vault.refs(doc_id).map_err(|e| e.to_string())?;
                let v = refs.versions.iter().find(|v| &v.name == name).ok_or_else(|| format!("Version \"{name}\" not found"))?;
                TargetKey::Commit(v.commit.clone())
            }
        })
    }

    /// Bind a connection to the session of `(doc, target)`, creating it if needed. With
    /// `announce`, sends `Cloud(DocumentOpened)` + `Snapshot` to this connection.
    fn bind(&self, conn: &mut Conn, doc_id: &str, target: &OpenTarget, origin_branch: Option<String>, announce: bool) -> Result<(), String> {
        // Make sure the document (or the requested commit) is cached locally and its permissions
        // are the current account's, fresh from the hub when online - network I/O, no locks held.
        let rec = self.sync.refresh_document(doc_id).ok_or_else(|| "Document not found".to_string())?;
        if !self.permissions_of(&rec).can_view() {
            return Err(format!("You do not have access to \"{}\"", rec.name));
        }
        if let OpenTarget::Branch(b) = target {
            self.check_branch_visible(&rec, b)?;
        }
        // Commits another account left unpushed are moved away before anything is shown.
        if self.sync.park_foreign_commits(doc_id) {
            self.post(NodeEvent::DocRefsChanged { doc: doc_id.to_string(), origin: None });
        }
        let cached = match target {
            OpenTarget::Branch(b) => self.vault.branch_head(doc_id, b).ok().flatten().is_some(),
            OpenTarget::Commit(h) => self.vault.state_at(h).is_ok(),
            OpenTarget::Version(n) => self.vault.refs(doc_id).map(|r| r.versions.iter().any(|v| &v.name == n)).unwrap_or(false),
        };
        if !cached && rec.remote_id != LOCAL_REMOTE_ID {
            self.sync.ensure_available_blocking(doc_id, None)?;
        }
        let key = SessionKey { doc_id: doc_id.to_string(), target: self.target_key(doc_id, target)? };
        if conn.key.as_ref() == Some(&key) {
            if let Some(sess) = conn.session.clone() {
                if let Some(mut s) = sess.free(VIEW_PATIENCE) {
                    self.refresh_session_record(&mut s, &rec);
                }
                if announce {
                    self.announce(conn, &sess);
                }
            }
            return Ok(());
        }

        let existing = lock(&self.sessions).get(&key).cloned();
        let mut sess = match existing {
            Some(s) => s,
            None => self.start_session(doc_id, target, origin_branch.clone(), conn.active_tab_id, &key)?,
        };

        self.unbind(conn);
        let email = self.author_for(&rec).1;
        loop {
            if !sess.hub.has_tab(conn.active_tab_id) {
                conn.active_tab_id = sess.hub.first_tab();
            }
            sess.hub.register_with_id(conn.id, conn.active_tab_id, conn.tx.clone(), email.clone());
            sess.hub.set_agent(conn.id, conn.agent.load(Ordering::SeqCst));
            let current = lock(&self.sessions).entry(key.clone()).or_insert_with(|| Arc::clone(&sess)).clone();
            if Arc::ptr_eq(&current, &sess) {
                break;
            }
            sess.hub.unregister(conn.id);
            sess = current;
        }
        *lock(&conn.shared.hub) = Some(Arc::clone(&sess.hub));
        conn.session = Some(Arc::clone(&sess));
        conn.key = Some(key.clone());
        if let Some(e) = lock(&self.conns).get_mut(&conn.id) {
            e.key = Some(key.clone());
        }
        let branch = match &key.target {
            TargetKey::Branch(b) => Some(b.as_str()),
            TargetKey::Commit(_) => None,
        };
        self.sync.doc_opened(doc_id, branch);

        sess.hub.wait_idle(OPEN_PATIENCE);
        if let Some(mut s) = sess.free(VIEW_PATIENCE) {
            self.refresh_session_record(&mut s, &rec);
            let moved = s.compute(WorkKind::Other, "Open", conn.id, |s| {
                let moved = s.reload_if_moved(self).unwrap_or(false);
                if !moved && s.unfinished {
                    s.build(conn.active_tab_id);
                }
                moved
            });
            s.refresh_vc(self);
            if moved || s.clients.client_count() > 1 {
                s.clients.broadcast_snapshot_to_others(conn.id, &s.engine);
            }
        } else {
            self.post(NodeEvent::DocRefsChanged { doc: doc_id.to_string(), origin: None });
        }
        if announce {
            self.announce(conn, &sess);
        }
        sess.hub.broadcast_peers_list();
        if let Some(mut s) = sess.free(VIEW_PATIENCE) {
            match s.take_changed_ref_updates(self) {
                Some(ups) => s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups))),
                None if !s.last_ref_updates.is_empty() => {
                    conn.cloud(CloudResponse::ReferenceUpdates(s.last_ref_updates.clone()));
                }
                None => {}
            }
            if announce && s.record.remote_id != LOCAL_REMOTE_ID {
                conn.cloud(CloudResponse::SyncStatus {
                    doc_id: doc_id.to_string(),
                    state: s.engine.sync_state.clone().unwrap_or(DocSyncState::Synced),
                    remote: self.sync.remote_info(&s.record.remote_id),
                });
                let p = s.presence_list();
                if !p.is_empty() {
                    conn.cloud(CloudResponse::Presence(p));
                }
            }
        }
        Ok(())
    }

    /// `Cloud(DocumentOpened)` and the active tab: as it is, or as it was last while the
    /// document is computed.
    fn announce(&self, conn: &Conn, sess: &SessionRef) {
        conn.send(ServerResponse::Materials(self.materials()));
        loop {
            if let Some(s) = sess.free(VIEW_PATIENCE) {
                conn.cloud(CloudResponse::DocumentOpened {
                    info: s.engine.document.clone().unwrap_or_else(|| self.doc_info(&s.record)),
                    target: s.target.clone(),
                    read_only: s.read_only_reason.is_some(),
                });
                conn.send(s.snapshot_for(conn.active_tab_id));
                return;
            }
            let Some(o) = sess.hub.opened() else { continue };
            conn.cloud(CloudResponse::DocumentOpened { info: o.info, target: o.target, read_only: o.read_only });
            if sess.hub.show_last(conn.id, conn.active_tab_id) {
                return;
            }
        }
    }

    /// Loads a document and starts to compute it in the background, `first_tab` first.
    fn start_session(
        &self,
        doc_id: &str,
        target: &OpenTarget,
        origin_branch: Option<String>,
        first_tab: StudioTabId,
        key: &SessionKey,
    ) -> Result<SessionRef, String> {
        let node = self.me.upgrade().ok_or("the node is stopping")?;
        let s = DocSession::open(self, doc_id, target, origin_branch)?;
        let name = s.record.name.clone();
        let first = if s.clients.has_tab(first_tab) { first_tab } else { s.engine.active_tab_default };
        let sess = Arc::new(Session::new(s));
        let (locked_tx, locked) = mpsc::channel();
        let (mine, key) = (Arc::clone(&sess), key.clone());
        thread::Builder::new()
            .name("node-open".into())
            .spawn(move || {
                node.load(&mine, first, &name, &locked_tx);
                if mine.hub.client_count() == 0 {
                    // Whoever opened it is registered by now, or gone.
                    node.close_if_unused(&key, &mine);
                }
            })
            .map_err(|e| e.to_string())?;
        // Nobody gets at the state before it is computed.
        let _ = locked.recv();
        Ok(sess)
    }

    fn load(&self, sess: &SessionRef, first: StudioTabId, name: &str, locked: &mpsc::Sender<()>) {
        let hub = &sess.hub;
        let mut s = lock(sess);
        let _busy = Busy(hub);
        let t0 = Instant::now();
        // Prefetch referenced versions for offline use (background).
        for item in crate::xref::refs_in_engine(&s.engine) {
            let (commit, _) = self.resolver.commit_for(&item.reference);
            if self.vault.state_at(&commit).is_err() {
                self.sync.fetch_background(&item.reference.doc_id, &commit);
            }
        }
        loop {
            let work = hub.begin(WorkKind::Loading, format!("Opening \"{name}\""), 0);
            let _ = locked.send(());
            work.run(|| s.build(first));
            // Stopped because nobody was there, and now somebody is.
            if !s.unfinished || hub.stopped_by_user() || hub.client_count() == 0 {
                break;
            }
        }
        info!("Document {} {} after {} ms", s.key.doc_id, if s.unfinished { "stopped opening" } else { "is open" }, t0.elapsed().as_millis());
        for t in &s.engine.tabs {
            log::debug!("  tab {}: {:.0} ms, {} parts", t.id, t.rebuild_ms, t.parts.len());
        }
        hub.finish(&s.engine);
    }

    /// Apply a fresh record (and the current account's permissions) to a live session; clients
    /// get a new snapshot when the read-only state flipped.
    fn refresh_session_record(&self, s: &mut DocSession, rec: &DocRecord) {
        let was_ro = s.read_only_reason.is_some();
        let perms = self.permissions_of(rec);
        if *rec == s.record && perms == s.perms {
            return;
        }
        s.set_record(self, rec.clone());
        s.refresh_vc(self);
        if was_ro != s.read_only_reason.is_some() {
            s.broadcast_snapshot_all();
        }
    }

    /// Detach a connection from its session; drops the session when it was the last client
    /// (all its state is already committed).
    fn unbind(&self, conn: &mut Conn) {
        let (Some(sess), Some(key)) = (conn.session.take(), conn.key.take()) else { return };
        // The thread that receives this client's requests did the rest already.
        let left = conn.shared.left.load(Ordering::SeqCst);
        lock(&conn.shared.hub).take();
        if !left {
            if let Some(e) = lock(&self.conns).get_mut(&conn.id) {
                e.key = None;
            }
            sess.hub.unregister(conn.id);
        }
        let opened = sess.hub.opened();
        match sess.free(VIEW_PATIENCE) {
            Some(mut s) => {
                self.finish_drags(&mut s);
                if s.clients.client_count() > 0 {
                    s.clients.broadcast_snapshot_to_all(&s.engine);
                }
            }
            None => self.post(NodeEvent::Left(key.clone())),
        }
        sess.hub.broadcast_peers_list();
        let Some(o) = opened else { return };
        let branch = matches!(key.target, TargetKey::Branch(_)).then_some(o.branch.as_str());
        if o.record.remote_id != LOCAL_REMOTE_ID {
            self.sync.send_presence(&o.record.remote_id, &key.doc_id, self.left_presence(conn, branch));
        }
        if sess.hub.client_count() == 0 {
            self.close_if_unused(&key, &sess);
            drop(sess);
            let still_open = lock(&self.sessions).iter().any(|(k, s)| k.doc_id == key.doc_id && s.hub.client_count() > 0);
            self.sync.doc_closed(&key.doc_id, branch, still_open);
        }
    }

    /// A client that vanished mid-drag: the transient poses were already shown to every client,
    /// so they are committed as one drag step (never left uncommitted to be folded into an
    /// unrelated commit, never leaking a stale undo base).
    fn finish_drags(&self, s: &mut DocSession) {
        if s.engine.finalize_transient_drags() && s.branch().is_some() && s.read_only_reason.is_none() {
            let label = s.engine.pending_mutations.pop().unwrap_or_else(|| "Drag".into());
            s.engine.pending_mutations.clear();
            if let Err(e) = s.commit_engine(self, &label, CommitKind::Edit) {
                warn!("Committing an interrupted drag failed: {e}");
            }
        }
    }

    /// Drops a session nobody uses (all its state is already committed).
    fn close_if_unused(&self, key: &SessionKey, sess: &SessionRef) {
        let mut reg = lock(&self.sessions);
        let unused = reg.get(key).is_some_and(|x| Arc::ptr_eq(x, sess)) && sess.hub.client_count() == 0 && !sess.hub.is_busy();
        let closed = if unused { reg.remove(key) } else { None };
        drop(reg);
        if let Some(s) = closed {
            self.keep_warm(&key.doc_id, s);
        }
    }

    /// Keeps what a closed session computed.
    fn keep_warm(&self, doc_id: &str, session: SessionRef) {
        let kernels = lock(&session).engine.take_kernels();
        drop(session);
        let mut warm = lock(&self.warm);
        let mut old: Vec<_> = warm.extract_if(.., |(id, _)| id == doc_id).collect();
        warm.push((doc_id.to_string(), kernels));
        if warm.len() > WARM_DOCUMENTS {
            old.push(warm.remove(0));
        }
        // Freeing the shapes of a large document takes a while: not under the lock.
        drop(warm);
        drop(old);
    }

    /// What the document's last session computed (nothing when it was not open recently).
    pub(crate) fn take_warm(&self, doc_id: &str) -> crate::Kernels {
        let mut warm = lock(&self.warm);
        let at = warm.iter().position(|(id, _)| id == doc_id);
        at.map(|i| warm.remove(i).1).unwrap_or_default()
    }

    fn left_presence(&self, conn: &Conn, branch: Option<&str>) -> PresenceInfo {
        let email = local_profile_email();
        PresenceInfo {
            user_email: email.clone(),
            display_name: email,
            branch: branch.unwrap_or_default().to_string(),
            tab_id: conn.active_tab_id,
            tab_name: String::new(),
            eye_mm: [0.0; 3],
            target_mm: [0.0; 3],
            up: [0.0, 0.0, 1.0],
            ortho_scale: 1.0,
            is_ortho: false,
            cursor_world_mm: None,
            session_id: format!("{}:{}", self.node_id, conn.id),
            left: true,
        }
    }

    /// Drop sessions without clients that could not be dropped eagerly; expire presence.
    fn sweep(&self) {
        let all: Vec<(SessionKey, SessionRef)> = lock(&self.sessions).iter().map(|(k, s)| (k.clone(), Arc::clone(s))).collect();
        let now = util::now_ms();
        for (key, sess) in all {
            if sess.hub.client_count() == 0 {
                self.close_if_unused(&key, &sess);
                continue;
            }
            let Ok(mut s) = sess.try_lock() else { continue };
            let before = s.presence.len();
            s.presence.retain(|_, (_, t)| now - *t < PRESENCE_EXPIRY_MS);
            if s.presence.len() != before {
                let list = s.presence_list();
                s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::Presence(list)));
            }
        }
    }

    // ---- request dispatch --------------------------------------------------------------------

    fn dispatch(&self, conn: &mut Conn, req: ClientRequest) {
        // Node-handled requests (viewport relay, cloud) are checked here; engine requests are
        // checked again by `ServerEngine::handle_client_request`.
        if let Err(message) = req.validate() {
            conn.error(message);
            return;
        }
        if conn.remote
            && let Some(message) = remote_refusal(&req)
        {
            conn.error(message);
            return;
        }
        match req {
            ClientRequest::GatewayAuth(_) => {
                conn.error(if conn.remote {
                    "This connection is already signed in"
                } else {
                    "Clients on this computer do not sign in to the node (GatewayAuth is for remote clients and the web gateway)"
                });
            }
            ClientRequest::Ping => {
                conn.send(ServerResponse::Pong { kernel_version: self.kernel_version.clone(), protocol_version: inventia_protocol::WIRE_PROTOCOL_VERSION });
            }
            ClientRequest::Cloud(c) => self.handle_cloud(conn, c),
            ClientRequest::Sync(_) => {
                conn.error("This is a node; sync requests are only accepted by hubs (inventia-server --hub)");
            }
            ClientRequest::CreateVersion { .. }
            | ClientRequest::CreateBranch { .. }
            | ClientRequest::SwitchBranch { .. }
            | ClientRequest::CheckoutHistoryEntry { .. }
            | ClientRequest::RestoreHistoryEntry { .. }
            | ClientRequest::MergeBranch { .. } => self.handle_vc(conn, req),
            ClientRequest::SendViewportState { tab_id, eye_mm, target_mm, up, ortho_scale, is_ortho, cursor_world_mm } => {
                let Ok(sess) = self.ensure_bound(conn) else { return };
                let hub = &sess.hub;
                let Some(o) = hub.opened() else { return };
                let email = hub.email_of(conn.id).unwrap_or_else(local_profile_email);
                hub.forward_spectate_frame(
                    conn.id,
                    ServerResponse::SpectateFrame {
                        source_client_id: conn.id,
                        source_email: email.clone(),
                        tab_id,
                        eye_mm,
                        target_mm,
                        up,
                        ortho_scale,
                        is_ortho,
                        cursor_world_mm,
                    },
                );
                let (remote_id, doc_id) = (o.record.remote_id.clone(), o.record.doc_id.clone());
                let presence = PresenceInfo {
                    display_name: self.sync.user_of(&remote_id).map(|u| u.display_name).unwrap_or_else(|| email.clone()),
                    user_email: email,
                    branch: o.branch,
                    tab_id,
                    tab_name: hub.tab_name(tab_id),
                    eye_mm,
                    target_mm,
                    up,
                    ortho_scale,
                    is_ortho,
                    cursor_world_mm,
                    session_id: format!("{}:{}", self.node_id, conn.id),
                    left: false,
                };
                if remote_id != LOCAL_REMOTE_ID && conn.last_presence.elapsed() >= PRESENCE_INTERVAL {
                    conn.last_presence = Instant::now();
                    self.sync.send_presence(&remote_id, &doc_id, presence);
                }
            }
            ClientRequest::Materials(r) => self.handle_materials(conn, r),
            ClientRequest::Introduce { agent } => {
                conn.agent.store(agent, Ordering::SeqCst);
                if let Some(sess) = &conn.session {
                    sess.hub.set_agent(conn.id, agent);
                    sess.hub.broadcast_peers_list();
                }
            }
            ClientRequest::SpectatePeer { target_client_id } => {
                let Ok(sess) = self.ensure_bound(conn) else { return };
                sess.hub.set_spectating(conn.id, target_client_id);
                sess.hub.broadcast_peers_list();
            }
            ClientRequest::RequestPeersList => {
                let Ok(sess) = self.ensure_bound(conn) else { return };
                sess.hub.broadcast_peers_list();
            }
            ClientRequest::RequestMeshes { hashes } => {
                // Meshes this connection was sent before and that are still alive anywhere on
                // the node; the rest are searched in the bound session's engine.
                let (mut meshes, missing) = lock(&conn.ledger).take_requested(&hashes);
                let mut resync = None;
                if !missing.is_empty()
                    && let Some(sess) = conn.session.clone()
                {
                    let mut found = sess.hub.find_meshes(&missing);
                    if found.len() < missing.len() {
                        match sess.free(VIEW_PATIENCE) {
                            Some(s) => {
                                found = s.engine.find_meshes(&missing);
                                // Gone everywhere: the client holds a stale snapshot. The
                                // requested hashes are no longer in the ledger, so a fresh
                                // snapshot carries full meshes for whatever is current.
                                if found.len() < missing.len() {
                                    resync = Some(s.snapshot_for(conn.active_tab_id));
                                }
                            }
                            None => sess.hub.mark_outdated(conn.id),
                        }
                    }
                    meshes.extend(found);
                }
                conn.send(ServerResponse::Meshes { meshes });
                if let Some(snap) = resync {
                    conn.send(snap);
                }
            }
            ClientRequest::CancelWork => {}
            other => self.handle_engine_request(conn, other),
        }
    }

    /// Blocking prefetch of a reference target (no locks held by the caller).
    pub fn prefetch_ref_blocking(&self, r: &ExternalDocRef) -> Result<(), String> {
        let (commit, _) = self.resolver.commit_for(r);
        if self.vault.state_at(&commit).is_ok() {
            return Ok(());
        }
        self.sync.ensure_available_blocking(&r.doc_id, Some(&commit))
    }

    /// Adds a script to the list this computer trusts. The list lives in the node's own
    /// database, never in a document, so nobody can share a document that trusts itself.
    fn remember_trusted_script(&self, script: &str) {
        static WRITE: Mutex<()> = Mutex::new(());
        let _one_at_a_time = lock(&WRITE);
        let hash = inventia_script::runner::script_hash(script);
        let mut list = self.vault.kv_get(TRUSTED_SCRIPTS_KEY).ok().flatten().unwrap_or_default();
        if !list.lines().any(|h| h == hash) {
            list.push_str(&hash);
            list.push('\n');
            if let Err(e) = self.vault.kv_set(TRUSTED_SCRIPTS_KEY, Some(&list)) {
                warn!("Could not save the trusted script list: {e}");
            }
        }
    }

    /// The user's own materials, by name.
    fn materials(&self) -> Vec<PartMaterial> {
        let saved = self.vault.kv_get(MATERIALS_KEY).ok().flatten().unwrap_or_default();
        if saved.is_empty() {
            return Vec::new();
        }
        serde_json::from_str(&saved).unwrap_or_else(|e| {
            warn!("The saved materials cannot be read: {e}");
            Vec::new()
        })
    }

    fn handle_materials(&self, conn: &Conn, r: MaterialRequest) {
        static WRITE: Mutex<()> = Mutex::new(());
        let _one_at_a_time = lock(&WRITE);
        let mut list = self.materials();
        match r {
            MaterialRequest::List => {
                conn.send(ServerResponse::Materials(list));
                return;
            }
            MaterialRequest::Save(m) => {
                let m = PartMaterial { name: m.name.trim().to_string(), ..m };
                if let Some(problem) = m.problem() {
                    conn.error(problem);
                    return;
                }
                if PartMaterial::library_material(&m.name).is_some() {
                    conn.error(format!("\"{}\" is a built-in material: choose another name", m.name));
                    return;
                }
                list.retain(|x| x.name != m.name);
                if list.len() >= MAX_MATERIALS {
                    conn.error(format!("There are already {MAX_MATERIALS} materials: delete some first"));
                    return;
                }
                list.push(m);
                list.sort_by_key(|m| m.name.to_lowercase());
            }
            MaterialRequest::Delete { name } => list.retain(|x| x.name != name),
        }
        let saved = serde_json::to_string(&list).map_err(|e| e.to_string()).and_then(|j| self.vault.kv_set(MATERIALS_KEY, Some(&j)).map_err(|e| e.to_string()));
        if let Err(e) = saved {
            conn.error(format!("The materials could not be saved: {e}"));
            return;
        }
        for c in lock(&self.conns).values() {
            let _ = c.tx.send(ServerResponse::Materials(list.clone()));
        }
    }

    fn handle_engine_request(&self, conn: &mut Conn, mut req: ClientRequest) {
        let sess = match self.ensure_bound(conn) {
            Ok(s) => s,
            Err(e) => {
                conn.error(e);
                return;
            }
        };
        for r in crate::xref::refs_in_request(&req) {
            if let Err(e) = self.prefetch_ref_blocking(&r) {
                warn!("Prefetch of referenced document {} failed: {e}", r.doc_id);
            }
        }
        let mutating = is_mutating(&req);
        // [assembly drag] Transient drag frames are broadcast but never committed (one commit on
        // release, see `assembly.rs`). They still count as mutating for the read-only check.
        let transient = is_transient(&req);
        let is_select_tab = matches!(req, ClientRequest::SelectTab { .. });
        let export = is_export(&req);
        let undo_or_redo = matches!(req, ClientRequest::Undo | ClientRequest::Redo).then(|| matches!(req, ClientRequest::Undo));
        let kind = match req {
            ClientRequest::SetPreviewFeature { .. } => WorkKind::Preview,
            _ if mutating => WorkKind::Edit,
            _ => WorkKind::Other,
        };
        let what = request_name(&req);

        let looked_at = match req {
            ClientRequest::SelectTab { tab_id } => Some(tab_id),
            ClientRequest::GetSnapshot => Some(conn.active_tab_id),
            _ => None,
        };
        let _tab_change = is_select_tab.then(|| CountDown(Arc::clone(&conn.shared)));
        let free = looked_at.and_then(|tab| {
            let s = sess.free(VIEW_PATIENCE);
            if s.is_none() && sess.hub.show_last(conn.id, tab) {
                conn.active_tab_id = tab;
                if is_select_tab {
                    sess.hub.broadcast_peers_list();
                }
                return Some(None);
            }
            s.map(Some)
        });
        let t0 = Instant::now();
        let mut s = match free {
            Some(None) => return,
            Some(Some(s)) => s,
            None => lock(&sess),
        };
        let waited = t0.elapsed();
        if waited >= SLOW_REQUEST {
            info!("Client {}: {what} waited {} ms for other work", conn.id, waited.as_millis());
        }
        if mutating && let Some(reason) = &s.read_only_reason {
            conn.error(format!("Read-only: {reason}"));
            return;
        }
        if export && !s.perms.contains(Permissions::EXPORT) {
            conn.error("Read-only: you do not have export permission for this document");
            return;
        }
        if let ClientRequest::TrustScript { script_py } | ClientRequest::RegisterCustomScript { manifest: CustomScriptManifest { script_py, .. } } = &req {
            self.remember_trusted_script(script_py);
        }
        let remote_export = match (export && conn.remote).then(|| RemoteExport::redirect(&mut req)).transpose() {
            Ok(r) => r,
            Err(e) => {
                conn.error(e);
                return;
            }
        };
        let hub = Arc::clone(&sess.hub);
        let count = hub.client_count();
        let mut tab = conn.active_tab_id;
        let busy = Busy(&hub);
        if s.unfinished && !matches!(kind, WorkKind::Other) {
            // An edit of half a model would be saved with ids that change later.
            hub.begin(WorkKind::Other, "Finish opening", conn.id).run(|| s.build(tab));
            if s.unfinished {
                conn.error("Stopped before the document was computed: nothing was changed");
                hub.finish(&s.engine);
                return;
            }
        }
        if let ClientRequest::InspectBodies { ids, clearance_mm } = &req {
            let work = hub.begin(kind, what.as_str(), conn.id);
            let bodies = work.run(|| s.engine.inspection(tab, ids, *clearance_mm));
            // Before the engine is free: a Cancel finds it at any moment.
            let beside = hub.begin_beside(what, conn.id, work);
            hub.finish(&s.engine);
            drop(busy);
            drop(s);
            // Compared beside everything else: others go on editing.
            let resp = beside.work().run(|| bodies.run());
            conn.send(if beside.work().is_cancelled() { ServerResponse::Error { message: "Stopped: nothing was changed".into() } } else { resp });
            return;
        }
        let undo_steps: Vec<(StudioTabId, usize)> = s.engine.tabs.iter().map(|t| (t.id, t.undo_stack.len())).collect();
        let rollback = s.engine.tabs.iter().find(|t| t.id == tab).and_then(|t| t.rollback_before);
        let work = hub.begin(kind, what.as_str(), conn.id);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work.run(|| s.engine.handle_client_request(conn.id, &mut tab, req, count))));
        let (mut resp, mut should_broadcast) = match res {
            Ok(r) => r,
            Err(_) => {
                log::error!("Client {}: {what} failed inside the engine", conn.id);
                (ServerResponse::Error { message: "Something went wrong inside the server; the log says more".into() }, false)
            }
        };
        if work.is_cancelled() {
            // Back to how it was, without a chance to stop that too.
            should_broadcast = false;
            s.engine.pending_replies.clear();
            s.engine.pending_mutations.clear();
            tab = conn.active_tab_id;
            resp = ServerResponse::Error { message: "Stopped: nothing was changed".into() };
            hub.begin(WorkKind::Other, "Undo what was stopped", 0).run(|| match (kind, undo_or_redo) {
                (WorkKind::Preview, _) => {
                    let i = s.engine.tab_index(tab);
                    let t = &mut s.engine.tabs[i];
                    t.preview_feature = None;
                    t.preview_mesh = None;
                    t.last_error = None;
                    t.rebuild();
                    resp = ServerResponse::PreviewUpdated { epoch: s.engine.epoch, preview_mesh: None, preview_is_cut: false, eval_ms: 0.0 };
                }
                (WorkKind::Edit, Some(undo)) => {
                    let i = s.engine.tab_index(tab);
                    let before = undo_steps.iter().find(|(id, _)| *id == tab).map(|x| x.1);
                    let t = &mut s.engine.tabs[i];
                    if before != Some(t.undo_stack.len()) {
                        if undo { t.redo() } else { t.undo() };
                    }
                }
                (WorkKind::Edit, None) => {
                    if let Err(e) = s.drop_uncommitted(self, &undo_steps) {
                        warn!("Undoing a stopped edit failed: {e}");
                    }
                }
                _ => {
                    let i = s.engine.tab_index(tab);
                    s.engine.tabs[i].rollback_before = rollback;
                    s.engine.rebuild_tab(tab);
                }
            });
            if kind != WorkKind::Preview {
                hub.mark_outdated(conn.id);
            }
        }
        if let Some(export) = &remote_export {
            resp = export.reply(resp);
        }
        conn.active_tab_id = tab;
        for extra in std::mem::take(&mut s.engine.pending_replies) {
            conn.send(extra);
        }
        let labels = std::mem::take(&mut s.engine.pending_mutations);
        let mut reloaded = false;
        if should_broadcast && s.branch().is_some() && s.read_only_reason.is_none() && ((mutating && !transient) || !labels.is_empty()) {
            let label = labels.last().cloned().unwrap_or_else(|| "Edit".to_string());
            match s.commit_engine(self, &label, CommitKind::Edit) {
                Ok(r) => reloaded = r,
                Err(e) => {
                    warn!("Commit failed: {e}");
                    let idx = s.engine.tab_index(tab);
                    s.engine.tabs[idx].last_error = Some(e);
                }
            }
        }
        if reloaded {
            resp = s.snapshot_for(tab);
        } else if let ServerResponse::Snapshot(snap) = &mut resp {
            s.engine.fill_vc_fields(snap);
            hub.remember(snap);
        }
        // The client asked for another tab meanwhile.
        let moved_on = conn.shared.tab_changes.load(Ordering::SeqCst) > usize::from(is_select_tab);
        if !moved_on {
            hub.set_active_tab(conn.id, tab);
        }
        if is_select_tab {
            hub.broadcast_peers_list();
        }
        let is_delta = matches!(resp, ServerResponse::PartAppearanceUpdated { .. } | ServerResponse::InstancePosesUpdated { .. });
        let delta = if is_delta { Some(resp.clone()) } else { None };
        if !(moved_on && matches!(resp, ServerResponse::Snapshot(_))) {
            conn.send(resp);
        }
        if should_broadcast {
            match delta {
                Some(d) if !reloaded => s.clients.broadcast_response_to_others(conn.id, d),
                _ => s.clients.broadcast_snapshot_to_others(conn.id, &s.engine),
            }
        }
        if should_broadcast && let Some(ups) = s.take_changed_ref_updates(self) {
            s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups)));
        }
        hub.finish(&s.engine);
    }

    // ---- version control ---------------------------------------------------------------------

    fn bound_doc(&self, conn: &mut Conn) -> Result<(SessionRef, DocRecord), String> {
        let sess = self.ensure_bound(conn)?;
        let rec = sess.hub.opened().ok_or("the document is closing")?.record;
        Ok((sess, rec))
    }

    /// Local-only branches of another account do not exist for this one.
    fn check_branch_visible(&self, rec: &DocRecord, name: &str) -> Result<(), String> {
        if self.sync.branch_visible(rec, name) { Ok(()) } else { Err(format!("Branch \"{name}\" not found")) }
    }

    fn require_edit(&self, rec: &DocRecord) -> Result<(), String> {
        if self.permissions_of(rec).can_edit() {
            Ok(())
        } else {
            Err("Read-only: you need edit access for this action".into())
        }
    }

    fn commit_for_entry(&self, entry_id: u64) -> Result<String, String> {
        self.vault
            .commit_by_seq(entry_id)
            .map_err(|e| e.to_string())?
            .map(|c| c.hash)
            .ok_or_else(|| format!("History entry #{entry_id} not found"))
    }

    fn create_version(&self, rec: &DocRecord, sess: &SessionRef, name: &str, description: &str, entry_id: Option<u64>) -> Result<(), String> {
        self.require_edit(rec)?;
        let name = name.trim();
        if name.is_empty() {
            return Err("Version name is empty".into());
        }
        let (commit, branch) = {
            let s = lock(sess);
            let commit = match entry_id {
                Some(id) => self.commit_for_entry(id)?,
                None => s.head.clone().ok_or_else(|| "Nothing to version".to_string())?,
            };
            (commit, s.branch().unwrap_or(&s.origin_branch).to_string())
        };
        let version = VersionRef {
            name: name.to_string(),
            description: description.to_string(),
            commit,
            created_by: self.author_for(rec).1,
            created_at_ms: util::now_ms(),
            branch,
        };
        match self.vault.apply_ref_ops(&rec.doc_id, &[RefOp::CreateVersion { version }]) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(format!("A version named \"{name}\" already exists")),
            Err(e) => return Err(e.to_string()),
        }
        self.sync.notify_local_commit(&rec.doc_id);
        self.refresh_doc_sessions(&rec.doc_id, None);
        Ok(())
    }

    fn handle_vc(&self, conn: &mut Conn, req: ClientRequest) {
        let (sess, rec) = match self.bound_doc(conn) {
            Ok(x) => x,
            Err(e) => {
                conn.error(e);
                return;
            }
        };
        let doc_id = rec.doc_id.clone();
        let result: Result<(), String> = (|| match req {
            ClientRequest::CreateVersion { name } => {
                // Read the entry first: a guard living through `create_version` (which locks the
                // session again) would self-deadlock.
                let entry = lock(&sess).engine.active_history_id;
                self.create_version(&rec, &sess, &name, "", entry)?;
                conn.send(lock(&sess).snapshot_for(conn.active_tab_id));
                Ok(())
            }
            ClientRequest::CreateBranch { branch_name, from_entry_id } => {
                self.require_edit(&rec)?;
                let name = branch_name.trim().to_string();
                if name.is_empty() || name.contains(char::is_whitespace) {
                    return Err("Branch names must be non-empty and contain no spaces".into());
                }
                if name.starts_with(inventia_protocol::cloud::LOCAL_BRANCH_PREFIX) {
                    return Err(format!("Branch names cannot start with \"{}\"", inventia_protocol::cloud::LOCAL_BRANCH_PREFIX));
                }
                let (from, origin) = {
                    let s = lock(&sess);
                    let from = match from_entry_id {
                        Some(id) => self.commit_for_entry(id)?,
                        None => s.head.clone().ok_or_else(|| "Nothing to branch from".to_string())?,
                    };
                    (from, s.branch().unwrap_or(&s.origin_branch).to_string())
                };
                match self.vault.apply_ref_ops(&doc_id, &[RefOp::SetBranch { name: name.clone(), expected: None, new: from }]) {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return Err(format!("Branch \"{name}\" already exists")),
                    Err(e) => return Err(e.to_string()),
                }
                self.sync.notify_local_commit(&doc_id);
                self.post(NodeEvent::DocRefsChanged { doc: doc_id.clone(), origin: None });
                self.bind(conn, &doc_id, &OpenTarget::Branch(name), Some(origin), true)
            }
            ClientRequest::SwitchBranch { branch_name } => {
                self.bind(conn, &doc_id, &OpenTarget::Branch(branch_name), None, true)
            }
            ClientRequest::CheckoutHistoryEntry { entry_id } => {
                let commit = self.commit_for_entry(entry_id)?;
                let origin = {
                    let s = lock(&sess);
                    s.branch().unwrap_or(&s.origin_branch).to_string()
                };
                if let Ok(ci) = self.vault.read_commit(&commit)
                    && ci.commit.active_tab_id != 0
                {
                    conn.active_tab_id = ci.commit.active_tab_id;
                }
                self.bind(conn, &doc_id, &OpenTarget::Commit(commit), Some(origin), true)
            }
            ClientRequest::RestoreHistoryEntry { entry_id } => {
                let commit = self.commit_for_entry(entry_id)?;
                let state = self.vault.state_at(&commit).map_err(|e| e.to_string())?;
                let tab_hint = self.vault.read_commit(&commit).map(|c| c.commit.active_tab_id).unwrap_or(0);
                let mut s = lock(&sess);
                if let Some(r) = &s.read_only_reason {
                    return Err(format!("Read-only: {r}"));
                }
                s.compute(WorkKind::Other, "Restore", 0, |s| s.engine.load_document_state(&state));
                if s.unfinished {
                    let steps: Vec<_> = Vec::new();
                    s.drop_uncommitted(self, &steps)?;
                    s.unfinished = false;
                    s.broadcast_snapshot_all();
                    return Err("Stopped: nothing was restored".into());
                }
                if tab_hint != 0 && s.engine.tabs.iter().any(|t| t.id == tab_hint) {
                    conn.active_tab_id = tab_hint;
                    s.engine.active_tab_default = tab_hint;
                    s.clients.set_active_tab(conn.id, tab_hint);
                }
                s.commit_engine(self, &format!("Restore to entry #{entry_id}"), CommitKind::Restore)?;
                s.broadcast_snapshot_all();
                Ok(())
            }
            ClientRequest::MergeBranch { source_branch, target_branch } => {
                self.merge(&rec, &source_branch, &target_branch, &[])?;
                conn.send(lock(&sess).snapshot_for(conn.active_tab_id));
                Ok(())
            }
            _ => Err("unsupported".into()),
        })();
        if let Err(e) = result {
            conn.error(e);
        }
    }

    /// Merge `source` into `target` (fast-forward when possible). Target sessions reload and
    /// broadcast. Returns a human readable summary.
    pub fn merge(&self, rec: &DocRecord, source: &str, target: &str, resolutions: &[(MergeItemKey, MergeSide)]) -> Result<String, String> {
        self.require_edit(rec)?;
        self.check_branch_visible(rec, source)?;
        self.check_branch_visible(rec, target)?;
        let doc = &rec.doc_id;
        let v = &self.vault;
        let e = |x: inventia_vault::VaultError| x.to_string();
        let (author_id, author_email) = self.author_for(rec);
        let mut msg = String::new();
        for _ in 0..4 {
            let s = v.branch_head(doc, source).map_err(e)?.ok_or_else(|| format!("Branch \"{source}\" not found"))?;
            let t = v.branch_head(doc, target).map_err(e)?.ok_or_else(|| format!("Branch \"{target}\" not found"))?;
            if s == t || v.is_ancestor(&s, &t).map_err(e)? {
                msg = format!("\"{target}\" already contains \"{source}\"");
                break;
            }
            if v.is_ancestor(&t, &s).map_err(e)? {
                match v.apply_ref_ops(doc, &[RefOp::SetBranch { name: target.to_string(), expected: Some(t), new: s }]).map_err(e)? {
                    Ok(()) => {
                        msg = format!("Fast-forwarded \"{target}\" to \"{source}\"");
                        break;
                    }
                    Err(_) => continue,
                }
            }
            let base = v.merge_base(&t, &s).map_err(e)?;
            let base_state = match &base {
                Some(b) => Some(v.state_at(b).map_err(e)?),
                None => None,
            };
            let ts = v.state_at(&t).map_err(e)?;
            let ss = v.state_at(&s).map_err(e)?;
            let merged = merge_states(base_state.as_ref(), &ts, &ss, resolutions);
            let meta = CommitMeta {
                author_id: author_id.clone(),
                author_email: author_email.clone(),
                message: format!("Merge branch \"{source}\" into \"{target}\""),
                kind: CommitKind::Merge,
                active_tab_id: ts.active_tab_id,
                extra_parents: vec![s.clone()],
            };
            match v.commit_state(doc, target, Some(&t), &merged.state, meta, false) {
                Ok(_) => {
                    msg = format!(
                        "Merged \"{source}\" into \"{target}\" ({} changes, {} conflicts resolved)",
                        merged.applied.len(),
                        merged.resolved_conflicts.len()
                    );
                    break;
                }
                Err(inventia_vault::VaultError::Conflict { .. }) => continue,
                Err(err) => return Err(err.to_string()),
            }
        }
        if msg.is_empty() {
            return Err("Merge failed: the target branch keeps moving, try again".into());
        }
        if let Ok(Some(c)) = v.kv_get(&format!("sync.conflict.{doc}"))
            && c == source
        {
            let _ = v.kv_set(&format!("sync.conflict.{doc}"), None);
        }
        let _ = v.touch_document(doc, &author_email);
        self.sync.notify_local_commit(doc);
        self.refresh_doc_sessions(doc, None);
        Ok(msg)
    }

    /// Reload / refresh every session of `doc` (head moved, refs or metadata changed) and update
    /// sessions of other documents that reference it. Locks one session at a time.
    pub fn refresh_doc_sessions(&self, doc: &str, origin: Option<&SessionKey>) {
        let rec = self.vault.get_document(doc).ok().flatten();
        for sess in self.sessions_of(|k| k.doc_id == doc && Some(k) != origin) {
            let mut s = lock(&sess);
            if let Some(r) = &rec
                && (*r != s.record || self.permissions_of(r) != s.perms)
            {
                s.set_record(self, r.clone());
            }
            let reloaded = match s.compute(WorkKind::Other, "Update from others", 0, |s| s.reload_if_moved(self)) {
                Ok(r) => r,
                Err(e) => {
                    warn!("Reload of {:?} failed: {e}", s.key);
                    false
                }
            };
            let changed = s.refresh_vc(self);
            if reloaded || changed {
                s.broadcast_snapshot_all();
            }
            if reloaded && let Some(ups) = s.take_changed_ref_updates(self) {
                s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups)));
            }
        }
        for sess in self.sessions_of(|k| k.doc_id != doc) {
            let mut s = lock(&sess);
            let (any, follows) = s.references_doc(doc);
            if !any {
                continue;
            }
            if follows {
                // Only tabs that reference the moved document (not every Part Studio).
                s.compute(WorkKind::Other, "Update linked parts", 0, |s| s.engine.rebuild_tabs_referencing(doc));
                s.broadcast_snapshot_all();
            }
            if let Some(ups) = s.take_changed_ref_updates(self) {
                s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups)));
            }
        }
    }

    fn process_event(&self, ev: NodeEvent) {
        match ev {
            NodeEvent::DocRefsChanged { doc, origin } => self.refresh_doc_sessions(&doc, origin.as_ref()),
            NodeEvent::Left(key) => {
                let sess = lock(&self.sessions).get(&key).cloned();
                if let Some(sess) = sess {
                    self.finish_drags(&mut lock(&sess));
                    self.close_if_unused(&key, &sess);
                }
            }
            NodeEvent::Simulation(key) => {
                let sess = lock(&self.sessions).get(&key).cloned();
                if let Some(sess) = sess {
                    let mut s = lock(&sess);
                    if s.engine.poll_simulations() {
                        s.broadcast_snapshot_all();
                    }
                }
            }
            NodeEvent::Sync(n) => match n {
                SyncNotice::RemotesChanged => {
                    // A sign-in / sign-out changes whose permissions apply.
                    for sess in self.sessions_of(|_| true) {
                        let mut s = lock(&sess);
                        if let Some(rec) = self.vault.get_document(&s.key.doc_id).ok().flatten() {
                            let info_before = s.perms;
                            self.refresh_session_record(&mut s, &rec);
                            if info_before != s.perms {
                                let info = self.doc_info(&s.record);
                                s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::DocumentChanged(info)));
                            }
                        }
                    }
                    let list = self.sync.remote_infos();
                    let conns: Vec<mpsc::Sender<ServerResponse>> = lock(&self.conns).values().map(|c| c.tx.clone()).collect();
                    for tx in conns {
                        let _ = tx.send(ServerResponse::Cloud(CloudResponse::Remotes(list.clone())));
                    }
                }
                SyncNotice::DocSyncState(doc) => {
                    for sess in self.sessions_of(|k| k.doc_id == doc) {
                        let mut s = lock(&sess);
                        s.refresh_vc(self);
                        let state = s.engine.sync_state.clone().unwrap_or(DocSyncState::Synced);
                        let remote = self.sync.remote_info(&s.record.remote_id);
                        s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::SyncStatus { doc_id: doc.clone(), state, remote }));
                    }
                }
                SyncNotice::BranchesChanged(doc) => self.refresh_doc_sessions(&doc, None),
                SyncNotice::ObjectsArrived(doc) => {
                    for sess in self.sessions_of(|_| true) {
                        let mut s = lock(&sess);
                        let pending = s.engine.xref_pending.swap(false, Ordering::Relaxed);
                        let (refs, _) = s.references_doc(&doc);
                        if pending {
                            s.compute(WorkKind::Other, "Update linked parts", 0, |s| s.engine.rebuild_all());
                            s.broadcast_snapshot_all();
                        }
                        if (pending || refs)
                            && let Some(ups) = s.take_changed_ref_updates(self)
                        {
                            s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups)));
                        }
                    }
                }
                SyncNotice::Presence(doc, p) => {
                    let now = util::now_ms();
                    for sess in self.sessions_of(|k| k.doc_id == doc) {
                        let mut s = lock(&sess);
                        if p.left {
                            s.presence.remove(&p.session_id);
                        } else {
                            s.presence.insert(p.session_id.clone(), ((*p).clone(), now));
                        }
                        let list = s.presence_list();
                        s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::Presence(list)));
                    }
                }
                SyncNotice::TeamsChanged(remote_id) => {
                    // Off the event thread: listing the teams is a hub round trip.
                    let sync = Arc::clone(&self.sync);
                    let conns: Vec<mpsc::Sender<ServerResponse>> = lock(&self.conns).values().map(|c| c.tx.clone()).collect();
                    let spawned = thread::Builder::new().name("node-teams".into()).spawn(move || {
                        match sync.request(&remote_id, SyncRequestBody::ListTeams, REQUEST_TIMEOUT) {
                            Ok(SyncReplyBody::Teams(teams)) => {
                                let msg = ServerResponse::Cloud(CloudResponse::Teams { remote_id, teams });
                                for tx in conns {
                                    let _ = tx.send(msg.clone());
                                }
                            }
                            Ok(other) => info!("Team refresh of {remote_id} failed: {}", crate::sync::reply_error(&other).unwrap_or_default()),
                            Err(e) => info!("Team refresh of {remote_id} failed: {e}"),
                        }
                    });
                    if let Err(e) = spawned {
                        warn!("cannot spawn the team refresh thread: {e}");
                    }
                }
                SyncNotice::DocumentChanged(doc) => {
                    let Some(rec) = self.vault.get_document(&doc).ok().flatten() else { return };
                    let info = self.doc_info(&rec);
                    for sess in self.sessions_of(|k| k.doc_id == doc) {
                        let mut s = lock(&sess);
                        let was_ro = s.read_only_reason.is_some();
                        s.set_record(self, rec.clone());
                        s.refresh_vc(self);
                        s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::DocumentChanged(info.clone())));
                        if was_ro != s.read_only_reason.is_some() {
                            s.broadcast_snapshot_all();
                        }
                    }
                }
            },
        }
    }

    // ---- cloud requests ----------------------------------------------------------------------

    fn handle_cloud(&self, conn: &mut Conn, req: CloudRequest) {
        if conn.remote
            && let Some(message) = remote_cloud_refusal(&req)
        {
            conn.cloud(CloudResponse::Error { message: message.into() });
            return;
        }
        match self.cloud_inner(conn, req) {
            Ok(Some(resp)) => {
                conn.cloud(resp);
            }
            Ok(None) => {}
            Err(e) => {
                conn.cloud(CloudResponse::Error { message: e });
            }
        }
    }

    fn proxy(&self, remote_id: &str, body: SyncRequestBody) -> Result<SyncReplyBody, String> {
        match self.sync.request(remote_id, body, REQUEST_TIMEOUT)? {
            SyncReplyBody::Error { message, .. } => Err(message),
            other => Ok(other),
        }
    }

    fn list_teams(&self, remote_id: &str) -> Result<CloudResponse, String> {
        match self.proxy(remote_id, SyncRequestBody::ListTeams)? {
            SyncReplyBody::Teams(teams) => Ok(CloudResponse::Teams { remote_id: remote_id.to_string(), teams }),
            _ => Err("Unexpected reply from server".into()),
        }
    }

    fn team_op(&self, remote_id: &str, body: SyncRequestBody) -> Result<Option<CloudResponse>, String> {
        match self.proxy(remote_id, body)? {
            SyncReplyBody::Teams(teams) => Ok(Some(CloudResponse::Teams { remote_id: remote_id.to_string(), teams })),
            _ => self.list_teams(remote_id).map(Some),
        }
    }

    fn doc_record(&self, doc_id: &str) -> Result<DocRecord, String> {
        self.sync.discover_document(doc_id).ok_or_else(|| "Document not found".to_string())
    }

    fn require_bound(&self, conn: &mut Conn) -> Result<(SessionRef, DocRecord), String> {
        if conn.session.is_none() {
            return Err("No document is open".into());
        }
        self.bound_doc(conn)
    }

    fn history_entries(&self, rec: &DocRecord, head: &str, branch: &str, before: Option<u64>, limit: usize) -> Result<(Vec<HistoryEntry>, bool), String> {
        let limit = limit.clamp(1, 1000);
        let mut log = self.vault.log(head, before, limit + 1).map_err(|e| e.to_string())?;
        let has_more = log.len() > limit;
        log.truncate(limit);
        let refs = self.vault.refs(&rec.doc_id).map_err(|e| e.to_string())?;
        let entries = log
            .into_iter()
            .map(|c| {
                let tags: Vec<String> = refs.versions.iter().filter(|v| v.commit == c.hash).map(|v| v.name.clone()).collect();
                HistoryEntry {
                    id: c.seq,
                    branch_name: branch.to_string(),
                    label: c.commit.message.clone(),
                    author_email: c.commit.author_email.clone(),
                    timestamp_str: util::format_timestamp_ms(c.commit.timestamp_ms),
                    version_tag: if tags.is_empty() { None } else { Some(tags.join(", ")) },
                    active_tab_id: c.commit.active_tab_id,
                }
            })
            .collect();
        Ok((entries, has_more))
    }

    fn versions(&self, doc_id: &str) -> Result<Vec<VersionInfo>, String> {
        let refs = self.vault.refs(doc_id).map_err(|e| e.to_string())?;
        let mut out: Vec<VersionInfo> = refs
            .versions
            .into_iter()
            .map(|v| VersionInfo {
                entry_id: self.vault.read_commit(&v.commit).map(|c| c.seq).unwrap_or(0),
                name: v.name,
                description: v.description,
                commit: v.commit,
                created_by: v.created_by,
                created_at_ms: v.created_at_ms,
                branch: v.branch,
            })
            .collect();
        out.sort_by_key(|v| std::cmp::Reverse(v.created_at_ms));
        Ok(out)
    }

    /// Outline (tabs, parts, configurable variables with their defaults, versions) of a document
    /// evaluated at `target` (fetching from the hub when needed).
    pub fn document_outline(&self, doc_id: &str, target: &OpenTarget) -> Result<DocumentOutline, String> {
        let rec = self.doc_record(doc_id)?;
        if !self.permissions_of(&rec).can_view() {
            return Err("You do not have access to this document".into());
        }
        let commit = match self.resolve_target_commit(doc_id, target) {
            Ok(c) => c,
            Err(_) if rec.remote_id != LOCAL_REMOTE_ID => {
                self.sync.ensure_available_blocking(doc_id, None)?;
                self.resolve_target_commit(doc_id, target)?
            }
            Err(e) => return Err(e),
        };
        if self.vault.state_at(&commit).is_err() {
            self.sync.ensure_available_blocking(doc_id, Some(&commit))?;
        }
        let state = self.vault.state_at(&commit).map_err(|e| e.to_string())?;
        let mut info = self.doc_info(&rec);
        info.tab_count = state.tabs.len() as u32;
        let refs = self.vault.refs(doc_id).map_err(|e| e.to_string())?;
        let tabs = self.resolver.outline_tabs(doc_id, &commit, &state);
        let branches = refs.branches.into_iter().filter(|(n, _)| self.sync.branch_visible(&rec, n)).collect();
        Ok(DocumentOutline { info, commit, branches, versions: self.versions(doc_id)?, tabs })
    }

    /// Create a named version at the head of a document's default branch without opening it
    /// (works for local-only documents and offline; synced documents push the version later).
    /// An empty name picks the next free `V<n>`. Returns the version name.
    pub fn create_document_version(&self, doc_id: &str, name: &str, description: &str) -> Result<String, String> {
        let rec = self.doc_record(doc_id)?;
        self.require_edit(&rec)?;
        let branch = rec.default_branch.clone();
        let head = match self.vault.branch_head(doc_id, &branch).map_err(|e| e.to_string())? {
            Some(h) => h,
            None if rec.remote_id != LOCAL_REMOTE_ID => {
                self.sync.ensure_available_blocking(doc_id, None)?;
                self.vault
                    .branch_head(doc_id, &branch)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Branch \"{branch}\" not found"))?
            }
            None => return Err(format!("Branch \"{branch}\" not found")),
        };
        let existing = self.vault.refs(doc_id).map_err(|e| e.to_string())?.versions;
        let name = match name.trim() {
            "" => (1..)
                .map(|n| format!("V{n}"))
                .find(|n| !existing.iter().any(|v| &v.name == n))
                .unwrap_or_else(|| "V1".into()),
            n => n.to_string(),
        };
        let version = VersionRef {
            name: name.clone(),
            description: description.to_string(),
            commit: head,
            created_by: self.author_for(&rec).1,
            created_at_ms: util::now_ms(),
            branch,
        };
        match self.vault.apply_ref_ops(doc_id, &[RefOp::CreateVersion { version }]) {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(format!("A version named \"{name}\" already exists")),
            Err(e) => return Err(e.to_string()),
        }
        self.sync.notify_local_commit(doc_id);
        self.refresh_doc_sessions(doc_id, None);
        Ok(name)
    }

    fn resolve_target_commit(&self, doc_id: &str, target: &OpenTarget) -> Result<String, String> {
        match target {
            OpenTarget::Branch(b) => self
                .vault
                .branch_head(doc_id, b)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Branch \"{b}\" not found")),
            OpenTarget::Version(name) => {
                let refs = self.vault.refs(doc_id).map_err(|e| e.to_string())?;
                refs.versions.into_iter().find(|v| &v.name == name).map(|v| v.commit).ok_or_else(|| format!("Version \"{name}\" not found"))
            }
            OpenTarget::Commit(h) => Ok(h.clone()),
        }
    }

    fn matches_filter(&self, info: &DocumentInfo, filter: &DocFilter) -> bool {
        let q = filter.search.trim().to_lowercase();
        if !q.is_empty() {
            let owner = match &info.owner {
                DocOwner::User { email, .. } => email.to_lowercase(),
                DocOwner::Team { name, .. } => name.to_lowercase(),
            };
            if !info.name.to_lowercase().contains(&q) && !info.description.to_lowercase().contains(&q) && !owner.contains(&q) {
                return false;
            }
        }
        if let Some(r) = &filter.remote_id
            && r != &info.remote_id
        {
            return false;
        }
        if filter.scope == DocScope::Trash {
            return info.trashed;
        }
        if info.trashed {
            return false;
        }
        let mine = match &info.owner {
            DocOwner::User { user_id, .. } => {
                info.remote_id == LOCAL_REMOTE_ID
                    || user_id == "local"
                    || self.sync.user_of(&info.remote_id).is_some_and(|u| &u.user_id == user_id)
            }
            DocOwner::Team { .. } => false,
        };
        match &filter.scope {
            DocScope::Recent | DocScope::All | DocScope::Trash => true,
            DocScope::Mine => mine,
            DocScope::SharedWithMe => !mine && info.remote_id != LOCAL_REMOTE_ID,
            DocScope::Team(t) => matches!(&info.owner, DocOwner::Team { team_id, .. } if team_id == t),
            DocScope::Public => info.is_public,
            DocScope::Libraries => info.is_library,
        }
    }

    fn list_documents(&self, filter: DocFilter) -> Result<CloudResponse, String> {
        let mut docs: Vec<DocumentInfo> = Vec::new();
        let mut seen: HashSet<DocId> = HashSet::new();
        let mut offline: Vec<RemoteId> = Vec::new();
        let mut online: HashSet<RemoteId> = HashSet::new();
        for r in self.sync.remote_infos() {
            if filter.remote_id.as_ref().is_some_and(|x| x != &r.remote_id) {
                continue;
            }
            if !self.sync.is_online(&r.remote_id) {
                offline.push(r.remote_id.clone());
                continue;
            }
            match self.sync.request(&r.remote_id, SyncRequestBody::ListDocuments { filter: filter.clone() }, REQUEST_TIMEOUT) {
                Ok(SyncReplyBody::Documents(list)) => {
                    online.insert(r.remote_id.clone());
                    for hub_info in list {
                        let rec = self.sync.cache_document_info(&r.remote_id, &hub_info);
                        let info = self.doc_info(&rec);
                        if seen.insert(info.doc_id.clone()) {
                            docs.push(info);
                        }
                    }
                }
                _ => offline.push(r.remote_id.clone()),
            }
        }
        for rec in self.vault.list_documents().map_err(|e| e.to_string())? {
            if seen.contains(&rec.doc_id) {
                continue;
            }
            // Online hubs filtered server-side; only add their docs still waiting for upload.
            if online.contains(&rec.remote_id) && !matches!(self.sync.doc_state(&rec), DocSyncState::PendingUpload { .. }) {
                continue;
            }
            if rec.remote_id != LOCAL_REMOTE_ID && !self.permissions_of(&rec).can_view() {
                continue;
            }
            let info = self.doc_info(&rec);
            if self.matches_filter(&info, &filter) && seen.insert(info.doc_id.clone()) {
                docs.push(info);
            }
        }
        if filter.scope == DocScope::Recent {
            docs.sort_by_key(|d| std::cmp::Reverse(d.modified_at_ms));
            docs.truncate(100);
        } else {
            docs.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.doc_id.cmp(&b.doc_id)));
        }
        Ok(CloudResponse::Documents { filter, docs, offline_remotes: offline })
    }

    fn cloud_inner(&self, conn: &mut Conn, req: CloudRequest) -> Result<Option<CloudResponse>, String> {
        use CloudRequest as C;
        match req {
            // ---- remotes & accounts
            C::ListRemotes => Ok(Some(CloudResponse::Remotes(self.sync.remote_infos()))),
            C::AddRemote { name, address } => {
                self.sync.add_remote(&name, &address)?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::RemoveRemote { remote_id } => {
                self.sync.remove_remote(&remote_id)?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::Register { remote_id, email, display_name, password } => {
                self.sync.authenticate(&remote_id, &email, &password, Some(&display_name))?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::Login { remote_id, email, password } => {
                self.sync.authenticate(&remote_id, &email, &password, None)?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::Logout { remote_id } => {
                self.sync.logout(&remote_id)?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::ChangePassword { remote_id, current_password, new_password } => {
                self.sync.change_password(&remote_id, &current_password, &new_password)?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::UpdateProfile { remote_id, patch } => {
                self.sync.update_profile(&remote_id, patch)?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::StartLocalHub { port, data_dir, lan_visible } => {
                self.start_local_hub(port, data_dir, lan_visible)?;
                Ok(Some(CloudResponse::Remotes(self.sync.remote_infos())))
            }
            C::StopLocalHub => {
                match lock(&self.local_hub).take() {
                    Some(mut child) => {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    None => return Err("No hub was started by this node".into()),
                }
                Ok(Some(CloudResponse::Ack { message: "Local hub stopped".into() }))
            }

            // ---- teams (proxied)
            C::ListTeams { remote_id } => self.list_teams(&remote_id).map(Some),
            C::CreateTeam { remote_id, name, description } => {
                self.team_op(&remote_id, SyncRequestBody::CreateTeam { name, description })
            }
            C::UpdateTeam { remote_id, team_id, name, description } => {
                self.team_op(&remote_id, SyncRequestBody::UpdateTeam { team_id, name, description })
            }
            C::DeleteTeam { remote_id, team_id } => self.team_op(&remote_id, SyncRequestBody::DeleteTeam { team_id }),
            C::AddTeamMember { remote_id, team_id, email, role } => {
                self.team_op(&remote_id, SyncRequestBody::AddTeamMember { team_id, email, role })
            }
            C::SetTeamMemberRole { remote_id, team_id, user_id, role } => {
                self.team_op(&remote_id, SyncRequestBody::SetTeamMemberRole { team_id, user_id, role })
            }
            C::RemoveTeamMember { remote_id, team_id, user_id } => {
                self.team_op(&remote_id, SyncRequestBody::RemoveTeamMember { team_id, user_id })
            }
            C::SearchUsers { remote_id, query } => match self.proxy(&remote_id, SyncRequestBody::SearchUsers { query })? {
                SyncReplyBody::Users(users) => Ok(Some(CloudResponse::Users { remote_id, users })),
                _ => Err("Unexpected reply from server".into()),
            },

            // ---- documents
            C::ListDocuments { filter } => self.list_documents(filter).map(Some),
            C::CreateDocument { name, description, remote_id, owner } => {
                let rec = self.create_document(
                    &name,
                    &description,
                    &remote_id,
                    owner,
                    &ServerEngine::initial_document_state(),
                    "Initial Document",
                )?;
                Ok(Some(CloudResponse::DocumentCreated(self.doc_info(&rec))))
            }
            C::OpenDocument { doc_id, target } => {
                self.bind(conn, &doc_id, &target, None, true)?;
                Ok(None)
            }
            C::OpenDocumentLink { link } => {
                let link = DocumentLink::parse(&link).ok_or_else(|| "This is not an Inventia document link".to_string())?;
                // An account node never connects anywhere new: the document is looked up on its
                // one hub, whatever address the link names.
                let remote_id = if conn.remote {
                    self.sync.remote_infos().into_iter().next().map(|r| r.remote_id).ok_or_else(|| "No server".to_string())?
                } else {
                    self.sync.add_remote("", &link.address)?
                };
                let rec = self.sync.fetch_linked_document(&remote_id, &link.doc_id)?;
                self.bind(conn, &rec.doc_id, &OpenTarget::Branch(rec.default_branch.clone()), None, true)?;
                Ok(None)
            }
            C::CloseDocument => {
                self.unbind(conn);
                Ok(Some(CloudResponse::DocumentClosed))
            }
            C::UpdateDocument { doc_id, patch } => {
                let rec = self.doc_record(&doc_id)?;
                let new_rec = if rec.remote_id == LOCAL_REMOTE_ID || self.sync.pending_upload(&doc_id) {
                    // Local documents, and hub documents still waiting for their first upload
                    // (the hub does not know them yet): the local record is the truth.
                    // A trashed one is not uploaded until it is restored.
                    self.vault.update_document(&doc_id, &patch, &self.author_for(&rec).1).map_err(|e| e.to_string())?
                } else {
                    let trashing = patch.trashed == Some(true);
                    match self.sync.request(&rec.remote_id, SyncRequestBody::UpdateDocument { doc_id: doc_id.clone(), patch }, REQUEST_TIMEOUT)? {
                        SyncReplyBody::Error { code: SyncErrorCode::NotFound, .. } => {
                            // The hub no longer knows it (deleted or purged): drop the cached
                            // copy from the listings instead of failing; trashing it succeeds.
                            let gone = self.sync.forget_document(&doc_id).unwrap_or(rec);
                            self.post(NodeEvent::Sync(SyncNotice::DocumentChanged(doc_id)));
                            return if trashing {
                                Ok(Some(CloudResponse::DocumentChanged(self.doc_info(&gone))))
                            } else {
                                Err("This document no longer exists on its server".into())
                            };
                        }
                        SyncReplyBody::Error { message, .. } => return Err(message),
                        SyncReplyBody::Document(info) => self.sync.cache_document_info(&rec.remote_id, &info),
                        _ => match self.proxy(&rec.remote_id, SyncRequestBody::GetDocument { doc_id: doc_id.clone() })? {
                            SyncReplyBody::Document(info) => self.sync.cache_document_info(&rec.remote_id, &info),
                            _ => rec,
                        },
                    }
                };
                self.post(NodeEvent::Sync(SyncNotice::DocumentChanged(doc_id)));
                Ok(Some(CloudResponse::DocumentChanged(self.doc_info(&new_rec))))
            }
            C::CopyDocument { doc_id, new_name, remote_id, owner } => {
                let rec = self.doc_record(&doc_id)?;
                if !self.permissions_of(&rec).contains(Permissions::COPY) {
                    return Err("You do not have permission to copy this document".into());
                }
                if self.vault.branch_head(&doc_id, &rec.default_branch).ok().flatten().is_none() {
                    self.sync.ensure_available_blocking(&doc_id, None)?;
                }
                let head = self
                    .vault
                    .branch_head(&doc_id, &rec.default_branch)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "Document is not available offline".to_string())?;
                let state = self.vault.state_at(&head).map_err(|e| e.to_string())?;
                let name = if new_name.trim().is_empty() { format!("Copy of {}", rec.name) } else { new_name };
                let new_rec = self.create_document(&name, &rec.description, &remote_id, owner, &state, &format!("Copied from \"{}\"", rec.name))?;
                Ok(Some(CloudResponse::DocumentCreated(self.doc_info(&new_rec))))
            }
            C::MoveDocumentToRemote { doc_id, remote_id, owner } => {
                let mut rec = self.doc_record(&doc_id)?;
                if rec.remote_id != LOCAL_REMOTE_ID {
                    return Err("Only local documents can be moved to a server".into());
                }
                if self.sync.remote_info(&remote_id).is_none() {
                    return Err("Unknown server".into());
                }
                rec.remote_id = remote_id;
                rec.owner = owner;
                rec.available_offline = true;
                self.vault.upsert_document(&rec).map_err(|e| e.to_string())?;
                self.sync.set_my_permissions(&doc_id, &rec.remote_id, Some(Permissions::ALL));
                self.sync.mark_pending_upload(&doc_id);
                self.post(NodeEvent::Sync(SyncNotice::DocumentChanged(doc_id)));
                Ok(Some(CloudResponse::DocumentChanged(self.doc_info(&rec))))
            }
            C::PurgeDocument { doc_id } => {
                let rec = self.doc_record(&doc_id)?;
                if !self.sessions_of(|k| k.doc_id == doc_id).is_empty() {
                    return Err("Close the document everywhere before deleting it".into());
                }
                if rec.remote_id == LOCAL_REMOTE_ID {
                    if !rec.trashed {
                        return Err("Move the document to the trash first".into());
                    }
                } else {
                    self.proxy(&rec.remote_id, SyncRequestBody::PurgeDocument { doc_id: doc_id.clone() })?;
                }
                self.vault.delete_document(&doc_id).map_err(|e| e.to_string())?;
                Ok(Some(CloudResponse::Ack { message: format!("\"{}\" deleted", rec.name) }))
            }
            C::SetAvailableOffline { doc_id, available } => {
                let mut rec = self.doc_record(&doc_id)?;
                rec.available_offline = available;
                self.vault.upsert_document(&rec).map_err(|e| e.to_string())?;
                if available {
                    self.sync.sync_now(&doc_id);
                }
                Ok(Some(CloudResponse::DocumentChanged(self.doc_info(&rec))))
            }
            C::GetShares { doc_id } => {
                let rec = self.doc_record(&doc_id)?;
                if rec.remote_id == LOCAL_REMOTE_ID {
                    return Ok(Some(CloudResponse::Shares { doc_id, owner: rec.owner, entries: Vec::new() }));
                }
                match self.proxy(&rec.remote_id, SyncRequestBody::GetShares { doc_id })? {
                    SyncReplyBody::Shares { doc_id, owner, entries } => Ok(Some(CloudResponse::Shares { doc_id, owner, entries })),
                    _ => Err("Unexpected reply from server".into()),
                }
            }
            C::SetShare { doc_id, principal, permissions } => {
                let rec = self.doc_record(&doc_id)?;
                if rec.remote_id == LOCAL_REMOTE_ID {
                    return Err("Move the document to a server to share it".into());
                }
                match self.proxy(&rec.remote_id, SyncRequestBody::SetShare { doc_id: doc_id.clone(), principal, permissions })? {
                    SyncReplyBody::Shares { doc_id, owner, entries } => Ok(Some(CloudResponse::Shares { doc_id, owner, entries })),
                    _ => match self.proxy(&rec.remote_id, SyncRequestBody::GetShares { doc_id })? {
                        SyncReplyBody::Shares { doc_id, owner, entries } => Ok(Some(CloudResponse::Shares { doc_id, owner, entries })),
                        _ => Err("Unexpected reply from server".into()),
                    },
                }
            }
            C::SyncNow { doc_id } => {
                let doc = match doc_id {
                    Some(d) => d,
                    None => conn.key.as_ref().map(|k| k.doc_id.clone()).ok_or_else(|| "No document is open".to_string())?,
                };
                self.sync.sync_now(&doc);
                Ok(Some(CloudResponse::Ack { message: "Sync started".into() }))
            }

            // ---- version control of the open document
            C::GetHistory { branch, before_entry_id, limit } => {
                let (sess, rec) = self.require_bound(conn)?;
                if let Some(b) = &branch {
                    self.check_branch_visible(&rec, b)?;
                }
                let (head, branch_name) = match branch {
                    Some(b) => (
                        self.vault.branch_head(&rec.doc_id, &b).map_err(|e| e.to_string())?.ok_or_else(|| format!("Branch \"{b}\" not found"))?,
                        b,
                    ),
                    None => {
                        let s = lock(&sess);
                        (s.head.clone().ok_or_else(|| "No history".to_string())?, s.branch().unwrap_or(&s.origin_branch).to_string())
                    }
                };
                let (entries, has_more) = self.history_entries(&rec, &head, &branch_name, before_entry_id, limit.max(1) as usize)?;
                Ok(Some(CloudResponse::History { branch: branch_name, entries, has_more }))
            }
            C::ListVersions => {
                let (_, rec) = self.require_bound(conn)?;
                Ok(Some(CloudResponse::Versions(self.versions(&rec.doc_id)?)))
            }
            C::CreateVersionAt { name, description, entry_id } => {
                let (sess, rec) = self.require_bound(conn)?;
                self.create_version(&rec, &sess, &name, &description, entry_id)?;
                Ok(Some(CloudResponse::Versions(self.versions(&rec.doc_id)?)))
            }
            C::DeleteBranch { branch_name } => {
                let (_, rec) = self.require_bound(conn)?;
                self.require_edit(&rec)?;
                self.check_branch_visible(&rec, &branch_name)?;
                if branch_name == rec.default_branch {
                    return Err("The default branch cannot be deleted".into());
                }
                let key = SessionKey { doc_id: rec.doc_id.clone(), target: TargetKey::Branch(branch_name.clone()) };
                if lock(&self.sessions).contains_key(&key) {
                    return Err(format!("Branch \"{branch_name}\" is open (by you or a collaborator); switch away first"));
                }
                let head = self
                    .vault
                    .branch_head(&rec.doc_id, &branch_name)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Branch \"{branch_name}\" not found"))?;
                match self.vault.apply_ref_ops(&rec.doc_id, &[RefOp::DeleteBranch { name: branch_name.clone(), expected: head }]) {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return Err("The branch changed meanwhile; try again".into()),
                    Err(e) => return Err(e.to_string()),
                }
                if rec.remote_id != LOCAL_REMOTE_ID {
                    self.sync.queue_branch_delete(&rec.doc_id, &branch_name);
                }
                self.refresh_doc_sessions(&rec.doc_id, None);
                Ok(Some(CloudResponse::Ack { message: format!("Branch \"{branch_name}\" deleted") }))
            }
            C::PreviewMerge { source_branch, target_branch } => {
                let (_, rec) = self.require_bound(conn)?;
                self.check_branch_visible(&rec, &source_branch)?;
                self.check_branch_visible(&rec, &target_branch)?;
                let v = &self.vault;
                let e = |x: inventia_vault::VaultError| x.to_string();
                let s = v.branch_head(&rec.doc_id, &source_branch).map_err(e)?.ok_or_else(|| format!("Branch \"{source_branch}\" not found"))?;
                let t = v.branch_head(&rec.doc_id, &target_branch).map_err(e)?.ok_or_else(|| format!("Branch \"{target_branch}\" not found"))?;
                let up_to_date = s == t || v.is_ancestor(&s, &t).map_err(e)?;
                let fast_forward = !up_to_date && v.is_ancestor(&t, &s).map_err(e)?;
                let base = v.merge_base(&t, &s).map_err(e)?;
                let base_state = match &base {
                    Some(b) => Some(v.state_at(b).map_err(e)?),
                    None => None,
                };
                let ts = v.state_at(&t).map_err(e)?;
                let ss = v.state_at(&s).map_err(e)?;
                let mut preview = preview_merge(base_state.as_ref(), &ts, &ss, &source_branch, &target_branch);
                preview.base_commit = base;
                preview.up_to_date = up_to_date;
                preview.fast_forward = fast_forward;
                if up_to_date {
                    preview.incoming.clear();
                    preview.conflicts.clear();
                }
                Ok(Some(CloudResponse::MergePreview(preview)))
            }
            C::Merge { source_branch, target_branch, resolutions } => {
                let (_, rec) = self.require_bound(conn)?;
                let msg = self.merge(&rec, &source_branch, &target_branch, &resolutions)?;
                Ok(Some(CloudResponse::Ack { message: msg }))
            }

            // ---- cross-document insert
            C::GetDocumentOutline { doc_id, target } => Ok(Some(CloudResponse::Outline(self.document_outline(&doc_id, &target)?))),
            C::CreateDocumentVersion { doc_id, name, description } => {
                let name = self.create_document_version(&doc_id, &name, &description)?;
                Ok(Some(CloudResponse::Outline(self.document_outline(&doc_id, &OpenTarget::Version(name))?)))
            }
            C::UpdateExternalReference { item_id, is_instance, new_ref } => {
                let (sess, _rec) = self.require_bound(conn)?;
                self.sync.discover_document(&new_ref.doc_id).ok_or_else(|| "Referenced document not found".to_string())?;
                self.resolver.link_permission(&new_ref.doc_id)?;
                self.prefetch_ref_blocking(&new_ref)?;
                let uri = new_ref.to_uri();
                // Keep the displayed version tag in sync with the new pin (live links: none).
                let new_tag = if new_ref.follow_branch.is_some() {
                    None
                } else {
                    self.resolver.version_name_at(&new_ref.doc_id, &new_ref.commit)
                };
                let mut s = lock(&sess);
                if let Some(r) = &s.read_only_reason {
                    return Err(format!("Read-only: {r}"));
                }
                let mut found_tab = None;
                let mut name = String::new();
                for t in &mut s.engine.tabs {
                    if is_instance {
                        if let Some(i) = t.assembly_instances.iter_mut().find(|i| i.instance_id == item_id) {
                            i.external_doc_path = Some(uri.clone());
                            i.source_version_tag = new_tag.clone();
                            name = i.name.clone();
                            found_tab = Some(t.id);
                            break;
                        }
                    } else if let Some(FeatureNode::Derived(d)) = t.features.iter_mut().find(|f| f.id() == item_id) {
                        d.external_doc_path = Some(uri.clone());
                        d.source_version_tag = new_tag.clone();
                        name = d.name.clone();
                        found_tab = Some(t.id);
                        break;
                    }
                }
                let Some(tab_id) = found_tab else { return Err(format!("Reference #{item_id} not found")) };
                s.engine.epoch += 1;
                if !is_instance {
                    s.compute(WorkKind::Other, "Update linked parts", 0, |s| s.engine.rebuild_tab(tab_id));
                }
                s.commit_engine(self, &format!("Update reference \"{name}\""), CommitKind::Edit)?;
                s.broadcast_snapshot_all();
                if let Some(ups) = s.take_changed_ref_updates(self) {
                    s.clients.send_to_all(&ServerResponse::Cloud(CloudResponse::ReferenceUpdates(ups)));
                }
                Ok(Some(CloudResponse::Ack { message: format!("Updated \"{name}\"") }))
            }
        }
    }

    /// `true` while a hub started by this node runs.
    fn hosts_hub(&self) -> bool {
        lock(&self.local_hub).as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    fn start_local_hub(&self, port: u16, data_dir: Option<String>, lan_visible: bool) -> Result<(), String> {
        let port = if port == 0 { inventia_protocol::cloud::DEFAULT_HUB_PORT } else { port };
        {
            let mut guard = lock(&self.local_hub);
            if let Some(child) = guard.as_mut()
                && matches!(child.try_wait(), Ok(None))
            {
                return Err("A hub started by this node is already running".into());
            }
            let bind = if lan_visible { "0.0.0.0" } else { "127.0.0.1" };
            let dir = data_dir.unwrap_or_else(|| self.config.resolved_data_dir().join("hub").to_string_lossy().into_owned());
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let child = std::process::Command::new(exe)
                .args(["--hub", "--bind", &format!("{bind}:{port}"), "--data", &dir])
                .stdin(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Could not start the hub: {e}"))?;
            *guard = Some(child);
        }
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let t0 = Instant::now();
        while TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_err() {
            if t0.elapsed() > Duration::from_secs(8) {
                return Err("The hub did not start listening in time".into());
            }
            thread::sleep(Duration::from_millis(150));
        }
        self.sync.add_remote("This computer", &format!("127.0.0.1:{port}"))?;
        Ok(())
    }

    /// Number of live document sessions (diagnostics / tests).
    pub fn session_count(&self) -> usize {
        lock(&self.sessions).len()
    }
}
