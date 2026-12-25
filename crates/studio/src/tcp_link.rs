#![forbid(unsafe_code)]
//! Desktop transport of the client core's RPC link (`inventia_client_core::rpc`): a TCP / TLS
//! worker thread per node connection (reader + writer), node autospawn, certificate pins and the
//! remote-node hub sign-in. The request queue, preview coalescing, view-only gate and mesh
//! rehydration live in the core so the web app (WebSocket transport) shares them.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
#[cfg(test)]
use std::sync::mpsc; // used by the tests below
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use inventia_protocol::cloud::UserInfo;
use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::transport::{self, ClientTls, NetStream, PinStore};
use inventia_protocol::{read_frame, write_frame, ClientRequest, ServerResponse};
use log::{info, warn};

use inventia_client_core::rpc::{NetEvent, RpcClientHandle, Transport, TransportLink};

/// The TCP / TLS transport. The worker thread stops on its own once the link is closed, and an
/// autospawned node exits on its own once its last client (this or another window) is gone
/// (`--exit-when-unused`).
struct TcpTransport;

impl Transport for TcpTransport {
    fn close(&mut self) {}
}

/// Opens an [`RpcClientHandle`] over TCP / TLS (desktop only).
pub trait TcpConnect: Sized {
    fn connect_or_spawn(addr: String, allow_autospawn: bool) -> Self;

    /// Like [`Self::connect_or_spawn`] without autospawn, treating the (loopback) node as remote
    /// so the hub sign-in runs over plain TCP.
    #[cfg(test)]
    fn connect_requiring_sign_in_for_test(addr: String) -> Self;
}

impl TcpConnect for RpcClientHandle {
    fn connect_or_spawn(addr: String, allow_autospawn: bool) -> Self {
        connect_with(addr, allow_autospawn, false)
    }

    #[cfg(test)]
    fn connect_requiring_sign_in_for_test(addr: String) -> Self {
        connect_with(addr, false, true)
    }
}

fn connect_with(addr: String, allow_autospawn: bool, force_sign_in: bool) -> RpcClientHandle {
    let is_local = addr.starts_with("127.0.0.1") || addr.starts_with("localhost");
    let respawn = allow_autospawn && is_local;

    // No `GetSnapshot` here or on reconnect: the node refuses engine requests before an
    // `OpenDocument` ("No document is open"), and opening / re-binding a document already
    // answers with a snapshot (`CloudState::on_connected` re-binds after a reconnect).
    RpcClientHandle::with_transport(move |link| {
        thread::spawn(move || network_worker(addr, link, force_sign_in, respawn));
        Box::new(TcpTransport)
    })
}

/// File of the client's TLS certificate pins for remote nodes (trust on first use, per
/// `host:port`). Delete an entry to accept a node whose certificate was replaced on purpose.
pub const NODE_PINS_FILE: &str = "known_nodes.json";

/// TLS settings for node connections: certificates pinned on first use in
/// `<data dir>/known_nodes.json`.
fn node_tls() -> Result<ClientTls, String> {
    PinStore::open(crate::inspector_panels::get_inventia_data_dir().join(NODE_PINS_FILE)).map(ClientTls::pinned)
}

/// Connect to a node: plaintext over loopback, TLS (pinned on first use) otherwise. An
/// unreadable pin file refuses remote nodes instead of forgetting their pins.
fn connect_node(addr: &str, timeout: Duration, tls: &Result<ClientTls, String>) -> Result<NetStream, String> {
    match tls {
        Ok(tls) => transport::connect(addr, timeout, tls).map_err(|e| e.to_string()),
        Err(e) => {
            let tcp = transport::connect_tcp(addr, timeout).map_err(|e| e.to_string())?;
            match tcp.peer_addr() {
                Ok(peer) if !transport::requires_tls(&peer) => Ok(NetStream::plain(tcp)),
                _ => Err(e.clone()),
            }
        }
    }
}

