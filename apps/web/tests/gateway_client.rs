//! The browser transport's contract, natively: sign-in handshake on the socket, nothing of the
//! core queue leaves before sign-in, then requests / responses flow through the core link.

use std::cell::RefCell;
use std::rc::Rc;

use inventia_client_core::rpc::NetEvent;
use inventia_protocol::cloud::{CloudRequest, CloudResponse, DocFilter, DocScope, UserInfo};
use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::{ClientRequest, MAX_FRAME_BYTES, ServerResponse, WIRE_PROTOCOL_VERSION, decode_message, encode_message};
use inventia_web::client::{FrameSink, GatewayClient, SessionEvent};
use inventia_web::wire::Phase;

#[derive(Clone, Default)]
struct FakeSocket {
    sent: Rc<RefCell<Vec<Vec<u8>>>>,
    closed: Rc<RefCell<bool>>,
}

impl FrameSink for FakeSocket {
    fn send_frame(&mut self, bytes: &[u8]) -> Result<(), String> {
        if *self.closed.borrow() {
            return Err("closed".into());
        }
        self.sent.borrow_mut().push(bytes.to_vec());
        Ok(())
    }
    fn close(&mut self) {
        *self.closed.borrow_mut() = true;
    }
}

impl FakeSocket {
    fn take(&self) -> Vec<ClientRequest> {
        self.sent
            .borrow_mut()
            .drain(..)
            .map(|b| decode_message(&b, MAX_FRAME_BYTES).expect("one bincode request per message"))
            .collect()
    }
    fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }
}

fn frame(resp: &ServerResponse) -> Vec<u8> {
    encode_message(resp).unwrap()
}

fn pong() -> ServerResponse {
    ServerResponse::Pong { kernel_version: "k".into(), protocol_version: WIRE_PROTOCOL_VERSION }
}

fn user() -> UserInfo {
    UserInfo { user_id: "u1".into(), email: "a@b.c".into(), display_name: "A".into(), ..Default::default() }
}

fn all_docs() -> DocFilter {
    DocFilter { scope: DocScope::All, search: String::new(), remote_id: None }
}

#[test]
fn tab_signs_in_then_core_requests_and_responses_flow() {
    let sock = FakeSocket::default();
    let mut c = GatewayClient::new(
        sock.clone(),
        "ws://127.0.0.1:7880/",
        GatewayAuth::Password { email: "a@b.c".into(), password: "pw".into() },
    );

    // Queued before sign-in: held by the core, never on the socket.
    c.rpc().send(ClientRequest::Cloud(CloudRequest::ListDocuments { filter: all_docs() }));
    c.flush();
    assert!(sock.take().is_empty());

    c.on_open();
    assert!(matches!(sock.take().as_slice(), [ClientRequest::Ping]));
    c.flush();
    assert!(sock.take().is_empty(), "still signing in");

    c.on_binary(&frame(&pong()));
    match sock.take().as_slice() {
        [ClientRequest::GatewayAuth(GatewayAuth::Password { email, .. })] => assert_eq!(email, "a@b.c"),
        other => panic!("{other:?}"),
    }

    c.on_binary(&frame(&ServerResponse::GatewaySignedIn { token: "tok".into(), user: user() }));
    assert_eq!(c.take_session_events(), vec![SessionEvent::SignedIn { token: "tok".into(), user: user() }]);
    assert!(matches!(c.phase(), Phase::SignedIn { .. }));
    assert!(matches!(c.rpc().try_recv(), Some(NetEvent::Connected { addr }) if addr == "ws://127.0.0.1:7880/"));

    c.flush();
    assert!(matches!(sock.take().as_slice(), [ClientRequest::Cloud(CloudRequest::ListDocuments { .. })]));

    let docs = ServerResponse::Cloud(CloudResponse::Documents { filter: all_docs(), docs: vec![], offline_remotes: vec![] });
    c.on_binary(&frame(&docs));
    assert!(matches!(c.rpc().try_recv(), Some(NetEvent::Response(ServerResponse::Cloud(CloudResponse::Documents { .. })))));

    c.on_closed("server went away".into());
    assert!(matches!(c.rpc().try_recv(), Some(NetEvent::Disconnected { reason }) if reason == "server went away"));
    c.rpc().send(ClientRequest::GetSnapshot);
    c.flush();
    assert!(sock.take().is_empty(), "nothing is sent on a closed connection");
}

#[test]
fn refused_token_closes_the_socket_and_says_forget_it() {
    let sock = FakeSocket::default();
    let mut c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "old".into() });
    c.on_open();
    c.on_binary(&frame(&pong()));
    c.on_binary(&frame(&ServerResponse::Error { message: "Session expired".into() }));
    assert_eq!(c.take_session_events(), vec![SessionEvent::Failed { error: "Session expired".into(), token_refused: true }]);
    assert!(sock.is_closed());
    // The browser's close event afterwards adds nothing.
    c.on_closed("1000".into());
    assert!(c.take_session_events().is_empty());
}

#[test]
fn unreachable_gateway_bad_frames_and_drop_close_the_socket() {
    let sock = FakeSocket::default();
    let mut c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "t".into() });
    c.on_closed("connection refused".into());
    match c.take_session_events().as_slice() {
        [SessionEvent::Failed { error, token_refused: false }] => assert!(error.contains("connection refused"), "{error}"),
        other => panic!("{other:?}"),
    }

    let sock = FakeSocket::default();
    let mut c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "t".into() });
    c.on_open();
    c.on_binary(&[0xff, 0xfe]);
    assert!(matches!(c.take_session_events().as_slice(), [SessionEvent::Failed { .. }]));
    assert!(sock.is_closed());

    let sock = FakeSocket::default();
    let c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "t".into() });
    drop(c);
    assert!(sock.is_closed(), "closing the tab's client closes its socket");
}
