//! The browser transport's contract, natively: sign-in handshake on the socket, nothing of the
//! core queue leaves before sign-in, then requests / responses flow through the core link.

use std::cell::RefCell;
use std::rc::Rc;

use std::time::Duration;

use inventia_client_core::rpc::{NetEvent, RpcClientHandle, Transport, TransportLink};
use inventia_protocol::cloud::{CloudRequest, CloudResponse, DocFilter, DocScope, UserInfo};
use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::{ClientRequest, MAX_FRAME_BYTES, ServerResponse, WIRE_PROTOCOL_VERSION, decode_message, encode_message};
use inventia_web::client::{FrameSink, GatewayClient, SessionEvent};
use inventia_web::link::{Inbox, Page, RETRY_AFTER, SocketEvent, WebLink};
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

struct NoTransport;
impl Transport for NoTransport {}

/// The interface's handle and the end a connection drives.
fn core() -> (RpcClientHandle, TransportLink) {
    let mut slot = None;
    let rpc = RpcClientHandle::with_transport(|link| {
        slot = Some(link);
        Box::new(NoTransport)
    });
    (rpc, slot.unwrap())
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
    let (rpc, link) = core();
    let mut c = GatewayClient::new(
        sock.clone(),
        "ws://127.0.0.1:7880/",
        GatewayAuth::Password { email: "a@b.c".into(), password: "pw".into() },
        link,
    );

    // Queued before sign-in: held by the core, never on the socket.
    rpc.send(ClientRequest::Cloud(CloudRequest::ListDocuments { filter: all_docs() }));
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
    assert!(matches!(rpc.try_recv(), Some(NetEvent::Connected { addr }) if addr == "ws://127.0.0.1:7880/"));

    c.flush();
    assert!(matches!(sock.take().as_slice(), [ClientRequest::Cloud(CloudRequest::ListDocuments { .. })]));

    let docs = ServerResponse::Cloud(CloudResponse::Documents { filter: all_docs(), docs: vec![], offline_remotes: vec![] });
    c.on_binary(&frame(&docs));
    assert!(matches!(rpc.try_recv(), Some(NetEvent::Response(ServerResponse::Cloud(CloudResponse::Documents { .. })))));

    c.on_closed("server went away".into());
    assert!(matches!(rpc.try_recv(), Some(NetEvent::Disconnected { reason }) if reason == "server went away"));
    rpc.send(ClientRequest::GetSnapshot);
    c.flush();
    assert!(sock.take().is_empty(), "nothing is sent on a closed connection");
}

#[test]
fn refused_token_closes_the_socket_and_says_forget_it() {
    let sock = FakeSocket::default();
    let mut c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "old".into() }, core().1);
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
    let mut c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "t".into() }, core().1);
    c.on_closed("connection refused".into());
    match c.take_session_events().as_slice() {
        [SessionEvent::Failed { error, token_refused: false }] => assert!(error.contains("connection refused"), "{error}"),
        other => panic!("{other:?}"),
    }

    let sock = FakeSocket::default();
    let mut c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "t".into() }, core().1);
    c.on_open();
    c.on_binary(&[0xff, 0xfe]);
    assert!(matches!(c.take_session_events().as_slice(), [SessionEvent::Failed { .. }]));
    assert!(sock.is_closed());

    let sock = FakeSocket::default();
    let c = GatewayClient::new(sock.clone(), "wss://hub:7880/", GatewayAuth::Token { token: "t".into() }, core().1);
    drop(c);
    assert!(sock.is_closed(), "closing the tab's client closes its socket");
}

// ---------------------------------------------------------------------------------------------
// WebLink: sign-in, reconnect, sign-out
// ---------------------------------------------------------------------------------------------

/// A page with a hand-driven clock; every opened socket is recorded.
#[derive(Clone, Default)]
struct FakePage {
    sockets: Rc<RefCell<Vec<(FakeSocket, Inbox)>>>,
    token: Rc<RefCell<Option<String>>>,
    now: Rc<RefCell<Duration>>,
    wakes: Rc<RefCell<Vec<Duration>>>,
    restarts: Rc<RefCell<u32>>,
}

impl Page for FakePage {
    type Socket = FakeSocket;
    fn open(&mut self, _url: &str) -> Result<(FakeSocket, Inbox), String> {
        let pair = (FakeSocket::default(), Inbox::default());
        self.sockets.borrow_mut().push(pair.clone());
        Ok(pair)
    }
    fn stored_token(&self) -> Option<String> {
        self.token.borrow().clone()
    }
    fn store_token(&mut self, token: &str) {
        *self.token.borrow_mut() = Some(token.into());
    }
    fn forget_token(&mut self) {
        *self.token.borrow_mut() = None;
    }
    fn restart(&self) {
        *self.restarts.borrow_mut() += 1;
    }
    fn wake_after(&self, delay: Duration) {
        self.wakes.borrow_mut().push(delay);
    }
    fn now(&self) -> Duration {
        *self.now.borrow()
    }
}

