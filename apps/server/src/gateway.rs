//! **Web gateway**: browser tabs reach the server over WebSocket (`wss://`,
//! port [`DEFAULT_GATEWAY_PORT`]) and each tab runs as its own node client, exactly like a
//! desktop client on a local node. The browser app is UI only: it speaks the same bincode
//! `ClientRequest` / `ServerResponse` values, one per binary WebSocket message
//! (`inventia_protocol::gateway`).
//!
//! Design:
//! * Off by default; runs next to a hub (`inventia-server --hub --gateway`, `[gateway]`) and
//!   serves that hub's accounts (`GatewayConfig::hub_address`, loopback = plaintext).
//! * Transport: `transport::accept` (loopback peers may use plain `ws://`, everyone else must
//!   use TLS = `wss://`; same certificate as the hub), then the tungstenite handshake. A
//!   browser `Origin` must be in `allowed_origins` (cross-site WebSocket hijacking); a request
//!   without `Origin` (not a browser) is allowed. Every connection still needs a hub account.
//! * Sign-in and accounts: `remote_clients::AccountHost` (shared with LAN clients of a node
//!   started with `--allow-remote`): until a `GatewayAuth` succeeds a connection may only `Ping`
//!   (capped messages, [`PRE_AUTH_IDLE`], per-browser-address backoff); the hub verifies the
//!   token / password; each account gets one **account node** in
//!   `<data>/gateway/accounts/<user id>/`, and each WebSocket is one client registration on it
//!   (one browser tab = one program instance), with the remote restrictions
//!   (`node::remote_refusal`). Idle account nodes stop after [`ACCOUNT_IDLE`].
//! * Sandbox: starting a gateway disables Python custom features and path-based STEP imports for
//!   the whole process (`AccountHost::start`).
//! * Threads: `gateway-accept`, one thread per WebSocket (reader + request dispatch) plus the
//!   node writer thread after sign-in, `remote-accounts-reaper`.
#![forbid(unsafe_code)]

