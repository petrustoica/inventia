//! D12 transport: TLS handshake + Ping over loopback, TOFU pins, plaintext policy, framing
//! limits and reader / writer split over TLS.

use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use inventia_protocol::transport::{
    self, AcceptError, ClientTls, ConnectError, NetStream, PIN_MISMATCH_PREFIX, PinStore, TlsServer, generate_self_signed,
};
use inventia_protocol::{
    ClientRequest, PRE_AUTH_MAX_FRAME_BYTES, ProtocolError, ServerResponse, read_frame, read_frame_limited, write_frame,
};

const T: Duration = Duration::from_secs(5);

fn test_server() -> TlsServer {
    let (cert, key) = generate_self_signed(&["localhost"]).expect("generate");
    TlsServer::from_pem(cert.as_bytes(), key.as_bytes(), "test").expect("server identity")
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "inventia-tls-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Ping server using the default accept policy; answers every Ping with a Pong. Reports
/// whether each accepted connection was TLS.
fn spawn_ping_server(server: TlsServer) -> (String, std::sync::mpsc::Receiver<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for tcp in listener.incoming() {
            let Ok(tcp) = tcp else { continue };
            let server = server.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                let Ok(mut s) = transport::accept(tcp, &server) else { return };
                let _ = tx.send(s.is_tls());
                while let Ok(req) = read_frame::<_, ClientRequest>(&mut s) {
                    if matches!(req, ClientRequest::Ping) {
                        let pong = ServerResponse::Pong { kernel_version: "test".into(), protocol_version: 1 };
                        if write_frame(&mut s, &pong).is_err() {
                            break;
                        }
                    }
                }
            });
        }
    });
    (addr, rx)
}

fn ping(s: &mut NetStream) {
    write_frame(s, &ClientRequest::Ping).expect("write ping");
    match read_frame::<_, ServerResponse>(s).expect("read pong") {
        ServerResponse::Pong { kernel_version, .. } => assert_eq!(kernel_version, "test"),
        other => panic!("expected Pong, got {other:?}"),
    }
}

#[test]
fn tls_handshake_and_ping_over_loopback_pins_the_certificate() {
    let server = test_server();
    let fp = server.fingerprint().to_string();
    let (addr, accepted) = spawn_ping_server(server);
    let pins = PinStore::memory();
    let tls = ClientTls::pinned(pins.clone());

    let mut s = transport::connect_tls(&addr, T, &tls).expect("TLS connect");
    assert!(s.is_tls());
    assert_eq!(s.peer_fingerprint(), Some(fp.as_str()));
    ping(&mut s);
    assert!(accepted.recv_timeout(T).unwrap(), "server side ran TLS");
    assert_eq!(pins.get(&addr).as_deref(), Some(fp.as_str()), "first use pins the certificate");

    // Second connection: same certificate, pin matches.
    let mut s2 = transport::connect_tls(&addr, T, &tls).expect("TLS reconnect");
    ping(&mut s2);
}

#[test]
fn pin_mismatch_is_refused_loudly_and_pin_kept() {
    let first = test_server();
    let replaced = test_server();
    let (addr, _accepted) = spawn_ping_server(replaced.clone());
    let pins = PinStore::memory();
    pins.set(&addr, first.fingerprint()).unwrap();
    let tls = ClientTls::pinned(pins.clone());

    match transport::connect_tls(&addr, T, &tls) {
        Err(ConnectError::PinMismatch { pinned, presented, .. }) => {
            assert_eq!(pinned, first.fingerprint());
            assert_eq!(presented, replaced.fingerprint());
        }
        Err(e) => panic!("expected a pin mismatch, got {e}"),
        Ok(_) => panic!("a changed certificate must be refused"),
    }
    let msg = transport::connect_tls(&addr, T, &tls).err().expect("refused again").to_string();
    assert!(msg.starts_with(PIN_MISMATCH_PREFIX), "{msg}");
    assert_eq!(pins.get(&addr).as_deref(), Some(first.fingerprint()), "the old pin is never replaced silently");
}

#[test]
fn webpki_or_pinned_falls_back_to_tofu_for_self_signed_hubs() {
    let server = test_server();
    let fp = server.fingerprint().to_string();
    let (addr, _accepted) = spawn_ping_server(server);
    let pins = PinStore::memory();
    let tls = ClientTls::webpki_or_pinned(pins.clone());
    let mut s = transport::connect_tls(&addr, T, &tls).expect("TLS connect");
    ping(&mut s);
    assert_eq!(pins.get(&addr).as_deref(), Some(fp.as_str()));

    pins.set(&addr, &"0".repeat(64)).unwrap();
    assert!(matches!(transport::connect_tls(&addr, T, &tls), Err(ConnectError::PinMismatch { .. })));
}

#[test]
fn loopback_plaintext_is_accepted_and_connect_uses_it() {
    let (addr, accepted) = spawn_ping_server(test_server());
    let tls = ClientTls::pinned(PinStore::memory());
    let mut s = transport::connect(&addr, T, &tls).expect("connect");
    assert!(!s.is_tls(), "loopback links stay plaintext");
    ping(&mut s);
    assert!(!accepted.recv_timeout(T).unwrap());
}

