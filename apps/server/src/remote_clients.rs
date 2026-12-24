//! **Remote clients** (web gateway tabs, LAN clients of a node started with
//! `--allow-remote`): a client on another machine never acts as the serving process's user. It
//! must first sign in with an account of one hub, which this module verifies with that hub
//! itself; the client then runs on that account's **account node** (`Node::open` without a
//! listener, vault in `<accounts_dir>/<user id>/`), signed in to the hub with the verified session
//! (`SyncManager::adopt_session`). Permissions, commit authors and pushes are that account's, so
//! the hub's checks apply unchanged. One code path for both front-ends:
//!
//! * [`AccountHost::sign_in`]: pre-auth phase over any [`ClientLink`] (framed TCP / TLS for node
//!   clients, binary WebSocket messages for the gateway). Only `Ping` and `GatewayAuth`; messages
//!   capped at `PRE_AUTH_MAX_FRAME_BYTES`, idle timeout [`PRE_AUTH_IDLE`], signed in within
//!   [`PRE_AUTH_DEADLINE`] (Pings do not extend it), at most `MAX_GATEWAY_AUTH_ATTEMPTS`
//!   failures per connection. Failed sign-ins back off **per client IP
//!   address** with the hub's own `AuthThrottle` (same constants): the hub cannot do it, because
//!   it sees this process's address for every client (loopback for the gateway).
//! * [`AccountHost::admit`]: the accept loop takes a pre-auth slot before it starts a
//!   thread: at most [`PRE_AUTH_MAX_CONNECTIONS`] connections are signing in at once, at most
//!   [`PRE_AUTH_MAX_PER_IP`] per non-loopback address; others are closed at once. A slot lasts
//!   until sign-in, at most [`PRE_AUTH_DEADLINE`] from the accept (TLS and WebSocket handshakes
//!   included): the reaper closes overdue sockets, so trickled bytes or WebSocket control
//!   frames cannot stretch it. This bounds what silent or never-signing-in peers can hold.
//! * [`AccountHost::serve`]: `node::serve_client` on the account node with the remote
//!   restrictions (`ServeOptions::remote`: no server file paths, no Python, no server-list /
//!   account changes, no local documents); ends when the hub revokes the session.
//! * Account nodes with no connection for [`ACCOUNT_IDLE`] are stopped by the reaper thread.
//! * Starting a host disables Python custom features and path-based STEP imports for the whole
//!   process: a document shared by another account must never run code or read files here.
#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use inventia_kernel::{CadKernel, OcctKernel};
use inventia_protocol::cloud::{CLOUD_PROTOCOL_VERSION, RemoteConnState, SyncReplyBody, SyncRequestBody, UserInfo};
use inventia_protocol::gateway::{GatewayAuth, MAX_GATEWAY_AUTH_ATTEMPTS};
use inventia_protocol::transport::{self, ClientTls, NetStream, TlsFiles};
use inventia_protocol::{ClientRequest, PRE_AUTH_MAX_FRAME_BYTES, ServerResponse, WIRE_PROTOCOL_VERSION, WireError};
use log::{info, warn};

use crate::ServerConfig;
use crate::hub::{ConnLimits, ConnPermit};
use crate::hub::throttle::{AuthThrottle, Clock, ThrottleKey};
use crate::node::{ClientLink, Node, ServeOptions, serve_client};
use crate::sync::{HubConn, REQUEST_TIMEOUT};

