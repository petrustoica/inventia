//! Web gateway: WebSocket clients (one per browser tab) speak bincode `ClientRequest` /
//! `ServerResponse` binary messages, must sign in with a hub account (verified by the hub), get
//! independent client registrations on that account's node, and can only do what the account
//! may do. Browser origins are checked; pre-auth messages are capped; `wss://` works with the
//! hub's certificate.

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use inventia_protocol::cloud::{
    CLOUD_PROTOCOL_VERSION, CloudRequest, CloudResponse, LOCAL_REMOTE_ID, OpenTarget, Permissions, Principal, RemoteConnState, SyncReplyBody, SyncRequest,
    SyncRequestBody, SyncResponse,
};
use inventia_math::{DVec2, DatumPlane, SketchCurve};
use inventia_protocol::{ExtrudeMode, FeatureNode, SketchData, SketchPlaneRef, StudioTabKind};
use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::transport::{self, ClientTls, PinStore};
use inventia_protocol::{
    ClientRequest, PRE_AUTH_MAX_FRAME_BYTES, ServerResponse, WIRE_PROTOCOL_VERSION, decode_message, encode_message, read_frame,
    write_frame,
};
use inventia_server::gateway::{GatewayConfig, GatewayHandle, start_gateway, start_gateway_with_clock};
use inventia_server::hub::throttle::FakeClock;
use inventia_server::hub::{HubConfig, HubHandle, start_hub};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const T: Duration = Duration::from_secs(20);
const ORIGIN: &str = "https://cad.example.com";
const EMAIL: &str = "web@example.com";
const PASSWORD: &str = "correct horse battery";

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "inventia-web-gateway-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// One request / reply on a raw hub connection.
fn hub_call(s: &mut TcpStream, req_id: u64, body: SyncRequestBody) -> SyncReplyBody {
    write_frame(s, &ClientRequest::Sync(SyncRequest { req_id, body })).unwrap();
    loop {
        match read_frame::<_, ServerResponse>(s).expect("hub reply") {
            ServerResponse::Sync(SyncResponse::Reply { req_id: r, body }) if r == req_id => return body,
            _ => continue,
        }
    }
}

fn hub_session(hub: &HubHandle) -> TcpStream {
    let mut s = TcpStream::connect(hub.local_addr).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    let hello = SyncRequestBody::Hello { protocol_version: CLOUD_PROTOCOL_VERSION, node_id: "test".into(), node_name: "test".into() };
    assert!(matches!(hub_call(&mut s, 1, hello), SyncReplyBody::Welcome { .. }));
    s
}

/// Hub with one account; returns the hub and that account's session token.
fn hub_with_account(dir: &Path) -> (HubHandle, String) {
    let hub = start_hub(HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.join("hub").to_string_lossy().into_owned(),
        hub_name: "Web Hub".into(),
        registration_open: true,
        session_ttl_days: 30,
        ..HubConfig::default()
    })
    .unwrap();
    let mut s = hub_session(&hub);
    let reg = SyncRequestBody::Register { email: EMAIL.into(), display_name: "Web User".into(), password: PASSWORD.into() };
    let token = match hub_call(&mut s, 2, reg) {
        SyncReplyBody::AuthOk { token, .. } => token,
        other => panic!("register failed: {other:?}"),
    };
    (hub, token)
}

fn gateway(dir: &Path, hub: &HubHandle) -> GatewayHandle {
    let mut cfg = GatewayConfig::new(dir.join("hub"), hub.local_addr.to_string());
    cfg.bind_addr = "127.0.0.1".into();
    cfg.port = 0;
    cfg.allowed_origins = vec![ORIGIN.into()];
    start_gateway(cfg).unwrap()
}

struct Tab {
    ws: WebSocket<TcpStream>,
}

impl Tab {
    fn open(gw: &GatewayHandle, origin: Option<&str>) -> Result<Tab, String> {
        let tcp = TcpStream::connect(gw.local_addr).unwrap();
        tcp.set_read_timeout(Some(T)).unwrap();
        let mut req = format!("ws://{}/", gw.local_addr).into_client_request().unwrap();
        if let Some(o) = origin {
            req.headers_mut().insert("Origin", o.parse().unwrap());
        }
        tungstenite::client(req, tcp).map(|(ws, _)| Tab { ws }).map_err(|e| e.to_string())
    }

    fn send(&mut self, req: &ClientRequest) {
        self.ws.send(Message::Binary(encode_message(req).unwrap().into())).unwrap();
    }