#[test]
fn plaintext_is_refused_when_tls_is_required() {
    let server = test_server();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let h = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        matches!(transport::accept_with(tcp, &server, true), Err(AcceptError::PlaintextRefused(_)))
    });
    let mut c = TcpStream::connect(addr).unwrap();
    // The refusal can come before the whole frame is sent.
    let _ = write_frame(&mut c, &ClientRequest::Ping);
    assert!(h.join().unwrap(), "a non-loopback plaintext peer is refused");
    assert!(transport::requires_tls(&"192.168.1.20:7878".parse().unwrap()));
    assert!(transport::requires_tls(&"[2001:db8::1]:7878".parse().unwrap()));
    assert!(!transport::requires_tls(&"127.0.0.1:7878".parse().unwrap()));
    assert!(!transport::requires_tls(&"[::1]:7878".parse().unwrap()));
    assert!(!transport::requires_tls(&"[::ffff:127.0.0.1]:7878".parse().unwrap()));
}

#[test]
fn pre_auth_cap_and_large_frames_work_over_tls_with_split_halves() {
    let server = test_server();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let srv = thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let mut s = transport::accept(tcp, &server).expect("accept");
        // Small frame passes the pre-auth cap.
        let first: Vec<u8> = read_frame_limited(&mut s, PRE_AUTH_MAX_FRAME_BYTES).expect("small frame");
        assert_eq!(first.len(), 100);
        // Echo big frames from a separate writer clone while this thread keeps reading.
        let mut w = s.try_clone().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let writer = thread::spawn(move || {
            for m in rx {
                write_frame(&mut w, &m).unwrap();
            }
        });
        for _ in 0..3 {
            let m: Vec<u8> = read_frame(&mut s).expect("big frame");
            tx.send(m).unwrap();
        }
        // A header above the pre-auth cap is refused before the payload is read.
        let r: Result<Vec<u8>, _> = read_frame_limited(&mut s, PRE_AUTH_MAX_FRAME_BYTES);
        drop(tx);
        writer.join().unwrap();
        matches!(r, Err(ProtocolError::FrameTooLarge(_)))
    });

    let tls = ClientTls::pinned(PinStore::memory());
    let mut c = transport::connect_tls(&addr, T, &tls).expect("connect");
    write_frame(&mut c, &vec![7u8; 100]).unwrap();
    let mut reader = c.try_clone().unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let sender = {
        let big = big.clone();
        let mut w = c.try_clone().unwrap();
        thread::spawn(move || {
            for _ in 0..3 {
                write_frame(&mut w, &big).unwrap();
            }
        })
    };
    for _ in 0..3 {
        let echoed: Vec<u8> = read_frame(&mut reader).expect("echo");
        assert_eq!(echoed, big);
    }
    sender.join().unwrap();
    let _ = write_frame(&mut c, &vec![1u8; PRE_AUTH_MAX_FRAME_BYTES + 1]);
    assert!(srv.join().unwrap(), "oversized pre-auth header refused over TLS");
}

#[test]
fn pin_store_and_self_signed_identity_persist() {
    let dir = temp_dir("persist");
    let a = TlsServer::self_signed_in(&dir, &["localhost"]).expect("generate");
    let b = TlsServer::self_signed_in(&dir, &["localhost"]).expect("reload");
    assert_eq!(a.fingerprint(), b.fingerprint(), "the self-signed certificate is kept");
    assert_eq!(a.fingerprint().len(), 64);

    let file = dir.join("pins.json");
    let pins = PinStore::open(&file).unwrap();
    pins.set("Hub.Example:7979", a.fingerprint()).unwrap();
    let again = PinStore::open(&file).unwrap();
    assert_eq!(again.get("hub.example:7979").as_deref(), Some(a.fingerprint()));
    assert!(again.remove("hub.example:7979").unwrap());
    assert_eq!(PinStore::open(&file).unwrap().get("hub.example:7979"), None);

    std::fs::write(&file, b"not json").unwrap();
    assert!(PinStore::open(&file).is_err(), "a corrupt pin file is an error, never an empty store");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A peer that connects and never sends a byte must not hold the accepting thread
/// forever (the caller set no read timeout): `accept` gives up after `HANDSHAKE_TIMEOUT`.
#[test]
fn accept_gives_up_on_a_silent_peer() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _silent = TcpStream::connect(addr).unwrap();
    let (tcp, _) = listener.accept().unwrap();
    assert_eq!(tcp.read_timeout().unwrap(), None, "the caller set no timeout");
    let server = test_server();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let r = transport::accept(tcp, &server);
        let _ = tx.send(r.map(|_| ()).map_err(|e| e.to_string()));
    });
    let r = rx
        .recv_timeout(transport::HANDSHAKE_TIMEOUT + Duration::from_secs(5))
        .expect("accept must return for a silent peer instead of blocking forever");
    assert!(r.is_err(), "a silent peer is not a connection: {r:?}");
}
