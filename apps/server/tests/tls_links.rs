//! D12 TLS on the node (client -> node) and hub (node -> hub) listeners: handshake + Ping /
//! Hello over loopback with the server's certificate, pin mismatch refused, configured PEM
//! files (Let's Encrypt layout) served by the hub.

use std::path::{Path, PathBuf};
use std::time::Duration;

use inventia_protocol::cloud::{CLOUD_PROTOCOL_VERSION, SyncReplyBody, SyncRequest, SyncRequestBody, SyncResponse};
use inventia_protocol::transport::{self, ClientTls, ConnectError, PinStore, TlsFiles, TlsServer, generate_self_signed};
use inventia_protocol::{ClientRequest, ServerResponse, WIRE_PROTOCOL_VERSION, read_frame, write_frame};
use inventia_server::hub::{HubConfig, start_hub, start_hub_with_tls};
use inventia_server::{ServerConfig, start_node};

const T: Duration = Duration::from_secs(5);

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "inventia-tls-links-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn hub_config(dir: &Path) -> HubConfig {
    HubConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: dir.to_string_lossy().into_owned(),
        hub_name: "TLS Hub".into(),
        registration_open: true,
        session_ttl_days: 30,
        ..HubConfig::default()
    }
}

fn hello(s: &mut transport::NetStream) -> SyncReplyBody {
    let body = SyncRequestBody::Hello {
        protocol_version: CLOUD_PROTOCOL_VERSION,
        node_id: "tls-test-node".into(),
        node_name: "TLS test".into(),
    };
    write_frame(s, &ClientRequest::Sync(SyncRequest { req_id: 1, body })).unwrap();
    loop {
        match read_frame::<_, ServerResponse>(s).expect("hub reply") {
            ServerResponse::Sync(SyncResponse::Reply { req_id: 1, body }) => return body,
            _ => continue,
        }
    }
}

#[test]
fn node_serves_tls_ping_over_loopback_and_refuses_a_changed_certificate() {
    let dir = temp_dir("node");
    let node = start_node(ServerConfig {
        bind_addr: "127.0.0.1".into(),
        port: 0,
        data_dir: Some(dir.join("node").to_string_lossy().into_owned()),
        ..ServerConfig::default()
    })
    .expect("node starts");
    let addr = node.local_addr.to_string();
    let fp = node.node.tls_fingerprint().to_string();
    assert!(dir.join("node").join(transport::SELF_SIGNED_CERT_FILE).is_file(), "self-signed certificate kept in the data dir");

    let pins = PinStore::memory();
    let tls = ClientTls::pinned(pins.clone());
    let mut s = transport::connect_tls(&addr, T, &tls).expect("TLS to the node");
    assert!(s.is_tls());
    write_frame(&mut s, &ClientRequest::Ping).unwrap();
    match read_frame::<_, ServerResponse>(&mut s).unwrap() {
        ServerResponse::Pong { protocol_version, .. } => assert_eq!(protocol_version, WIRE_PROTOCOL_VERSION),
        other => panic!("expected Pong, got {other:?}"),
    }
    assert_eq!(pins.get(&addr).as_deref(), Some(fp.as_str()), "pinned on first use");

    // Loopback plaintext keeps working next to TLS.
    let mut plain = transport::connect(&addr, T, &tls).expect("plain loopback");
    assert!(!plain.is_tls());
    write_frame(&mut plain, &ClientRequest::Ping).unwrap();
    assert!(matches!(read_frame::<_, ServerResponse>(&mut plain).unwrap(), ServerResponse::Pong { .. }));

    pins.set(&addr, &"ab".repeat(32)).unwrap();
    match transport::connect_tls(&addr, T, &tls) {
        Err(ConnectError::PinMismatch { presented, .. }) => assert_eq!(presented, fp),
        Err(e) => panic!("expected a pin mismatch, got {e}"),
        Ok(_) => panic!("a changed certificate must be refused"),
    }
    node.shutdown();
}