impl FakePage {
    fn opened(&self) -> usize {
        self.sockets.borrow().len()
    }
    fn last(&self) -> (FakeSocket, Inbox) {
        self.sockets.borrow().last().unwrap().clone()
    }
    /// The server's side of a sign-in on the newest socket, answering with `answer`.
    fn answer_sign_in(&self, link: &mut WebLink<FakePage>, answer: ServerResponse) -> GatewayAuth {
        let (sock, inbox) = self.last();
        inbox.borrow_mut().push_back(SocketEvent::Open);
        link.pump();
        assert!(matches!(sock.take().as_slice(), [ClientRequest::Ping]));
        inbox.borrow_mut().push_back(SocketEvent::Binary(frame(&pong())));
        link.pump();
        let auth = match sock.take().as_slice() {
            [ClientRequest::GatewayAuth(a)] => a.clone(),
            other => panic!("{other:?}"),
        };
        inbox.borrow_mut().push_back(SocketEvent::Binary(frame(&answer)));
        link.pump();
        auth
    }
}

fn signed_in() -> ServerResponse {
    ServerResponse::GatewaySignedIn { token: "tok".into(), user: user() }
}

fn events(rpc: &RpcClientHandle) -> Vec<NetEvent> {
    std::iter::from_fn(|| rpc.try_recv()).collect()
}

#[test]
fn the_form_is_asked_once_and_a_wrong_password_asks_again() {
    let page = FakePage::default();
    let (rpc, mut link) = WebLink::new(page.clone(), "ws://s/");
    link.pump();
    link.pump();
    assert!(matches!(events(&rpc).as_slice(), [NetEvent::SignInRequired { error: None, .. }]), "asked once");
    assert_eq!(page.opened(), 0, "no connection without credentials");

    rpc.gateway_sign_in(GatewayAuth::Password { email: "a@b.c".into(), password: "bad".into() });
    link.pump();
    page.answer_sign_in(&mut link, ServerResponse::Error { message: "Wrong email or password".into() });
    assert!(matches!(events(&rpc).as_slice(), [NetEvent::SignInRequired { error: Some(e), .. }] if e.contains("Wrong")));
    link.pump();
    assert_eq!(page.opened(), 1, "a refused password is not tried again");

    rpc.gateway_sign_in(GatewayAuth::Password { email: "a@b.c".into(), password: "good".into() });
    link.pump();
    page.answer_sign_in(&mut link, signed_in());
    let ev = events(&rpc);
    assert!(ev.iter().any(|e| matches!(e, NetEvent::Connected { .. })) && ev.iter().any(|e| matches!(e, NetEvent::NodeSignedIn { .. })));
    assert_eq!(page.stored_token().as_deref(), Some("tok"));
}

#[test]
fn a_dropped_connection_comes_back_with_the_session_token() {
    let page = FakePage::default();
    *page.token.borrow_mut() = Some("old".into());
    let (rpc, mut link) = WebLink::new(page.clone(), "ws://s/");
    link.pump();
    let auth = page.answer_sign_in(&mut link, signed_in());
    assert!(matches!(auth, GatewayAuth::Token { token } if token == "old"), "a stored token signs in without the form");
    events(&rpc);

    page.last().1.borrow_mut().push_back(SocketEvent::Closed("server restarted".into()));
    link.pump();
    assert!(matches!(events(&rpc).as_slice(), [NetEvent::Disconnected { .. }]));
    assert_eq!(page.opened(), 1, "not hammering the server");
    assert_eq!(*page.wakes.borrow(), [RETRY_AFTER], "an idle page is woken for the next try");
    *page.now.borrow_mut() += RETRY_AFTER;
    link.pump();
    assert_eq!(page.opened(), 2);
    // What the user did meanwhile is sent once the connection is back.
    rpc.send(ClientRequest::Cloud(CloudRequest::ListRemotes));
    let auth = page.answer_sign_in(&mut link, signed_in());
    assert!(matches!(auth, GatewayAuth::Token { token } if token == "tok"));
    assert!(matches!(page.last().0.take().as_slice(), [ClientRequest::Cloud(CloudRequest::ListRemotes)]));
}

#[test]
fn an_expired_token_or_signing_out_forgets_the_session() {
    let page = FakePage::default();
    *page.token.borrow_mut() = Some("old".into());
    let (rpc, mut link) = WebLink::new(page.clone(), "ws://s/");
    link.pump();
    page.answer_sign_in(&mut link, ServerResponse::Error { message: "Session expired".into() });
    assert!(matches!(events(&rpc).as_slice(), [NetEvent::SignInRequired { error: Some(_), .. }]));
    assert_eq!(page.stored_token(), None);

    rpc.gateway_sign_in(GatewayAuth::Password { email: "a@b.c".into(), password: "good".into() });
    link.pump();
    page.answer_sign_in(&mut link, signed_in());
    events(&rpc);
    rpc.gateway_sign_out();
    link.pump();
    assert_eq!(*page.restarts.borrow(), 1, "nothing of the account stays on the page");
    assert!(page.last().0.is_closed());
    assert_eq!(page.stored_token(), None);
    assert!(matches!(events(&rpc).as_slice(), [NetEvent::Disconnected { .. }, NetEvent::SignInRequired { error: None, .. }]));
}