/// How long a node may take to say which version it is. It answers that also while it computes.
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// Asks a local node for its version. `Err` = why this program cannot use it. A node that is
/// already running is never stopped: others may be working with it.
fn say_hello(stream: &mut NetStream, addr: &str) -> Result<(), String> {
    let _ = stream.set_read_timeout(Some(HELLO_TIMEOUT));
    let silent = |e: inventia_protocol::ProtocolError| format!("The Inventia server at {addr} does not answer ({e}); still trying");
    write_frame(stream, &ClientRequest::Ping).map_err(silent)?;
    let version = loop {
        if let ServerResponse::Pong { protocol_version, .. } = read_frame::<_, ServerResponse>(stream).map_err(silent)? {
            break protocol_version;
        }
    };
    let _ = stream.set_read_timeout(None);
    let mine = inventia_protocol::WIRE_PROTOCOL_VERSION;
    if version == mine {
        return Ok(());
    }
    let other = if version < mine { "An older" } else { "A newer" };
    Err(format!(
        "{other} Inventia server is still running at {addr} (version {version}, this program needs {mine}). Close the other Inventia windows and AI agents that use it: \
         it then ends by itself and this window goes on"
    ))
}

/// Why a remote-node sign-in did not succeed.
enum SignInError {
    /// The node / hub refused the account: ask the user again (shown as is).
    Refused(String),
    /// The link broke: reconnect and try again with the same credentials.
    Link(String),
}

/// How long the pre-auth exchange may wait for the node (it asks the hub itself).
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(20);

/// Pre-auth exchange with a remote node (`apps/server` `remote_clients::AccountHost`):
/// `Ping` -> `Pong` (protocol check), `GatewayAuth` -> `GatewaySignedIn` or `Error`.
fn gateway_sign_in(stream: &mut NetStream, auth: &GatewayAuth) -> Result<(String, UserInfo), SignInError> {
    let link = |e: inventia_protocol::ProtocolError| SignInError::Link(e.to_string());
    let _ = stream.set_read_timeout(Some(SIGN_IN_TIMEOUT));
    write_frame(stream, &ClientRequest::Ping).map_err(link)?;
    loop {
        match read_frame::<_, ServerResponse>(stream).map_err(link)? {
            ServerResponse::Pong { protocol_version, .. } if protocol_version != inventia_protocol::WIRE_PROTOCOL_VERSION => {
                return Err(SignInError::Refused(format!(
                    "Node build mismatch (node protocol {protocol_version}, client {})",
                    inventia_protocol::WIRE_PROTOCOL_VERSION
                )));
            }
            ServerResponse::Pong { .. } => break,
            ServerResponse::Error { message } => return Err(SignInError::Refused(message)),
            _ => {}
        }
    }
    write_frame(stream, &ClientRequest::GatewayAuth(auth.clone())).map_err(link)?;
    loop {
        match read_frame::<_, ServerResponse>(stream).map_err(link)? {
            ServerResponse::GatewaySignedIn { token, user } => {
                let _ = stream.set_read_timeout(None);
                return Ok((token, user));
            }
            ServerResponse::Error { message } => return Err(SignInError::Refused(message)),
            _ => {}
        }
    }
}

/// How long a respawned node gets to start listening before another one is started.
const RESPAWN_INTERVAL: Duration = Duration::from_secs(10);