#[test]
fn hub_serves_tls_hello_with_a_self_signed_certificate() {
    let dir = temp_dir("hub");
    let hub = start_hub(hub_config(&dir)).expect("hub starts");
    let addr = hub.local_addr.to_string();
    let pins = PinStore::memory();
    let tls = ClientTls::webpki_or_pinned(pins.clone());
    let mut s = transport::connect_tls(&addr, T, &tls).expect("TLS to the hub");
    assert!(matches!(hello(&mut s), SyncReplyBody::Welcome { .. }));
    assert_eq!(pins.get(&addr).as_deref(), Some(hub.tls_fingerprint.as_str()), "self-signed hub pinned on first use");
}

#[test]
fn hub_serves_configured_pem_files_and_refuses_broken_ones() {
    let dir = temp_dir("hub-files");
    let (cert, key) = generate_self_signed(&["hub.example.test"]).unwrap();
    let cert_file = dir.join("fullchain.pem");
    let key_file = dir.join("privkey.pem");
    std::fs::write(&cert_file, cert).unwrap();
    std::fs::write(&key_file, key).unwrap();
    let files = TlsFiles { cert_file: Some(cert_file.clone()), key_file: Some(key_file.clone()) };
    let expected = TlsServer::from_files(&cert_file, &key_file).unwrap().fingerprint().to_string();

    let hub = start_hub_with_tls(hub_config(&dir.join("data")), &files).expect("hub starts with configured files");
    assert_eq!(hub.tls_fingerprint, expected);
    let tls = ClientTls::webpki_or_pinned(PinStore::memory());
    let mut s = transport::connect_tls(&hub.local_addr.to_string(), T, &tls).expect("TLS to the hub");
    assert!(matches!(hello(&mut s), SyncReplyBody::Welcome { .. }));

    let broken = dir.join("broken.pem");
    std::fs::write(&broken, "not a certificate").unwrap();
    let bad = TlsFiles { cert_file: Some(broken), key_file: Some(key_file) };
    assert!(start_hub_with_tls(hub_config(&dir.join("data2")), &bad).is_err(), "unusable TLS files fail the start");
    let half = TlsFiles { cert_file: Some(cert_file), key_file: None };
    assert!(start_hub_with_tls(hub_config(&dir.join("data3")), &half).is_err(), "cert without key fails the start");
}

#[test]
fn tls_files_come_from_file_env_and_flags_and_must_be_paired() {
    use inventia_server::config::{FileConfig, parse_args, resolve};
    let cwd = temp_dir("cfg");
    let no_env = |_: &str| None;
    let args = |a: &[&str]| parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();

    let s = resolve(&args(&["--tls-cert", "c.pem", "--tls-key", "k.pem"]), &no_env, &cwd, None).unwrap();
    assert_eq!(s.tls.cert_file.as_deref(), Some(Path::new("c.pem")));
    assert_eq!(s.node.tls, s.tls, "the node gets the same certificate");

    let env = |k: &str| match k {
        "INVENTIA_TLS_CERT" => Some("env-c.pem".to_string()),
        "INVENTIA_TLS_KEY" => Some("env-k.pem".to_string()),
        _ => None,
    };
    let s = resolve(&args(&[]), &env, &cwd, None).unwrap();
    assert_eq!(s.tls.key_file.as_deref(), Some(Path::new("env-k.pem")));

    assert!(resolve(&args(&["--tls-cert", "c.pem"]), &no_env, &cwd, None).is_err(), "a certificate needs its key");
    assert!(FileConfig::parse_toml("[tls]\ncert_file = \"a.pem\"\n").is_err());
    let f = FileConfig::parse_toml("[tls]\ncert_file = \"a.pem\"\nkey_file = \"b.pem\"\n").unwrap();
    assert_eq!(f.tls.key_file.as_deref(), Some("b.pem"));
}
