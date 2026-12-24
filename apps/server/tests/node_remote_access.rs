//! The node listens on loopback by default; a bind failure is an error (no
//! silent fallback); a node reachable from the network serves non-loopback clients only after
//! they signed in with a hub account.

use std::net::{IpAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use inventia_protocol::cloud::{
    CLOUD_PROTOCOL_VERSION, CloudRequest, CloudResponse, DocFilter, DocScope, LOCAL_REMOTE_ID, SyncReplyBody, SyncRequest, SyncRequestBody,
    SyncResponse,
};
use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::transport::{self, ClientTls, PinStore};
use inventia_protocol::{ClientRequest, PRE_AUTH_MAX_FRAME_BYTES, ServerResponse, read_frame, write_frame};
use inventia_server::hub::{HubConfig, HubHandle, start_hub};
use inventia_server::{ServerConfig, start_node};

const T: Duration = Duration::from_secs(20);

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "inventia-node-remote-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A non-loopback address of this machine (the interface of the default route), if any.
fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

#[test]
fn node_defaults_to_loopback() {
    assert_eq!(ServerConfig::default().bind_addr, "127.0.0.1");
}

#[test]
fn node_never_falls_back_to_loopback_when_its_bind_fails() {
    let dir = temp_dir("bindfail");
    // 192.0.2.1 (TEST-NET-1) is not an address of this machine: binding it fails.
    let r = start_node(ServerConfig {
        bind_addr: "192.0.2.1".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        ..ServerConfig::default()
    });
    assert!(r.is_err(), "a failed bind must stop the node, not fall back to 127.0.0.1");
}

#[test]
fn lan_client_cannot_use_the_node_without_a_hub_sign_in() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: this machine has no non-loopback address");
        return;
    };
    let dir = temp_dir("lan");
    let started = start_node(ServerConfig {
        bind_addr: "0.0.0.0".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        ..ServerConfig::default()
    });
    let node = match started {
        Err(e) => {
            // Refusing to serve the network without --allow-remote closes the hole too.
            assert!(e.to_string().contains("allow-remote"), "{e}");
            return;
        }
        Ok(n) => n,
    };
    let addr = format!("{ip}:{}", node.local_addr.port());
    let mut s = transport::connect_tls(&addr, T, &ClientTls::pinned(PinStore::memory())).expect("TLS to the node over the LAN address");
    s.set_read_timeout(Some(T)).unwrap();
    write_frame(&mut s, &ClientRequest::Cloud(CloudRequest::ListRemotes)).unwrap();
    let reply: ServerResponse = read_frame(&mut s).expect("a reply");
    assert!(
        !matches!(reply, ServerResponse::Cloud(CloudResponse::Remotes(_))),
        "a LAN client used the node's own identity without signing in: {reply:?}"
    );
    node.shutdown();
}

#[test]
fn node_refuses_to_serve_the_network_without_allow_remote_and_a_hub() {
    let dir = temp_dir("exposure");
    let cfg = |allow_remote: bool, remote_hub: Option<&str>| ServerConfig {
        bind_addr: "0.0.0.0".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        allow_remote,
        remote_hub: remote_hub.map(str::to_string),
        ..ServerConfig::default()
    };
    let e = start_node(cfg(false, None)).err().expect("0.0.0.0 without --allow-remote is refused");
    assert!(e.to_string().contains("--allow-remote"), "{e}");
    let e = start_node(cfg(true, None)).err().expect("--allow-remote without a hub is refused");
    assert!(e.to_string().contains("--remote-hub"), "{e}");
}

const EMAIL: &str = "lan@example.com";
const PASSWORD: &str = "correct horse battery";

/// Hub with one account (registered over a raw hub connection).
fn hub_with_account(dir: &std::path::Path) -> HubHandle {
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.join("hub").to_string_lossy().into_owned(),
        registration_open: true,
        ..HubConfig::default()
    })
    .unwrap();
    let mut s = TcpStream::connect(hub.local_addr).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    let mut call = |req_id: u64, body: SyncRequestBody| -> SyncReplyBody {
        write_frame(&mut s, &ClientRequest::Sync(SyncRequest { req_id, body })).unwrap();
        loop {
            if let ServerResponse::Sync(SyncResponse::Reply { req_id: r, body }) = read_frame::<_, ServerResponse>(&mut s).unwrap()
                && r == req_id
            {
                return body;
            }
        }
    };
    let hello = SyncRequestBody::Hello { protocol_version: CLOUD_PROTOCOL_VERSION, node_id: "test".into(), node_name: "test".into() };
    assert!(matches!(call(1, hello), SyncReplyBody::Welcome { .. }));
    let reg = SyncRequestBody::Register { email: EMAIL.into(), display_name: "LAN User".into(), password: PASSWORD.into() };
    assert!(matches!(call(2, reg), SyncReplyBody::AuthOk { .. }));
    hub
}

/// Next reply that is not a pushed update.
fn reply<S: std::io::Read>(s: &mut S) -> ServerResponse {
    loop {
        let r: ServerResponse = read_frame(s).expect("a reply");
        let pushed = matches!(r, ServerResponse::Snapshot(_) | ServerResponse::PeersListUpdated { .. })
            || matches!(r, ServerResponse::Cloud(CloudResponse::Presence(_) | CloudResponse::SyncStatus { .. }));
        if !pushed {
            return r;
        }
    }
}

fn call<S: std::io::Read + std::io::Write>(s: &mut S, req: ClientRequest) -> ServerResponse {
    write_frame(s, &req).unwrap();
    reply(s)
}