/// An unauthenticated remote connection is closed after this long without a message.
pub const PRE_AUTH_IDLE: Duration = Duration::from_secs(30);
/// An unauthenticated remote connection must sign in within this time.
pub const PRE_AUTH_DEADLINE: Duration = Duration::from_secs(60);
/// Remote connections signing in at the same time.
pub const PRE_AUTH_MAX_CONNECTIONS: usize = 64;
/// Remote connections signing in at the same time from one non-loopback address.
pub const PRE_AUTH_MAX_PER_IP: usize = 8;
/// An account node with no connection for this long is stopped.
pub const ACCOUNT_IDLE: Duration = Duration::from_secs(300);
const REAPER_EVERY: Duration = Duration::from_secs(5);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Settings of one [`AccountHost`].
pub(crate) struct AccountHostConfig {
    /// Hub whose accounts sign in (`host:port`; loopback = plaintext).
    pub hub_address: String,
    /// Name of that hub in the account nodes' server list.
    pub hub_name: String,
    /// Account nodes live in `<accounts_dir>/<user id>/`.
    pub accounts_dir: PathBuf,
    /// Node name / location the account nodes report.
    pub node_name: String,
    pub location: String,
    pub max_clients: usize,
    /// Verifies the hub (webpki roots or pins).
    pub hub_tls: ClientTls,
    /// Time source of the per-address sign-in backoff (tests pass a `FakeClock`).
    pub clock: Arc<dyn Clock>,
    /// Time a connection has to sign in ([`PRE_AUTH_DEADLINE`]; tests pass less).
    pub pre_auth_deadline: Duration,
}

struct Account {
    node: Arc<Node>,
    remote_id: String,
    /// Live connections of this account (connection id -> socket handle for shutdown).
    conns: HashMap<u64, NetStream>,
    idle_since: Option<Instant>,
}

/// A connection that signed in (see [`AccountHost::sign_in`]).
pub(crate) struct SignedIn {
    node: Arc<Node>,
    user_id: String,
    remote_id: String,
    conn_id: u64,
}

/// Account nodes of the hub accounts signed in through one front-end (see the module docs).
pub(crate) struct AccountHost {
    cfg: AccountHostConfig,
    kernel_version: String,
    accounts: Mutex<HashMap<String, Account>>,
    throttle: AuthThrottle,
    /// Slots of connections still signing in (see [`AccountHost::admit`]).
    pre_auth: Arc<ConnLimits>,
    /// Connections signing in: id -> (sign-in deadline, socket). The reaper closes overdue
    /// ones, so trickled bytes or WebSocket control frames cannot stretch the deadline.
    signing_in: Mutex<HashMap<u64, (Instant, TcpStream)>>,
    next_conn: AtomicU64,
    stop: AtomicBool,
}

/// Why a verification failed: wrong credentials (counted against the address) or the hub
/// could not be asked (not counted).
enum VerifyError {
    Refused(String),
    Unavailable(String),
}

impl AccountHost {
    /// Disables Python scripts and path-based STEP imports for this process, creates the
    /// accounts directory and starts the reaper thread.
    pub fn start(cfg: AccountHostConfig) -> io::Result<Arc<Self>> {
        inventia_script::runner::disable_python();
        inventia_kernel::disable_file_imports();
        std::fs::create_dir_all(&cfg.accounts_dir)?;
        let throttle = AuthThrottle::new(Arc::clone(&cfg.clock));
        let host = Arc::new(Self {
            cfg,
            kernel_version: OcctKernel::default().version(),
            accounts: Mutex::new(HashMap::new()),
            throttle,
            pre_auth: ConnLimits::new(PRE_AUTH_MAX_CONNECTIONS, PRE_AUTH_MAX_PER_IP),
            signing_in: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            stop: AtomicBool::new(false),
        });
        let weak = Arc::downgrade(&host);
        thread::Builder::new().name("remote-accounts-reaper".into()).spawn(move || {
            loop {
                thread::sleep(REAPER_EVERY);
                let Some(h) = weak.upgrade() else { break };
                if h.stop.load(Ordering::SeqCst) {
                    break;
                }
                h.reap();
            }
        })?;
        Ok(host)
    }

    /// Hub accounts whose account node is running.
    pub fn account_count(&self) -> usize {
        lock(&self.accounts).len()
    }

    /// Close every signed-in connection and stop every account node.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let accounts: Vec<Account> = lock(&self.accounts).drain().map(|(_, a)| a).collect();
        for a in accounts {
            for s in a.conns.values() {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
            a.node.stop();
        }
    }