use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use inventia_protocol::gateway::DEFAULT_GATEWAY_PORT;
use inventia_protocol::transport::{self, AcceptError, ClientTls, NetStream, PinStore, TlsFiles, TlsServer};
use inventia_protocol::{ClientRequest, MAX_FRAME_BYTES, PRE_AUTH_MAX_FRAME_BYTES, ServerResponse, WireError, decode_message, encode_message};
use log::{info, warn};
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::protocol::{Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

use crate::hub::throttle::{Clock, SystemClock};
use crate::node::{ClientLink, ResponseWriter};
use crate::remote_clients::{AccountHost, AccountHostConfig};
pub use crate::remote_clients::{ACCOUNT_IDLE, PRE_AUTH_DEADLINE, PRE_AUTH_IDLE, PRE_AUTH_MAX_CONNECTIONS, PRE_AUTH_MAX_PER_IP};
/// Hub pins of the gateway's account nodes (`<data>/gateway/known_hubs.json`).
pub const GATEWAY_HUB_PINS_FILE: &str = "known_hubs.json";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Gateway settings (`[gateway]` in the server config; see `config::GatewaySettings`).
#[derive(Clone, Debug)]
pub struct GatewayConfig {
    pub bind_addr: String,
    /// 0 = any free port.
    pub port: u16,
    /// Hub whose accounts the gateway serves (`host:port`; loopback = plaintext).
    pub hub_address: String,
    /// Name of that hub in the account nodes' server list.
    pub hub_name: String,
    /// Browser origins allowed to open a WebSocket (`scheme://host[:port]`, compared without
    /// case). Empty = no browser may connect (non-browser clients send no `Origin`).
    pub allowed_origins: Vec<String>,
    /// Simultaneous WebSockets (signed in or not); more are dropped at accept.
    pub max_clients: usize,
    /// Base directory: account nodes live in `<data_dir>/gateway/accounts/<user id>/`, the TLS
    /// self-signed pair (when `tls` is unset) in `<data_dir>` (shared with the hub).
    pub data_dir: PathBuf,
    pub tls: TlsFiles,
    /// Time a WebSocket has to sign in (`PRE_AUTH_DEADLINE`; tests pass less).
    pub pre_auth_deadline: Duration,
}

impl GatewayConfig {
    /// Defaults for a gateway in front of `hub_address`, storing data under `data_dir`.
    pub fn new(data_dir: impl Into<PathBuf>, hub_address: impl Into<String>) -> Self {
        Self {
            bind_addr: "0.0.0.0".into(),
            port: DEFAULT_GATEWAY_PORT,
            hub_address: hub_address.into(),
            hub_name: "Inventia Hub".into(),
            allowed_origins: Vec::new(),
            max_clients: 64,
            data_dir: data_dir.into(),
            tls: TlsFiles::default(),
            pre_auth_deadline: PRE_AUTH_DEADLINE,
        }
    }
}

struct Gateway {
    cfg: GatewayConfig,
    tls: TlsServer,
    host: Arc<AccountHost>,
    open: AtomicUsize,
    stop: AtomicBool,
}

/// Running gateway (accept loop on a background thread).
pub struct GatewayHandle {
    pub local_addr: SocketAddr,
    /// SHA-256 of the certificate served to `wss://` clients.
    pub tls_fingerprint: String,
    gateway: Arc<Gateway>,
    accept: Option<thread::JoinHandle<()>>,
}

impl GatewayHandle {
    /// WebSockets currently open (signed in or not).
    pub fn connection_count(&self) -> usize {
        self.gateway.open.load(Ordering::SeqCst)
    }

    /// Account nodes currently running.
    pub fn account_count(&self) -> usize {
        self.gateway.host.account_count()
    }

    /// Stop accepting, close every WebSocket and stop every account node.
    pub fn shutdown(&self) {
        self.gateway.stop.store(true, Ordering::SeqCst);
        self.gateway.host.shutdown();
        let wake = if self.local_addr.ip().is_unspecified() {
            SocketAddr::from(([127, 0, 0, 1], self.local_addr.port()))
        } else {
            self.local_addr
        };
        let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
    }

    /// Block until the accept loop ends.
    pub fn join(mut self) {
        if let Some(h) = self.accept.take() {
            let _ = h.join();
        }
    }
}

/// Start the gateway: disables Python scripts and path-based STEP imports for this process,
/// binds the listener and starts the accept and reaper threads.
pub fn start_gateway(cfg: GatewayConfig) -> io::Result<GatewayHandle> {
    start_gateway_with_clock(cfg, Arc::new(SystemClock))
}

/// [`start_gateway`] with the time source of the per-address sign-in backoff (tests pass a
/// `hub::throttle::FakeClock`).
pub fn start_gateway_with_clock(cfg: GatewayConfig, clock: Arc<dyn Clock>) -> io::Result<GatewayHandle> {
    let base = cfg.data_dir.join("gateway");
    std::fs::create_dir_all(&base)?;
    let tls = TlsServer::load(&cfg.tls, &cfg.data_dir, &["localhost", "inventia-hub"]).map_err(io::Error::other)?;
    let tls_fingerprint = tls.fingerprint().to_string();
    let pins = PinStore::open(base.join(GATEWAY_HUB_PINS_FILE)).map_err(io::Error::other)?;
    let listener = TcpListener::bind((cfg.bind_addr.as_str(), cfg.port))?;
    let local_addr = listener.local_addr()?;
    if cfg.allowed_origins.is_empty() {
        warn!("Web gateway: no [gateway] allowed_origins configured; browsers cannot connect");
    }
    info!(
        "inventia-server web gateway listening on {local_addr} for hub {} (TLS SHA-256 {}; Python scripts and STEP file imports disabled)",
        cfg.hub_address, tls_fingerprint
    );
    let host = AccountHost::start(AccountHostConfig {
        hub_address: cfg.hub_address.clone(),
        hub_name: cfg.hub_name.clone(),
        accounts_dir: base.join("accounts"),
        node_name: format!("{} web gateway", cfg.hub_name),
        location: "Web gateway".into(),
        max_clients: cfg.max_clients,
        hub_tls: ClientTls::webpki_or_pinned(pins),
        clock,
        pre_auth_deadline: cfg.pre_auth_deadline,
    })?;
    let gateway = Arc::new(Gateway { cfg, tls, host, open: AtomicUsize::new(0), stop: AtomicBool::new(false) });
    let gw = Arc::clone(&gateway);
    let accept = thread::Builder::new().name("gateway-accept".into()).spawn(move || {
        for incoming in listener.incoming() {
            if gw.stop.load(Ordering::SeqCst) {
                break;
            }
            let tcp = match incoming {
                Ok(t) => t,
                Err(e) => {
                    warn!("Gateway accept error: {e}");
                    continue;
                }
            };
            let max = gw.cfg.max_clients.max(1);
            if gw.open.fetch_add(1, Ordering::SeqCst) >= max {
                gw.open.fetch_sub(1, Ordering::SeqCst);
                warn!("Web gateway connection limit ({max}) reached; dropping {:?}", tcp.peer_addr().ok());
                continue;
            }
            // A pre-auth slot (bounded per address and in total) before the thread.
            let Some(permit) = gw.host.admit(&tcp) else {
                gw.open.fetch_sub(1, Ordering::SeqCst);
                continue;
            };
            let _ = tcp.set_nodelay(true);
            let g = Arc::clone(&gw);
            let spawned = thread::Builder::new().name("gateway-client".into()).spawn(move || {
                handle_connection(&g, tcp, permit);
                g.open.fetch_sub(1, Ordering::SeqCst);
            });
            if spawned.is_err() {
                gw.open.fetch_sub(1, Ordering::SeqCst);
            }
        }
    })?;
    Ok(GatewayHandle { local_addr, tls_fingerprint, gateway, accept: Some(accept) })
}

// ---------------------------------------------------------------------------------------------
// WebSocket link
// ---------------------------------------------------------------------------------------------

/// Byte stream under one tungstenite `WebSocket`: reads from its own handle; writes are
/// buffered and sent in one piece under the connection's write lock on `flush` (tungstenite
/// flushes after every frame), so the reader's automatic pong / close frames never interleave
/// with the writer thread's messages.
struct WsIo {
    read: NetStream,
    write: Arc<Mutex<NetStream>>,
    buf: Vec<u8>,
}

impl Read for WsIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read.read(buf)
    }
}