/// `respawn`: start the local node when there is none (nobody runs it, it crashed, or it exited
/// as unused just as this client connected).
fn network_worker(addr: String, link: TransportLink, force_sign_in: bool, respawn: bool) {
    let mut last_spawn: Option<Instant> = None;
    // Why it could not be started, added to every "Cannot reach" reason.
    let mut spawn_error: Option<String> = None;
    let tls = node_tls();
    if let Err(e) = &tls {
        warn!("{e}");
    }
    loop {
        if link.is_closed() {
            break;
        }

        let stream = match connect_node(&addr, Duration::from_secs(5), &tls) {
            Ok(s) => s,
            Err(e) => {
                // Another window may have started it already: a second node cannot bind the
                // address and exits.
                if respawn && last_spawn.is_none_or(|t| t.elapsed() >= RESPAWN_INTERVAL) {
                    let first = last_spawn.replace(Instant::now()).is_none();
                    spawn_error = try_spawn_local_server(&addr).err();
                    if first && spawn_error.is_none() {
                        if !link.wait(Duration::from_millis(60)) {
                            break;
                        }
                        continue;
                    }
                }
                // A changed certificate is refused loudly (shown as is) and retried slowly.
                let mismatch = e.starts_with(transport::PIN_MISMATCH_PREFIX);
                let reason = if mismatch {
                    warn!("{e}");
                    e
                } else if let Some(spawn) = &spawn_error {
                    format!("Cannot reach {addr}: {e}. {spawn}")
                } else {
                    format!("Cannot reach {addr}: {e}")
                };
                link.emit(NetEvent::Disconnected { reason });
                let starting = last_spawn.is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                let wait = Duration::from_millis(if mismatch { 5000 } else if starting { 60 } else { 500 });
                if !link.wait(wait) {
                    break;
                }
                continue;
            }
        };

        let mut stream = stream;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

        // A node on another computer serves only signed-in hub accounts. Loopback
        // connections never sign in.
        let remote = force_sign_in || stream.peer_addr().is_ok_and(|p| transport::requires_tls(&p));
        if remote {
            let Some(auth) = link.gateway_auth() else {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                link.emit(NetEvent::SignInRequired { addr: addr.clone(), error: None });
                if !link.wait_for_credentials() {
                    break;
                }
                continue;
            };
            match gateway_sign_in(&mut stream, &auth) {
                Ok((token, user)) => {
                    // Reconnects resume the hub session; the password is not kept.
                    link.set_gateway_auth(Some(GatewayAuth::Token { token }));
                    link.emit(NetEvent::NodeSignedIn { addr: addr.clone(), user });
                }
                Err(SignInError::Refused(message)) => {
                    link.set_gateway_auth(None);
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    link.emit(NetEvent::SignInRequired { addr: addr.clone(), error: Some(message) });
                    if !link.wait_for_credentials() {
                        break;
                    }
                    continue;
                }
                Err(SignInError::Link(reason)) => {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    link.emit(NetEvent::Disconnected { reason: format!("Sign-in to {addr} failed: {reason}") });
                    if !link.wait(Duration::from_millis(500)) {
                        break;
                    }
                    continue;
                }
            }
        }

        if !remote && let Err(reason) = say_hello(&mut stream, &addr) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
            warn!("{reason}");
            link.emit(NetEvent::Disconnected { reason });
            if !link.wait(Duration::from_secs(1)) {
                break;
            }
            continue;
        }

        link.on_connected(&addr);

        let read_stream = match stream.try_clone() {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to clone socket for reading: {e}");
                link.emit(NetEvent::Disconnected { reason: format!("Socket clone failed: {e}") });
                continue;
            }
        };

        let mut write_stream = stream;
        let connection_alive = Arc::new(AtomicBool::new(true));

        let reader_alive = Arc::clone(&connection_alive);
        let reader_link = link.clone();
        let reader_handle = thread::spawn(move || {
            let mut s = read_stream;
            loop {
                match read_frame::<_, ServerResponse>(&mut s) {
                    // [wire] The core link rehydrates mesh stubs here, off the UI thread.
                    Ok(resp) => reader_link.on_response(resp),
                    Err(e) => {
                        warn!("RPC reader disconnected: {e}");
                        reader_alive.store(false, Ordering::SeqCst);
                        reader_link.on_link_lost(e.to_string());
                        break;
                    }
                }
            }
        });

        let alive = || connection_alive.load(Ordering::SeqCst);
        while alive() {
            let Some(req) = link.next_request(&alive) else {
                break;
            };
            if let Err(e) = write_frame(&mut write_stream, &req) {
                warn!("RPC write failed: {e}");
                connection_alive.store(false, Ordering::SeqCst);
                link.on_link_lost(e.to_string());
                break;
            }
        }

        let _ = write_stream.shutdown(std::net::Shutdown::Both);
        link.notify_all();
        let _ = reader_handle.join();

        if link.is_closed() {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
}