    fn recv(&mut self) -> ServerResponse {
        loop {
            match self.ws.read().expect("gateway message") {
                Message::Binary(b) => return decode_message(&b, usize::MAX).unwrap(),
                Message::Close(_) => panic!("gateway closed the connection"),
                _ => continue,
            }
        }
    }

    /// Next response matching `pred` (others, e.g. pushed snapshots, are skipped).
    fn recv_until(&mut self, what: &str, pred: impl Fn(&ServerResponse) -> bool) -> ServerResponse {
        let t0 = Instant::now();
        loop {
            assert!(t0.elapsed() < T, "timed out waiting for {what}");
            let r = self.recv();
            if pred(&r) {
                return r;
            }
        }
    }

    fn call(&mut self, req: ClientRequest) -> ServerResponse {
        self.send(&req);
        self.recv_until("a reply", |r| {
            !matches!(r, ServerResponse::Snapshot(_) | ServerResponse::PeersListUpdated { .. })
                && !matches!(r, ServerResponse::Cloud(CloudResponse::Presence(_) | CloudResponse::SyncStatus { .. } | CloudResponse::Remotes(_)))
        })
    }

    fn cloud(&mut self, req: CloudRequest) -> CloudResponse {
        self.send(&ClientRequest::Cloud(req));
        match self.recv_until("a cloud reply", |r| {
            matches!(r, ServerResponse::Cloud(c) if !matches!(c, CloudResponse::Presence(_) | CloudResponse::SyncStatus { .. } | CloudResponse::DocumentChanged(_)))
                || matches!(r, ServerResponse::Error { .. })
        }) {
            ServerResponse::Cloud(c) => c,
            other => panic!("expected a cloud reply, got {other:?}"),
        }
    }

    fn sign_in(&mut self, auth: GatewayAuth) -> Result<String, String> {
        match self.call(ClientRequest::GatewayAuth(auth)) {
            ServerResponse::GatewaySignedIn { token, user } => {
                assert_eq!(user.email, EMAIL);
                Ok(token)
            }
            ServerResponse::Error { message } => Err(message),
            other => panic!("unexpected sign-in reply {other:?}"),
        }
    }
}

fn is_error(r: &ServerResponse) -> bool {
    matches!(r, ServerResponse::Error { .. })
}

/// Looking at a model without touching anything sends no requests: the connection must stay.
#[test]
fn a_quiet_tab_stays_connected() {
    let dir = temp_dir("quiet");
    let (hub, _) = hub_with_account(&dir);
    let gw = gateway(&dir, &hub);
    let mut tab = Tab::open(&gw, Some(ORIGIN)).unwrap();
    tab.sign_in(GatewayAuth::Password { email: EMAIL.into(), password: PASSWORD.into() }).expect("sign-in");
    std::thread::sleep(transport::HANDSHAKE_TIMEOUT + Duration::from_secs(2));
    assert!(matches!(tab.cloud(CloudRequest::ListRemotes), CloudResponse::Remotes(r) if r.len() == 1));
}