#[test]
fn lan_client_signs_in_with_a_hub_account_and_works_as_that_account() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: this machine has no non-loopback address");
        return;
    };
    let dir = temp_dir("signin");
    let hub = hub_with_account(&dir);
    let node = start_node(ServerConfig {
        bind_addr: "0.0.0.0".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        allow_remote: true,
        remote_hub: Some(hub.local_addr.to_string()),
        ..ServerConfig::default()
    })
    .expect("node with --allow-remote");
    let port = node.local_addr.port();

    // The node's own user (loopback) has a local document.
    let mut local = TcpStream::connect(("127.0.0.1", port)).unwrap();
    local.set_read_timeout(Some(T)).unwrap();
    let create = CloudRequest::CreateDocument { name: "Private".into(), description: String::new(), remote_id: LOCAL_REMOTE_ID.into(), owner: None };
    let r = call(&mut local, ClientRequest::Cloud(create.clone()));
    assert!(matches!(r, ServerResponse::Cloud(CloudResponse::DocumentCreated(_))), "{r:?}");

    let addr = format!("{ip}:{port}");
    let connect = || {
        let s = transport::connect_tls(&addr, T, &ClientTls::pinned(PinStore::memory())).expect("TLS over the LAN address");
        s.set_read_timeout(Some(T)).unwrap();
        s
    };

    // Before sign-in: Ping only; frames are capped.
    let mut lan = connect();
    assert!(matches!(call(&mut lan, ClientRequest::Ping), ServerResponse::Pong { .. }));
    let r = call(&mut lan, ClientRequest::Cloud(CloudRequest::ListRemotes));
    assert!(matches!(&r, ServerResponse::Error { message } if message.contains("Sign in first")), "{r:?}");
    let mut big = connect();
    let password = "x".repeat(PRE_AUTH_MAX_FRAME_BYTES + 16);
    let _ = write_frame(&mut big, &ClientRequest::GatewayAuth(GatewayAuth::Password { email: EMAIL.into(), password }));
    match read_frame::<_, ServerResponse>(&mut big) {
        Ok(ServerResponse::Error { message }) => assert!(message.contains("before sign-in"), "{message}"),
        Ok(other) => panic!("oversized pre-auth frame accepted: {other:?}"),
        Err(_) => {}
    }

    // Wrong password, then the account's password.
    let wrong = GatewayAuth::Password { email: EMAIL.into(), password: "wrong".into() };
    assert!(matches!(call(&mut lan, ClientRequest::GatewayAuth(wrong)), ServerResponse::Error { .. }));
    let right = GatewayAuth::Password { email: EMAIL.into(), password: PASSWORD.into() };
    match call(&mut lan, ClientRequest::GatewayAuth(right)) {
        ServerResponse::GatewaySignedIn { user, .. } => assert_eq!(user.email, EMAIL),
        other => panic!("sign-in failed: {other:?}"),
    }
    assert_eq!(node.remote_account_count(), 1);

    // Signed in: exactly the hub, as that account; none of the node user's local documents.
    match call(&mut lan, ClientRequest::Cloud(CloudRequest::ListRemotes)) {
        ServerResponse::Cloud(CloudResponse::Remotes(remotes)) => {
            assert_eq!(remotes.len(), 1);
            assert_eq!(remotes[0].user.as_ref().map(|u| u.email.as_str()), Some(EMAIL));
        }
        other => panic!("{other:?}"),
    }
    let filter = DocFilter { scope: DocScope::All, search: String::new(), remote_id: None };
    match call(&mut lan, ClientRequest::Cloud(CloudRequest::ListDocuments { filter })) {
        ServerResponse::Cloud(CloudResponse::Documents { docs, .. }) => {
            assert!(docs.iter().all(|d| d.name != "Private"), "the node user's local document leaked: {docs:?}");
        }
        other => panic!("{other:?}"),
    }
    // No local documents, no server files.
    assert!(matches!(call(&mut lan, ClientRequest::Cloud(create)), ServerResponse::Cloud(CloudResponse::Error { .. })));
    let r = call(&mut lan, ClientRequest::ImportStep { path: "C:/x.step".into() });
    assert!(matches!(&r, ServerResponse::Error { message } if message.contains("files on the server")), "{r:?}");
    node.shutdown();
}

/// Connections from another machine that never sign in are capped per address (each
/// holds a thread until its handshake / sign-in deadline), so one address cannot exhaust the
/// node; this computer's own clients are not counted.
#[test]
fn lan_connections_signing_in_are_capped_per_address() {
    use std::io::Read;
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: this machine has no non-loopback address");
        return;
    };
    let dir = temp_dir("perip");
    let hub = hub_with_account(&dir);
    let node = start_node(ServerConfig {
        bind_addr: "0.0.0.0".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        allow_remote: true,
        remote_hub: Some(hub.local_addr.to_string()),
        ..ServerConfig::default()
    })
    .expect("node with --allow-remote");
    let port = node.local_addr.port();
    let still_open = |s: &mut TcpStream, wait: Duration| {
        s.set_read_timeout(Some(wait)).unwrap();
        let mut b = [0u8; 1];
        matches!(s.read(&mut b), Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
    };
    let mut silent: Vec<TcpStream> =
        (0..inventia_server::gateway::PRE_AUTH_MAX_PER_IP).map(|_| TcpStream::connect((ip, port)).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(300));
    let mut extra = TcpStream::connect((ip, port)).unwrap();
    assert!(!still_open(&mut extra, Duration::from_secs(3)), "one address held more than PRE_AUTH_MAX_PER_IP connections signing in");
    assert!(still_open(&mut silent[0], Duration::from_millis(300)), "admitted connections wait for their handshake");
    let mut local = TcpStream::connect(("127.0.0.1", port)).unwrap();
    local.set_read_timeout(Some(T)).unwrap();
    assert!(matches!(call(&mut local, ClientRequest::Ping), ServerResponse::Pong { .. }), "the local user was refused");
    node.shutdown();
}