/// Start the local node next to the client. `Err` says why it could not be started (also printed,
/// since the client then has no node and every server / document action waits on it).
fn try_spawn_local_server(addr: &str) -> Result<(), String> {
    let cur_exe = env::current_exe().map_err(|e| format!("Cannot locate the client executable: {e}"))?;
    let exe_dir = cur_exe.parent().ok_or("The client executable has no parent folder")?;

    let primary_bin_name = if cfg!(windows) {
        "inventia-server.exe"
    } else {
        "inventia-server"
    };
    let mut candidate = exe_dir.join(primary_bin_name);
    if !candidate.exists()
        && let Some(target_dir) = exe_dir.parent()
    {
        candidate = target_dir.join(primary_bin_name);
    }

    if !candidate.exists() {
        let msg = format!(
            "{primary_bin_name} was not found next to the client in {} (build it with \
             `cargo build --release -p inventia-server`)",
            exe_dir.display()
        );
        warn!("{msg}");
        log::error!("{msg}");
        return Err(msg);
    }
    let server_bin = candidate;

    let mut cmd = Command::new(&server_bin);
    cmd.current_dir(exe_dir);
    cmd.args(["--bind", addr, "--exit-when-unused"])
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    #[cfg(all(target_os = "windows", not(debug_assertions)))]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    // Where the OS loader looks for the OpenCASCADE shared libraries: PATH for DLLs on Windows,
    // LD_LIBRARY_PATH on Linux (the server also has a `$ORIGIN` rpath there).
    let lib_path_var = if cfg!(windows) { "PATH" } else { "LD_LIBRARY_PATH" };
    let cur_path = env::var_os(lib_path_var).unwrap_or_default();
    let mut paths = env::split_paths(&cur_path).collect::<Vec<_>>();
    if let Some(occt_bin) = find_vendor_occt_bin(&cur_exe) {
        paths.insert(0, occt_bin);
    }
    paths.insert(0, exe_dir.join("deps"));
    paths.insert(0, exe_dir.to_path_buf());
    if let Ok(joined) = env::join_paths(paths) {
        cmd.env(lib_path_var, joined);
    }

    info!("Auto-spawning local CAD server: {}", server_bin.display());
    cmd.spawn().map(watch_server).map_err(|e| {
        let msg = format!("Could not start {}: {e}", server_bin.display());
        log::error!("{msg}");
        msg
    })
}

/// Tells the log how the server this app started ended.
fn watch_server(mut child: std::process::Child) {
    let pid = child.id();
    let _ = std::thread::Builder::new().name("server-watch".into()).spawn(move || match child.wait() {
        Ok(status) if status.success() => log::info!("The local server (process {pid}) ended"),
        Ok(status) => log::error!("The local server (process {pid}) ended unexpectedly: {status}. Its own log tells more: server.log, server-crashes.log"),
        Err(e) => log::warn!("Cannot watch the local server (process {pid}): {e}"),
    });
}