    /// A pre-auth slot for a freshly accepted `tcp`, taken by the accept loop before the
    /// connection gets a thread; `None` (close the socket) when [`PRE_AUTH_MAX_CONNECTIONS`]
    /// connections, or [`PRE_AUTH_MAX_PER_IP`] from this non-loopback address, are signing in.
    /// The reaper closes the socket once the sign-in deadline passes. Pass the slot to
    /// [`AccountHost::sign_in`] and drop it when that returns.
    pub fn admit(self: &Arc<Self>, tcp: &TcpStream) -> Option<PreAuth> {
        let ip = tcp.peer_addr().ok().map(|a| a.ip());
        let permit = match self.pre_auth.try_admit(ip) {
            Ok(p) => p,
            Err(why) => {
                warn!("Refused a remote connection from {ip:?} before sign-in: {}", why.message());
                return None;
            }
        };
        let sock = tcp.try_clone().ok()?;
        let id = self.next_conn.fetch_add(1, Ordering::Relaxed);
        let deadline = Instant::now() + self.cfg.pre_auth_deadline;
        lock(&self.signing_in).insert(id, (deadline, sock));
        Some(PreAuth { host: Arc::clone(self), id, deadline, _permit: permit })
    }

    /// Pre-auth phase of one connection (`ctl` = its socket, for timeouts and shutdown):
    /// `Ping` and `GatewayAuth` only. `Some` once the hub accepted the account and its account
    /// node is signed in; the connection is then registered on that node.
    pub fn sign_in(&self, link: &mut dyn ClientLink, ctl: &NetStream, pre_auth: &PreAuth) -> Option<SignedIn> {
        let peer_ip: Option<IpAddr> = link.peer().map(|a| a.ip());
        let keys: Vec<ThrottleKey> = peer_ip.map(ThrottleKey::Ip).into_iter().collect();
        let conn_id = pre_auth.id;
        let mut failures = 0u32;
        let deadline = pre_auth.deadline;
        loop {
            // Pings keep the socket alive only until the deadline.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || ctl.set_read_timeout(Some(left.min(PRE_AUTH_IDLE))).is_err() {
                let _ = link.send_now(&ServerResponse::Error { message: "Sign-in timed out".into() });
                return None;
            }
            let req = match link.recv(PRE_AUTH_MAX_FRAME_BYTES) {
                Ok(r) => r,
                Err(WireError::Io(e)) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    let _ = link.send_now(&ServerResponse::Error { message: "Sign-in timed out".into() });
                    return None;
                }
                Err(WireError::FrameTooLarge(n)) => {
                    let _ = link.send_now(&ServerResponse::Error {
                        message: format!("Message of {n} bytes refused before sign-in (max {PRE_AUTH_MAX_FRAME_BYTES})"),
                    });
                    return None;
                }
                Err(_) => return None,
            };
            if self.stop.load(Ordering::SeqCst) {
                return None;
            }
            let auth = match req {
                ClientRequest::Ping => {
                    let pong = ServerResponse::Pong { kernel_version: self.kernel_version.clone(), protocol_version: WIRE_PROTOCOL_VERSION };
                    if link.send_now(&pong).is_err() {
                        return None;
                    }
                    continue;
                }
                ClientRequest::GatewayAuth(a) => a,
                _ => {
                    if link.send_now(&ServerResponse::Error { message: "Sign in first (GatewayAuth)".into() }).is_err() {
                        return None;
                    }
                    continue;
                }
            };
            let result = match self.throttle.check(&keys) {
                Err(wait) => Err(format!(
                    "Too many failed sign-in attempts from your address; try again in {} s",
                    wait.as_secs().max(1)
                )),
                Ok(()) => match self.verify(&auth) {
                    Err(VerifyError::Refused(message)) => {
                        self.throttle.record_failure(&keys);
                        Err(message)
                    }
                    Err(VerifyError::Unavailable(message)) => Err(message),
                    Ok((token, user)) => self.attach(&token, &user, conn_id, ctl).map(|(node, remote_id)| (node, remote_id, token, user)),
                },
            };
            match result {
                Ok((node, remote_id, token, user)) => {
                    info!("Remote client {} signed in from {peer_ip:?} (connection {conn_id})", user.email);
                    let user_id = user.user_id.clone();
                    if link.send_now(&ServerResponse::GatewaySignedIn { token, user }).is_err() {
                        self.release(&user_id, conn_id);
                        return None;
                    }
                    let _ = ctl.set_read_timeout(None);
                    return Some(SignedIn { node, user_id, remote_id, conn_id });
                }
                Err(message) => {
                    failures += 1;
                    warn!("Remote sign-in #{failures} from {peer_ip:?} failed: {message}");
                    if link.send_now(&ServerResponse::Error { message }).is_err() || failures >= MAX_GATEWAY_AUTH_ATTEMPTS {
                        return None;
                    }
                }
            }
        }
    }

    /// Request loop of a signed-in connection on its account node (remote restrictions); ends
    /// when the link closes or the hub signs the account out.
    pub fn serve(&self, link: &mut dyn ClientLink, signed: SignedIn) {
        let SignedIn { node, user_id, remote_id, conn_id } = signed;
        let weak = Arc::downgrade(&node);
        let end_check = Box::new(move || {
            let node = weak.upgrade()?;
            match node.sync.remote_state(&remote_id) {
                Some(RemoteConnState::AuthFailed { message }) => Some(format!("Signed out by the server: {message}")),
                None => Some("Signed out".into()),
                _ => None,
            }
        });
        serve_client(&node, link, ServeOptions { remote: true, end_check: Some(end_check) });
        self.release(&user_id, conn_id);
    }

    /// Ask the hub whether `auth` is a valid account (its own connection: `Hello`, then
    /// `ResumeSession` or `Login`). Returns the session token and the account.
    fn verify(&self, auth: &GatewayAuth) -> Result<(String, UserInfo), VerifyError> {
        let stream = transport::connect(&self.cfg.hub_address, Duration::from_secs(5), &self.cfg.hub_tls)
            .map_err(|e| VerifyError::Unavailable(format!("The server is unreachable ({e})")))?;
        let conn = HubConn::start(stream, |_| {}, || {}).map_err(|e| VerifyError::Unavailable(e.to_string()))?;
        let result = (|| {
            let hello = SyncRequestBody::Hello {
                protocol_version: CLOUD_PROTOCOL_VERSION,
                node_id: "remote-clients".into(),
                node_name: self.cfg.node_name.clone(),
            };
            match conn.request(hello, REQUEST_TIMEOUT).map_err(VerifyError::Unavailable)? {
                SyncReplyBody::Welcome { protocol_version, .. } if protocol_version == CLOUD_PROTOCOL_VERSION => {}
                SyncReplyBody::Welcome { protocol_version, .. } => {
                    return Err(VerifyError::Unavailable(format!(
                        "protocol mismatch (hub v{protocol_version}, this server v{CLOUD_PROTOCOL_VERSION})"
                    )));
                }
                other => return Err(VerifyError::Unavailable(reply_message(&other))),
            }
            let body = match auth {
                GatewayAuth::Token { token } => SyncRequestBody::ResumeSession { token: token.clone() },
                GatewayAuth::Password { email, password } => SyncRequestBody::Login { email: email.clone(), password: password.clone() },
            };
            match conn.request(body, REQUEST_TIMEOUT).map_err(VerifyError::Unavailable)? {
                SyncReplyBody::AuthOk { token, user } => Ok((token, user)),
                other => Err(VerifyError::Refused(reply_message(&other))),
            }
        })();
        conn.close();
        result
    }

    /// Account node of `user` (started on first use) with this connection registered on it;
    /// waits until it is signed in to the hub. Returns the node and its hub remote id.
    fn attach(&self, token: &str, user: &UserInfo, conn_id: u64, ctl: &NetStream) -> Result<(Arc<Node>, String), String> {
        let dir = account_dir_name(&user.user_id).ok_or_else(|| "The server returned an unusable account id".to_string())?;
        let (node, remote_id) = {
            let mut accounts = lock(&self.accounts);
            let entry = match accounts.get_mut(&user.user_id) {
                Some(a) => a,
                None => {
                    let config = ServerConfig {
                        bind_addr: "127.0.0.1".into(),
                        port: 0,
                        node_name: self.cfg.node_name.clone(),
                        location: self.cfg.location.clone(),
                        max_clients: self.cfg.max_clients,
                        data_dir: Some(self.cfg.accounts_dir.join(dir).to_string_lossy().into_owned()),
                        tls: TlsFiles::default(),
                        allow_remote: false,
                        remote_hub: None,
                    };
                    let node = Node::open(config, None, self.cfg.hub_tls.clone()).map_err(|e| format!("Cannot start the account: {e}"))?;
                    info!("Started the account node of {}", user.email);
                    accounts.entry(user.user_id.clone()).or_insert(Account {
                        node,
                        remote_id: String::new(),
                        conns: HashMap::new(),
                        idle_since: None,
                    })
                }
            };
            entry.remote_id = entry.node.sync.adopt_session(&self.cfg.hub_name, &self.cfg.hub_address, token, user);
            if let Ok(s) = ctl.try_clone() {
                entry.conns.insert(conn_id, s);
            }
            entry.idle_since = None;
            (Arc::clone(&entry.node), entry.remote_id.clone())
        };
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            match node.sync.remote_state(&remote_id) {
                Some(RemoteConnState::SignedIn | RemoteConnState::PasswordChangeRequired) => return Ok((node, remote_id)),
                Some(RemoteConnState::AuthFailed { message }) => {
                    self.release(&user.user_id, conn_id);
                    return Err(message);
                }
                _ if Instant::now() > deadline => {
                    self.release(&user.user_id, conn_id);
                    return Err("The account could not connect to the server; try again".into());
                }
                _ => thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn release(&self, user_id: &str, conn_id: u64) {
        if let Some(a) = lock(&self.accounts).get_mut(user_id) {
            a.conns.remove(&conn_id);
            if a.conns.is_empty() {
                a.idle_since = Some(Instant::now());
            }
        }
    }

    /// Close the connections of accounts the hub signed out and connections past their sign-in
    /// deadline; stop idle account nodes.
    fn reap(&self) {
        let now = Instant::now();
        for (deadline, s) in lock(&self.signing_in).values() {
            if now >= *deadline {
                let _ = s.shutdown(std::net::Shutdown::Both);
            }
        }
        let mut stopped = Vec::new();
        {
            let mut accounts = lock(&self.accounts);
            for a in accounts.values() {
                if matches!(a.node.sync.remote_state(&a.remote_id), Some(RemoteConnState::AuthFailed { .. })) {
                    for s in a.conns.values() {
                        let _ = s.shutdown(std::net::Shutdown::Both);
                    }
                }
            }
            accounts.retain(|_, a| {
                let idle = a.conns.is_empty() && a.idle_since.is_some_and(|t| t.elapsed() >= ACCOUNT_IDLE);
                if idle {
                    stopped.push(Arc::clone(&a.node));
                }
                !idle
            });
        }
        for node in stopped {
            info!("Stopping an idle account node");
            node.stop();
        }
    }
}

/// A connection's pre-auth slot ([`AccountHost::admit`]): its sign-in deadline and its place
/// in the pre-auth caps, both released when dropped.
pub(crate) struct PreAuth {
    host: Arc<AccountHost>,
    id: u64,
    deadline: Instant,
    _permit: ConnPermit,
}

impl Drop for PreAuth {
    fn drop(&mut self) {
        lock(&self.host.signing_in).remove(&self.id);
    }
}

fn reply_message(body: &SyncReplyBody) -> String {
    match body {
        SyncReplyBody::Error { message, .. } => message.clone(),
        _ => "Unexpected reply from the server".into(),
    }
}

/// Directory name of an account node: the hub user id when it is a plain id (ASCII letters,
/// digits, `-`, `_`; at most 64 characters), else `None`.
fn account_dir_name(user_id: &str) -> Option<&str> {
    let ok = !user_id.is_empty() && user_id.len() <= 64 && user_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then_some(user_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_directories_are_plain_ids_only() {
        assert_eq!(account_dir_name("a1b2_c-3"), Some("a1b2_c-3"));
        assert_eq!(account_dir_name("../x"), None);
        assert_eq!(account_dir_name(""), None);
        assert_eq!(account_dir_name(&"a".repeat(65)), None);
    }
}