impl Write for WsIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let mut w = lock(&self.write);
        let r = w.write_all(&self.buf).and_then(|_| w.flush());
        self.buf.clear();
        r
    }
}

fn ws_error(e: tungstenite::Error) -> WireError {
    match e {
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => {
            WireError::Io(io::Error::new(ErrorKind::ConnectionAborted, "WebSocket closed"))
        }
        tungstenite::Error::Io(e) => WireError::Io(e),
        tungstenite::Error::Capacity(tungstenite::error::CapacityError::MessageTooLong { size, .. }) => {
            WireError::FrameTooLarge(size)
        }
        other => WireError::Io(io::Error::new(ErrorKind::InvalidData, other.to_string())),
    }
}

fn config_with_limit(max: usize) -> WebSocketConfig {
    WebSocketConfig::default().max_message_size(Some(max)).max_frame_size(Some(max))
}

struct WsLink {
    ws: WebSocket<WsIo>,
    write: Arc<Mutex<NetStream>>,
    /// Handle for timeouts, shutdown and addresses.
    ctl: NetStream,
}

impl ClientLink for WsLink {
    fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.ws.get_ref().read.set_read_timeout(d)
    }
    fn recv(&mut self, max_len: usize) -> Result<ClientRequest, WireError> {
        loop {
            match self.ws.read() {
                Ok(Message::Binary(bytes)) => return decode_message(&bytes, max_len),
                Ok(Message::Text(_)) => {
                    return Err(WireError::Io(io::Error::new(
                        ErrorKind::InvalidData,
                        "text messages are not part of the gateway protocol (send binary bincode messages)",
                    )));
                }
                Ok(Message::Close(_)) => return Err(WireError::Io(io::Error::new(ErrorKind::ConnectionAborted, "closed by client"))),
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                Err(e) => return Err(ws_error(e)),
            }
        }
    }

    fn send_now(&mut self, msg: &ServerResponse) -> Result<(), WireError> {
        let bytes = encode_message(msg)?;
        self.ws.send(Message::Binary(bytes.into())).map_err(ws_error)
    }

    fn writer(&self) -> io::Result<Box<dyn ResponseWriter>> {
        let io = WsIo { read: self.ctl.try_clone()?, write: Arc::clone(&self.write), buf: Vec::new() };
        let ws = WebSocket::from_raw_socket(io, Role::Server, Some(config_with_limit(MAX_FRAME_BYTES)));
        Ok(Box::new(WsWriter { ws, ctl: self.ctl.try_clone()? }))
    }

    fn peer(&self) -> Option<SocketAddr> {
        self.ctl.peer_addr().ok()
    }
}

/// Writer half: a second tungstenite context over the same connection that only sends.
struct WsWriter {
    ws: WebSocket<WsIo>,
    ctl: NetStream,
}

impl ResponseWriter for WsWriter {
    fn write(&mut self, msg: &ServerResponse) -> Result<(), WireError> {
        let bytes = encode_message(msg)?;
        self.ws.send(Message::Binary(bytes.into())).map_err(ws_error)
    }