/// OpenCASCADE runtime library dir of the vendored SDK (`deploy/setup_occt.py`) in one of the
/// five parents of `start`: `opencascade-8.0.2-vc14-64/win64/vc14/bin` on Windows,
/// `opencascade-8.0.2-linux-x64/lib` elsewhere.
fn find_vendor_occt_bin(start: &Path) -> Option<PathBuf> {
    let sdk_lib_dir: &[&str] = if cfg!(windows) {
        &["opencascade-8.0.2-vc14-64", "win64", "vc14", "bin"]
    } else {
        &["opencascade-8.0.2-linux-x64", "lib"]
    };
    let mut dir = start.parent()?;
    for _ in 0..5 {
        let candidate = sdk_lib_dir.iter().fold(dir.join("vendor").join("occt"), |p, part| p.join(part));
        if candidate.exists() {
            return Some(candidate);
        }
        dir = dir.parent()?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// The node refuses engine requests before `OpenDocument`: connecting must not send
    /// `GetSnapshot` (a fresh client has no document open yet).
    #[test]
    fn connecting_sends_no_get_snapshot_before_a_document_is_open() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::channel::<ClientRequest>();
        thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let Ok(mut stream) = stream else { continue };
                let tx = tx.clone();
                thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                    while let Ok(req) = read_frame::<_, ClientRequest>(&mut stream) {
                        let pong = ServerResponse::Pong { kernel_version: "fake".into(), protocol_version: inventia_protocol::WIRE_PROTOCOL_VERSION };
                        if matches!(req, ClientRequest::Ping) && write_frame(&mut stream, &pong).is_err() || tx.send(req).is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let handle = RpcClientHandle::connect_or_spawn(addr, false);
        // Wait for the worker's connection, then send one request to prove the link works.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if let Some(NetEvent::Connected { .. }) = handle.try_recv() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        handle.send(ClientRequest::Ping);
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(req) = rx.recv_timeout(Duration::from_millis(50)) {
                got.push(req);
            }
            if got.iter().filter(|r| matches!(r, ClientRequest::Ping)).count() >= 2 {
                break;
            }
        }
        assert!(got.iter().any(|r| matches!(r, ClientRequest::Ping)), "the connection carries requests: {got:?}");
        assert!(!got.iter().any(|r| matches!(r, ClientRequest::GetSnapshot)), "no GetSnapshot before OpenDocument: {got:?}");
    }

    /// A node of another version is left alone, and used as soon as a fitting one is there.
    #[test]
    fn a_node_of_another_version_is_waited_for() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for (i, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { continue };
                let protocol_version = inventia_protocol::WIRE_PROTOCOL_VERSION - u32::from(i == 0);
                thread::spawn(move || {
                    while read_frame::<_, ClientRequest>(&mut stream).is_ok() {
                        let _ = write_frame(&mut stream, &ServerResponse::Pong { kernel_version: "fake".into(), protocol_version });
                    }
                });
            }
        });
        let handle = RpcClientHandle::connect_or_spawn(addr, true);
        match next_event(&handle, 5) {
            Some(NetEvent::Disconnected { reason }) => assert!(reason.contains("older Inventia server is still running"), "{reason}"),
            _ => panic!("says why it cannot connect"),
        }
        assert!(matches!(next_event(&handle, 5), Some(NetEvent::Connected { .. })), "goes on by itself");
    }

    /// Next `NetEvent` within `secs`, skipping `Response`s.
    fn next_event(handle: &RpcClientHandle, secs: u64) -> Option<NetEvent> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            match handle.try_recv() {
                Some(NetEvent::Response(_)) => {}
                Some(e) => return Some(e),
                None => thread::sleep(Duration::from_millis(5)),
            }
        }
        None
    }

    /// Fake remote node: answers `Ping`, accepts password "right" (token "tok-1") or token
    /// "tok-1", refuses everything else with the hub's message; records every request.
    fn fake_remote_node() -> (String, mpsc::Receiver<(usize, ClientRequest)>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap().to_string();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for (conn, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { continue };
                let tx = tx.clone();
                thread::spawn(move || {
                    while let Ok(req) = read_frame::<_, ClientRequest>(&mut stream) {
                        let reply = match &req {
                            ClientRequest::Ping => Some(ServerResponse::Pong {
                                kernel_version: "fake".into(),
                                protocol_version: inventia_protocol::WIRE_PROTOCOL_VERSION,
                            }),
                            ClientRequest::GatewayAuth(GatewayAuth::Password { password, .. }) if password == "right" => {
                                Some(ServerResponse::GatewaySignedIn { token: "tok-1".into(), user: UserInfo { email: "a@x".into(), ..Default::default() } })
                            }
                            ClientRequest::GatewayAuth(GatewayAuth::Token { token }) if token == "tok-1" => {
                                Some(ServerResponse::GatewaySignedIn { token: "tok-1".into(), user: UserInfo { email: "a@x".into(), ..Default::default() } })
                            }
                            ClientRequest::GatewayAuth(_) => Some(ServerResponse::Error { message: "Wrong email or password".into() }),
                            _ => None,
                        };
                        let _ = tx.send((conn, req));
                        if let Some(r) = reply
                            && write_frame(&mut stream, &r).is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        (addr, rx)
    }

    /// A remote node asks for the hub account before anything else; the client sends
    /// Ping then GatewayAuth, shows the hub's refusal, proceeds on GatewaySignedIn (queued
    /// requests follow on that connection) and resumes with the token, not the password.
    #[test]
    fn remote_node_signs_in_with_a_hub_account_before_any_request() {
        let (addr, rx) = fake_remote_node();
        let handle = RpcClientHandle::connect_requiring_sign_in_for_test(addr.clone());
        match next_event(&handle, 5) {
            Some(NetEvent::SignInRequired { addr: a, error: None }) => assert_eq!(a, addr),
            _ => panic!("the client asks for the hub account first"),
        }
        handle.send(ClientRequest::RequestPeersList);

        handle.gateway_sign_in(GatewayAuth::Password { email: "a@x".into(), password: "wrong".into() });
        match next_event(&handle, 5) {
            Some(NetEvent::SignInRequired { error: Some(e), .. }) => assert_eq!(e, "Wrong email or password"),
            _ => panic!("a refusal shows the hub's error"),
        }
        assert!(handle.pending_gateway_auth().is_none(), "refused credentials are dropped");

        handle.gateway_sign_in(GatewayAuth::Password { email: "a@x".into(), password: "right".into() });
        match next_event(&handle, 5) {
            Some(NetEvent::NodeSignedIn { user, .. }) => assert_eq!(user.email, "a@x"),
            _ => panic!("signed in"),
        }
        assert!(matches!(next_event(&handle, 5), Some(NetEvent::Connected { .. })));
        assert!(
            matches!(handle.pending_gateway_auth(), Some(GatewayAuth::Token { token }) if token == "tok-1"),
            "the password is replaced by the session token"
        );

        // On the signed-in connection: Ping, GatewayAuth, then the queued request.
        let mut by_conn: std::collections::BTreeMap<usize, Vec<ClientRequest>> = Default::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok((c, r)) = rx.recv_timeout(Duration::from_millis(50)) {
                by_conn.entry(c).or_default().push(r);
            }
            if by_conn.values().any(|v| v.iter().any(|r| matches!(r, ClientRequest::RequestPeersList))) {
                break;
            }
        }
        let signed = by_conn.values().find(|v| v.iter().any(|r| matches!(r, ClientRequest::RequestPeersList))).expect("the queued request arrives");
        assert!(matches!(signed[0], ClientRequest::Ping), "{signed:?}");
        assert!(matches!(&signed[1], ClientRequest::GatewayAuth(GatewayAuth::Password { password, .. }) if password == "right"), "{signed:?}");
        assert!(matches!(signed[2], ClientRequest::RequestPeersList), "{signed:?}");
        for reqs in by_conn.values() {
            let first_other = reqs.iter().position(|r| !matches!(r, ClientRequest::Ping | ClientRequest::GatewayAuth(_)));
            if let Some(i) = first_other {
                assert!(reqs[..i].iter().any(|r| matches!(r, ClientRequest::GatewayAuth(_))), "nothing before sign-in: {reqs:?}");
            }
        }
    }

    /// A loopback node never asks for a sign-in.
    #[test]
    fn loopback_node_needs_no_sign_in() {
        let (addr, rx) = fake_remote_node();
        let handle = RpcClientHandle::connect_or_spawn(addr, false);
        assert!(matches!(next_event(&handle, 5), Some(NetEvent::Connected { .. })), "connected without credentials");
        handle.send(ClientRequest::RequestPeersList);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok((_, r)) = rx.recv_timeout(Duration::from_millis(50)) {
                assert!(!matches!(r, ClientRequest::GatewayAuth(_)), "no GatewayAuth over loopback");
                if matches!(r, ClientRequest::RequestPeersList) {
                    return;
                }
            }
        }
        panic!("the request reaches the loopback node");
    }
}