#[test]
fn browser_tabs_sign_in_with_the_hub_and_get_independent_sessions() {
    let dir = temp_dir("tabs");
    let (hub, _) = hub_with_account(&dir);
    let gw = gateway(&dir, &hub);

    // Tab 1: version probe, then nothing works before sign-in; bad credentials are refused.
    let mut tab1 = Tab::open(&gw, Some(ORIGIN)).unwrap();
    match tab1.call(ClientRequest::Ping) {
        ServerResponse::Pong { protocol_version, .. } => assert_eq!(protocol_version, WIRE_PROTOCOL_VERSION),
        other => panic!("expected Pong, got {other:?}"),
    }
    let r = tab1.call(ClientRequest::Cloud(CloudRequest::ListRemotes));
    assert!(matches!(&r, ServerResponse::Error { message } if message.contains("Sign in")), "{r:?}");
    assert!(tab1.sign_in(GatewayAuth::Token { token: "not-a-session".into() }).is_err());
    assert!(tab1.sign_in(GatewayAuth::Password { email: EMAIL.into(), password: "wrong password".into() }).is_err());
    let token = tab1.sign_in(GatewayAuth::Password { email: EMAIL.into(), password: PASSWORD.into() }).expect("sign-in");

    // The account node has exactly the gateway's hub, signed in as this account.
    let remotes = match tab1.cloud(CloudRequest::ListRemotes) {
        CloudResponse::Remotes(r) => r,
        other => panic!("{other:?}"),
    };
    assert_eq!(remotes.len(), 1);
    assert_eq!(remotes[0].state, RemoteConnState::SignedIn);
    assert_eq!(remotes[0].user.as_ref().map(|u| u.email.as_str()), Some(EMAIL));
    let remote_id = remotes[0].remote_id.clone();

    // Create a hub document and open it.
    let doc = match tab1.cloud(CloudRequest::CreateDocument {
        name: "Web doc".into(),
        description: String::new(),
        remote_id: remote_id.clone(),
        owner: None,
    }) {
        CloudResponse::DocumentCreated(info) => info,
        other => panic!("{other:?}"),
    };
    let target = OpenTarget::Branch(doc.default_branch.clone());
    match tab1.cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: target.clone() }) {
        CloudResponse::DocumentOpened { read_only, .. } => assert!(!read_only, "the owner edits"),
        other => panic!("{other:?}"),
    }
    tab1.send(&ClientRequest::GetSnapshot);
    tab1.recv_until("the snapshot", |r| matches!(r, ServerResponse::Snapshot(_)));

    // Tab 2 resumes with the token: its own registration, nothing open yet.
    let mut tab2 = Tab::open(&gw, Some(ORIGIN)).unwrap();
    assert_eq!(tab2.sign_in(GatewayAuth::Token { token: token.clone() }).unwrap(), token);
    let r = tab2.call(ClientRequest::GetSnapshot);
    assert!(matches!(&r, ServerResponse::Error { message } if message.contains("No document is open")), "{r:?}");
    match tab2.cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target }) {
        CloudResponse::DocumentOpened { .. } => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(gw.connection_count(), 2);
    assert_eq!(gw.account_count(), 1, "tabs of one account share its node");
    let peers = tab2.call_until_peers();
    assert_eq!(peers, 2, "two independent clients on the document");

    // Web connections cannot touch server files, other servers or local documents.
    tab1.send(&ClientRequest::ImportStep { path: "C:/x.step".into() });
    let r = tab1.recv_until("the refusal", is_error);
    assert!(matches!(&r, ServerResponse::Error { message } if message.contains("files on the server")), "{r:?}");

    // An export comes back as a file; the client's path only names it.
    let curves = (0..4).map(|i| SketchCurve::Line { id: i as u32 + 1, start_idx: i, end_idx: (i + 1) % 4 }).collect();
    let sketch = SketchData {
        id: 0,
        name: "S".into(),
        plane: SketchPlaneRef::Datum(DatumPlane::Top),
        points: [(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)].map(|(x, y)| DVec2::new(x, y)).to_vec(),
        segments: vec![],
        curves,
        constraints: vec![],
        construction_curves: vec![],
        closed_loops: vec![],
        regions: vec![],
        visible: true,
        next_curve_id_counter: 5,
        user_points: vec![],
        auto_hidden_once: false,
        external_bindings: vec![],
    };
    tab1.send(&ClientRequest::UpsertSketch { sketch });
    let has_sketch = |r: &ServerResponse| matches!(r, ServerResponse::Snapshot(s) if s.features.iter().any(|f| matches!(f, FeatureNode::Sketch(_))));
    let ServerResponse::Snapshot(snap) = tab1.recv_until("the sketch", has_sketch) else { unreachable!() };
    let sketch_id = snap.features.iter().find(|f| matches!(f, FeatureNode::Sketch(_))).unwrap().id();
    tab1.send(&ClientRequest::AddExtrude {
        sketch_id,
        selected_regions: vec![],
        selected_faces: vec![],
        depth_mm: 5.0,
        symmetric: false,
        mode: ExtrudeMode::New,
        target_parts: vec![],
        merge_all: true,
        offset_mm: 0.0,
        depth_expr: None,
        offset_expr: None,
    });
    tab1.recv_until("the part", |r| matches!(r, ServerResponse::Snapshot(s) if s.parts.len() == 1));
    for asked in ["C:/Windows/../plate.step", "plate.step"] {
        tab1.send(&ClientRequest::ExportStep { path: asked.into() });
        match tab1.recv_until("the export", |r| is_error(r) || matches!(r, ServerResponse::FileExported { .. } | ServerResponse::StepExported { .. })) {
            ServerResponse::FileExported { name, bytes } => {
                assert_eq!(name, "plate.step");
                assert!(bytes.starts_with(b"ISO-10303-21"), "a STEP file");
            }
            other => panic!("{asked}: {other:?}"),
        }
    }
    for bad in ["plate.exe", ".step", "C:/dir/"] {
        tab1.send(&ClientRequest::ExportStep { path: bad.into() });
        let r = tab1.recv_until("the refusal", |r| is_error(r) || matches!(r, ServerResponse::FileExported { .. }));
        assert!(matches!(&r, ServerResponse::Error { message } if message.contains("name for an export")), "{bad}: {r:?}");
    }
    assert!(matches!(tab1.cloud(CloudRequest::AddRemote { name: "x".into(), address: "10.0.0.1:7979".into() }), CloudResponse::Error { .. }));
    assert!(matches!(
        tab1.cloud(CloudRequest::Login { remote_id: remote_id.clone(), email: EMAIL.into(), password: PASSWORD.into() }),
        CloudResponse::Error { .. }
    ));
    assert!(matches!(
        tab1.cloud(CloudRequest::CreateDocument { name: "L".into(), description: String::new(), remote_id: LOCAL_REMOTE_ID.into(), owner: None }),
        CloudResponse::Error { .. }
    ));

    // The document reached the hub under this account (pushed with its session).
    let mut s = hub_session(&hub);
    assert!(matches!(hub_call(&mut s, 2, SyncRequestBody::ResumeSession { token }), SyncReplyBody::AuthOk { .. }));
    let t0 = Instant::now();
    loop {
        match hub_call(&mut s, 3, SyncRequestBody::GetDocument { doc_id: doc.doc_id.clone() }) {
            SyncReplyBody::Document(info) => {
                assert_eq!(info.name, "Web doc");
                break;
            }
            other => {
                assert!(t0.elapsed() < T, "document never reached the hub: {other:?}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    // A second account gets its own account node and only the permissions the hub gives it.
    let reg = SyncRequestBody::Register { email: "viewer@example.com".into(), display_name: "Viewer".into(), password: PASSWORD.into() };
    let mut s2 = hub_session(&hub);
    let viewer = match hub_call(&mut s2, 2, reg) {
        SyncReplyBody::AuthOk { user, .. } => user,
        other => panic!("{other:?}"),
    };
    let share = CloudRequest::SetShare {
        doc_id: doc.doc_id.clone(),
        principal: Principal::User { user_id: viewer.user_id.clone(), email: viewer.email.clone() },
        permissions: Permissions::VIEW,
    };
    match tab1.cloud(share) {
        CloudResponse::Shares { .. } => {}
        other => panic!("{other:?}"),
    }
    let mut tab3 = Tab::open(&gw, Some(ORIGIN)).unwrap();
    match tab3.call(ClientRequest::GatewayAuth(GatewayAuth::Password { email: viewer.email.clone(), password: PASSWORD.into() })) {
        ServerResponse::GatewaySignedIn { user, .. } => assert_eq!(user.user_id, viewer.user_id),
        other => panic!("{other:?}"),
    }
    assert_eq!(gw.account_count(), 2);
    match tab3.cloud(CloudRequest::OpenDocument { doc_id: doc.doc_id.clone(), target: OpenTarget::Branch(doc.default_branch.clone()) }) {
        CloudResponse::DocumentOpened { read_only, .. } => assert!(read_only, "a viewer's tab is read-only"),
        other => panic!("{other:?}"),
    }
    tab3.send(&ClientRequest::CreateTab { name: "Nope".into(), kind: StudioTabKind::PartStudio });
    let r = tab3.recv_until("the refusal", is_error);
    assert!(matches!(&r, ServerResponse::Error { message } if message.contains("Read-only")), "{r:?}");
    gw.shutdown();
}

impl Tab {
    /// Number of connected peers on the bound document (`RequestPeersList`).
    fn call_until_peers(&mut self) -> usize {
        self.send(&ClientRequest::RequestPeersList);
        match self.recv_until("the peers list", |r| matches!(r, ServerResponse::PeersListUpdated { .. })) {
            ServerResponse::PeersListUpdated { peers, .. } => peers.len(),
            _ => unreachable!(),
        }
    }
}

#[test]
fn gateway_checks_origins_and_caps_messages_before_sign_in() {
    let dir = temp_dir("origin");
    let (hub, _) = hub_with_account(&dir);
    let gw = gateway(&dir, &hub);

    let refused = Tab::open(&gw, Some("https://evil.example")).err().expect("foreign origin refused");
    assert!(refused.contains("403"), "{refused}");
    assert!(Tab::open(&gw, Some("https://cad.example.com.evil.example")).is_err());
    // No Origin header = not a browser: allowed, but still needs an account.
    let mut tool = Tab::open(&gw, None).unwrap();
    assert!(matches!(tool.call(ClientRequest::Ping), ServerResponse::Pong { .. }));

    // A message above 64 KiB before sign-in ends the connection.
    let mut big = Tab::open(&gw, Some(ORIGIN)).unwrap();
    let password = "x".repeat(PRE_AUTH_MAX_FRAME_BYTES + 16);
    big.ws.send(Message::Binary(encode_message(&ClientRequest::GatewayAuth(GatewayAuth::Password { email: EMAIL.into(), password })).unwrap().into())).unwrap();
    let mut closed = false;
    for _ in 0..4 {
        match big.ws.read() {
            Ok(Message::Binary(_)) | Ok(Message::Close(_)) => {}
            Ok(_) => continue,
            Err(_) => {
                closed = true;
                break;
            }
        }
    }
    assert!(closed, "oversized pre-auth message closes the WebSocket");
    assert_eq!(gw.account_count(), 0, "nobody signed in");
    gw.shutdown();
}

/// The hub cannot limit sign-ins per address for the gateway (every browser
/// reaches it from 127.0.0.1), so the gateway limits them per browser address itself: spraying
/// passwords over many accounts (and reconnecting) from one address gets that address blocked.
#[test]
fn gateway_throttles_sign_ins_per_client_address() {
    let dir = temp_dir("throttle");
    let (hub, _) = hub_with_account(&dir);
    let clock = FakeClock::new();
    let mut cfg = GatewayConfig::new(dir.join("hub"), hub.local_addr.to_string());
    cfg.bind_addr = "127.0.0.1".into();
    cfg.port = 0;
    cfg.allowed_origins = vec![ORIGIN.into()];
    let gw = start_gateway_with_clock(cfg, clock.clone()).unwrap();
    let mut refused = 0;
    for i in 0..6 {
        let mut tab = Tab::open(&gw, Some(ORIGIN)).unwrap();
        let auth = GatewayAuth::Password { email: format!("victim{i}@example.com"), password: "guess".into() };
        match tab.call(ClientRequest::GatewayAuth(auth)) {
            ServerResponse::Error { .. } => refused += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(refused, 6);
    let mut tab = Tab::open(&gw, Some(ORIGIN)).unwrap();
    let r = tab.sign_in(GatewayAuth::Password { email: EMAIL.into(), password: PASSWORD.into() });
    let message = r.expect_err("this address is blocked after repeated failures, even with a right password");
    assert!(message.contains("Too many failed sign-in attempts"), "{message}");
    // The block lifts with time.
    clock.advance(Duration::from_secs(60));
    let mut tab = Tab::open(&gw, Some(ORIGIN)).unwrap();
    tab.sign_in(GatewayAuth::Password { email: EMAIL.into(), password: PASSWORD.into() }).expect("sign-in after the backoff");
    gw.shutdown();
}

#[test]
fn gateway_speaks_wss_with_the_hub_certificate() {
    let dir = temp_dir("wss");
    let (hub, token) = hub_with_account(&dir);
    let gw = gateway(&dir, &hub);
    assert_eq!(gw.tls_fingerprint, hub.tls_fingerprint, "gateway serves the hub's certificate");

    let addr = gw.local_addr.to_string();
    let stream = transport::connect_tls(&addr, T, &ClientTls::pinned(PinStore::memory())).expect("TLS handshake");
    assert_eq!(stream.peer_fingerprint(), Some(gw.tls_fingerprint.as_str()));
    stream.set_read_timeout(Some(T)).unwrap();
    let mut req = format!("wss://{addr}/").into_client_request().unwrap();
    req.headers_mut().insert("Origin", ORIGIN.parse().unwrap());
    let (mut ws, _) = tungstenite::client(req, stream).expect("WebSocket over TLS");
    let send = |ws: &mut WebSocket<transport::NetStream>, r: &ClientRequest| {
        ws.send(Message::Binary(encode_message(r).unwrap().into())).unwrap()
    };
    let recv = |ws: &mut WebSocket<transport::NetStream>| loop {
        if let Message::Binary(b) = ws.read().unwrap() {
            return decode_message::<ServerResponse>(&b, usize::MAX).unwrap();
        }
    };
    send(&mut ws, &ClientRequest::Ping);
    assert!(matches!(recv(&mut ws), ServerResponse::Pong { .. }));
    send(&mut ws, &ClientRequest::GatewayAuth(GatewayAuth::Token { token }));
    assert!(matches!(recv(&mut ws), ServerResponse::GatewaySignedIn { .. }));
    gw.shutdown();
}

/// A WebSocket that never signs in keeps its slot only until the sign-in deadline:
/// neither application Pings nor WebSocket control frames extend it.
#[test]
fn gateway_closes_connections_that_do_not_sign_in_in_time() {
    let dir = temp_dir("deadline");
    let (hub, _) = hub_with_account(&dir);
    let mut cfg = GatewayConfig::new(dir.join("hub"), hub.local_addr.to_string());
    cfg.bind_addr = "127.0.0.1".into();
    cfg.port = 0;
    cfg.allowed_origins = vec![ORIGIN.into()];
    cfg.pre_auth_deadline = Duration::from_secs(1);
    let gw = start_gateway(cfg).unwrap();
    let limit = Duration::from_secs(12);

    // Application-level Pings.
    let mut tab = Tab::open(&gw, Some(ORIGIN)).unwrap();
    let t0 = Instant::now();
    let closed = loop {
        if t0.elapsed() > limit {
            break false;
        }
        if tab.ws.send(Message::Binary(encode_message(&ClientRequest::Ping).unwrap().into())).is_err() {
            break true;
        }
        match tab.ws.read() {
            Ok(Message::Binary(b)) => match decode_message::<ServerResponse>(&b, usize::MAX) {
                Ok(ServerResponse::Pong { .. }) => std::thread::sleep(Duration::from_millis(200)),
                Ok(ServerResponse::Error { message }) => {
                    assert!(message.contains("timed out"), "{message}");
                    break true;
                }
                other => panic!("unexpected {other:?}"),
            },
            Ok(_) => {}
            Err(_) => break true,
        }
    };
    assert!(closed, "a connection that only pings stayed open past the sign-in deadline");
    assert!(t0.elapsed() >= Duration::from_millis(900), "closed before the deadline");

    // WebSocket control frames only (never a whole application message).
    let mut tab = Tab::open(&gw, Some(ORIGIN)).unwrap();
    tab.ws.get_mut().set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let t0 = Instant::now();
    let closed = loop {
        if t0.elapsed() > limit {
            break false;
        }
        if tab.ws.send(Message::Ping(Vec::new().into())).is_err() {
            break true;
        }
        match tab.ws.read() {
            Ok(Message::Close(_)) => break true,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            Err(_) => break true,
        }
    };
    assert!(closed, "WebSocket pings kept an unauthenticated connection open past the sign-in deadline");
}

/// A non-loopback address of this machine (the interface of the default route), if any.
fn lan_ip() -> Option<std::net::IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// `true` while the server keeps `s` open (a read times out instead of ending).
fn still_open(s: &mut TcpStream, wait: Duration) -> bool {
    use std::io::Read;
    s.set_read_timeout(Some(wait)).unwrap();
    let mut b = [0u8; 1];
    matches!(s.read(&mut b), Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut))
}

/// One address cannot hold every gateway slot with connections that never sign in.
#[test]
fn gateway_limits_connections_signing_in_per_address() {
    let Some(ip) = lan_ip() else {
        eprintln!("skipped: this machine has no non-loopback address");
        return;
    };
    let dir = temp_dir("perip");
    let (hub, _) = hub_with_account(&dir);
    let mut cfg = GatewayConfig::new(dir.join("hub"), hub.local_addr.to_string());
    cfg.bind_addr = "0.0.0.0".into();
    cfg.port = 0;
    cfg.allowed_origins = vec![ORIGIN.into()];
    let gw = start_gateway(cfg).unwrap();
    let addr = std::net::SocketAddr::new(ip, gw.local_addr.port());
    let mut silent: Vec<TcpStream> = (0..inventia_server::gateway::PRE_AUTH_MAX_PER_IP).map(|_| TcpStream::connect(addr).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(300));
    let mut extra = TcpStream::connect(addr).unwrap();
    assert!(!still_open(&mut extra, Duration::from_secs(3)), "one address held more than PRE_AUTH_MAX_PER_IP connections signing in");
    assert!(still_open(&mut silent[0], Duration::from_millis(300)), "the admitted connections stay until their handshake timeout");
    // Loopback clients are not counted against the LAN address.
    let mut local = TcpStream::connect(("127.0.0.1", gw.local_addr.port())).unwrap();
    assert!(still_open(&mut local, Duration::from_millis(500)), "a loopback client was refused");
    gw.shutdown();
}