    fn close(&mut self) {
        let _ = self.ctl.shutdown(std::net::Shutdown::Both);
    }
}

/// `true` when a WebSocket handshake with this `Origin` header may proceed (see
/// [`GatewayConfig::allowed_origins`]).
pub fn origin_allowed(origin: Option<&str>, allowed: &[String]) -> bool {
    match origin {
        None => true,
        Some(o) => {
            let o = o.trim().trim_end_matches('/');
            allowed.iter().any(|a| a.trim().trim_end_matches('/').eq_ignore_ascii_case(o))
        }
    }
}

fn http_refusal(status: u16, body: &str) -> ErrorResponse {
    let mut r = ErrorResponse::new(Some(body.to_string()));
    *r.status_mut() = tungstenite::http::StatusCode::from_u16(status).unwrap_or(tungstenite::http::StatusCode::FORBIDDEN);
    r
}

// ---------------------------------------------------------------------------------------------
// Connections
// ---------------------------------------------------------------------------------------------

/// `pre_auth`: the connection's sign-in slot (`AccountHost::admit`), released when the sign-in
/// phase ends.
fn handle_connection(gw: &Arc<Gateway>, tcp: TcpStream, pre_auth: crate::remote_clients::PreAuth) {
    let peer = tcp.peer_addr().ok();
    let stream = match transport::accept(tcp, &gw.tls) {
        Ok(s) => s,
        Err(AcceptError::PlaintextRefused(mut tcp)) => {
            warn!("Web gateway: refused plaintext connection from {peer:?} (use wss://)");
            let body = "TLS required: use wss:// for non-loopback connections";
            let _ = write!(tcp, "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = tcp.shutdown(std::net::Shutdown::Both);
            return;
        }
        Err(AcceptError::Io(e)) => {
            warn!("Web gateway: TLS handshake with {peer:?} failed: {e}");
            return;
        }
    };
    let _ = stream.set_read_timeout(Some(transport::HANDSHAKE_TIMEOUT));
    let (read, write, ctl) = match (stream.try_clone(), stream.try_clone()) {
        (Ok(r), Ok(c)) => (r, Arc::new(Mutex::new(stream)), c),
        _ => return,
    };
    let origins = gw.cfg.allowed_origins.clone();
    let check_origin = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let origin = req.headers().get("origin").map(|v| v.to_str().unwrap_or("\u{0}"));
        if origin_allowed(origin, &origins) {
            Ok(resp)
        } else {
            warn!("Web gateway: refused WebSocket from origin {origin:?} (not in [gateway] allowed_origins)");
            Err(http_refusal(403, "Origin not allowed"))
        }
    };
    let io = WsIo { read, write: Arc::clone(&write), buf: Vec::new() };
    let ws = match tungstenite::accept_hdr_with_config(io, check_origin, Some(config_with_limit(PRE_AUTH_MAX_FRAME_BYTES))) {
        Ok(ws) => ws,
        Err(e) => {
            warn!("Web gateway: WebSocket handshake with {peer:?} failed: {e}");
            let _ = ctl.shutdown(std::net::Shutdown::Both);
            return;
        }
    };
    let mut link = WsLink { ws, write, ctl };
    let Ok(ctl) = link.ctl.try_clone() else { return };
    if gw.stop.load(Ordering::SeqCst) {
        return;
    }
    let signed = gw.host.sign_in(&mut link, &ctl, &pre_auth);
    drop(pre_auth);
    if let Some(signed) = signed {
        link.ws.set_config(|c| {
            c.max_message_size = Some(MAX_FRAME_BYTES);
            c.max_frame_size = Some(MAX_FRAME_BYTES);
        });
        gw.host.serve(&mut link, signed);
    }
    let _ = link.ws.close(None);
    let _ = link.ctl.shutdown(std::net::Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_compared_exactly_without_case_or_trailing_slash() {
        let allowed = vec!["https://cad.example.com".to_string(), "http://localhost:8080/".to_string()];
        assert!(origin_allowed(None, &allowed), "non-browser clients send no Origin");
        assert!(origin_allowed(Some("https://CAD.example.com"), &allowed));
        assert!(origin_allowed(Some("http://localhost:8080"), &allowed));
        assert!(!origin_allowed(Some("https://cad.example.com.evil.net"), &allowed));
        assert!(!origin_allowed(Some("http://cad.example.com"), &allowed));
        assert!(!origin_allowed(Some("null"), &allowed));
        assert!(!origin_allowed(Some("https://cad.example.com"), &[]));
    }
}
