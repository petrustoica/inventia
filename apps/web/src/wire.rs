//! Gateway wire format and per-connection sign-in state machine (platform-neutral, unit-tested
//! natively).
//!
//! One WebSocket **binary** message = one bincode `ClientRequest` (to the gateway) or
//! `ServerResponse` (from it), no length prefix (`inventia_protocol::{encode_message,
//! decode_message}`, D13). Each connection (= each browser tab) starts with:
//! 1. `Ping` -> `Pong { protocol_version }`: a gateway built with another
//!    [`WIRE_PROTOCOL_VERSION`] is refused (bincode enums are positional);
//! 2. `GatewayAuth(Password | Token)` -> `GatewaySignedIn { token, user }` or `Error`;
//! 3. then the normal node traffic, which goes through the client core's `TransportLink`.
//!
//! [`GatewaySession`] tracks steps 1-2 and decides what each incoming message means; the
//! password is dropped as soon as it was sent.

#![forbid(unsafe_code)]

use inventia_protocol::cloud::UserInfo;
use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::{ClientRequest, MAX_FRAME_BYTES, ProtocolError, ServerResponse, WIRE_PROTOCOL_VERSION, decode_message, encode_message};

/// One request as the payload of one binary WebSocket message.
pub fn encode_request(req: &ClientRequest) -> Result<Vec<u8>, ProtocolError> {
    encode_message(req)
}

/// One binary WebSocket message from the gateway (at most `MAX_FRAME_BYTES`).
pub fn decode_response(bytes: &[u8]) -> Result<ServerResponse, ProtocolError> {
    decode_message(bytes, MAX_FRAME_BYTES)
}

/// Where a connection's sign-in stands.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// Socket opening; credentials held.
    Connecting,
    /// `Ping` sent, waiting for `Pong`.
    CheckingVersion,
    /// `GatewayAuth` sent, waiting for `GatewaySignedIn`.
    SigningIn,
    /// The hub accepted the account: node traffic flows.
    SignedIn { user: UserInfo },
    /// The connection ended (refused, version mismatch, closed); `error` says why.
    Ended { error: Option<String> },
}

/// What the connection must do with one event.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // ServerResponse is moved once per message
pub enum Step {
    /// Nothing to do.
    Nothing,
    /// Send this handshake request on the socket now (not through the core link).
    Send(ClientRequest),
    /// Sign-in done: keep `token` for this tab; the core link may start sending.
    SignedIn { token: String, user: UserInfo },
    /// Normal traffic: hand it to the core link (`TransportLink::on_response`).
    Forward(ServerResponse),
    /// Close the socket; the sign-in screen shows `error`. `token_refused` = the stored token
    /// no longer works (forget it).
    Fail { error: String, token_refused: bool },
}

/// Sign-in state of one gateway connection.
#[derive(Debug)]
pub struct GatewaySession {
    phase: Phase,
    auth: Option<GatewayAuth>,
    used_token: bool,
}

impl GatewaySession {
    /// A connection that will sign in with `auth` once the socket is open.
    pub fn new(auth: GatewayAuth) -> Self {
        let used_token = matches!(auth, GatewayAuth::Token { .. });
        Self { phase: Phase::Connecting, auth: Some(auth), used_token }
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn is_signed_in(&self) -> bool {
        matches!(self.phase, Phase::SignedIn { .. })
    }

    pub fn is_ended(&self) -> bool {
        matches!(self.phase, Phase::Ended { .. })
    }

    /// The socket opened: probe the version first.
    pub fn on_open(&mut self) -> Step {
        match self.phase {
            Phase::Connecting => {
                self.phase = Phase::CheckingVersion;
                Step::Send(ClientRequest::Ping)
            }
            _ => Step::Nothing,
        }
    }

    /// One decoded message from the gateway.
    pub fn on_message(&mut self, resp: ServerResponse) -> Step {
        match &self.phase {
            Phase::CheckingVersion => match resp {
                ServerResponse::Pong { protocol_version, .. } if protocol_version == WIRE_PROTOCOL_VERSION => {
                    match self.auth.take() {
                        Some(auth) => {
                            self.phase = Phase::SigningIn;
                            Step::Send(ClientRequest::GatewayAuth(auth))
                        }
                        None => self.fail("No credentials to sign in with".into(), false),
                    }
                }
                ServerResponse::Pong { protocol_version, .. } => self.fail(
                    format!(
                        "The server speaks wire protocol {protocol_version}, this app {WIRE_PROTOCOL_VERSION}: reload the page (or update the server)"
                    ),
                    false,
                ),
                ServerResponse::Error { message } => self.fail(message, false),
                other => self.fail(format!("Unexpected reply to the version check: {}", response_name(&other)), false),
            },
            Phase::SigningIn => match resp {
                ServerResponse::GatewaySignedIn { token, user } => {
                    self.phase = Phase::SignedIn { user: user.clone() };
                    Step::SignedIn { token, user }
                }
                ServerResponse::Error { message } => {
                    let token_refused = self.used_token;
                    self.fail(message, token_refused)
                }
                other => self.fail(format!("Unexpected reply to the sign-in: {}", response_name(&other)), false),
            },
            Phase::SignedIn { .. } => Step::Forward(resp),
            Phase::Connecting | Phase::Ended { .. } => Step::Nothing,
        }
    }

    /// A message that is not a valid response (text frame, bad bincode): the connection is
    /// unusable.
    pub fn on_garbage(&mut self, why: String) -> Step {
        if self.is_ended() {
            return Step::Nothing;
        }
        self.fail(format!("Bad message from the server: {why}"), false)
    }

    /// The socket closed (by either side). Keeps an earlier error.
    pub fn on_close(&mut self, reason: String) {
        if self.is_ended() {
            return;
        }
        self.auth = None;
        let error = match self.phase {
            Phase::SignedIn { .. } => format!("Connection lost: {reason}"),
            _ => format!("Could not reach the server: {reason}"),
        };
        self.phase = Phase::Ended { error: Some(error) };
    }

    /// The user signed out.
    pub fn sign_out(&mut self) {
        self.auth = None;
        self.phase = Phase::Ended { error: None };
    }

    fn fail(&mut self, error: String, token_refused: bool) -> Step {
        self.auth = None;
        self.phase = Phase::Ended { error: Some(error.clone()) };
        Step::Fail { error, token_refused }
    }
}

fn response_name(r: &ServerResponse) -> &'static str {
    match r {
        ServerResponse::Pong { .. } => "Pong",
        ServerResponse::Snapshot(_) => "Snapshot",
        ServerResponse::GatewaySignedIn { .. } => "GatewaySignedIn",
        ServerResponse::Error { .. } => "Error",
        ServerResponse::Cloud(_) => "Cloud",
        _ => "another message",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user() -> UserInfo {
        UserInfo { user_id: "u1".into(), email: "a@b.c".into(), display_name: "A".into(), ..Default::default() }
    }

    fn pong(v: u32) -> ServerResponse {
        ServerResponse::Pong { kernel_version: "test".into(), protocol_version: v }
    }

    #[test]
    fn frames_round_trip_without_length_prefix() {
        let req = ClientRequest::GatewayAuth(GatewayAuth::Password { email: "a@b.c".into(), password: "pw".into() });
        let bytes = encode_request(&req).unwrap();
        // Exactly the bincode body (the WebSocket message carries the length).
        assert_eq!(bytes, inventia_protocol::encode_message(&req).unwrap());
        let back: ClientRequest = inventia_protocol::decode_message(&bytes, MAX_FRAME_BYTES).unwrap();
        assert!(matches!(back, ClientRequest::GatewayAuth(GatewayAuth::Password { email, .. }) if email == "a@b.c"));

        let resp = ServerResponse::GatewaySignedIn { token: "t".into(), user: user() };
        let bytes = inventia_protocol::encode_message(&resp).unwrap();
        match decode_response(&bytes).unwrap() {
            ServerResponse::GatewaySignedIn { token, user: u } => {
                assert_eq!(token, "t");
                assert_eq!(u, user());
            }
            other => panic!("{other:?}"),
        }
        assert!(decode_response(&[0xff, 0xff, 0xff]).is_err(), "garbage is an error, not a panic");
    }

    #[test]
    fn password_sign_in_runs_ping_then_auth_and_forwards_afterwards() {
        let mut s = GatewaySession::new(GatewayAuth::Password { email: "a@b.c".into(), password: "pw".into() });
        assert_eq!(s.phase(), &Phase::Connecting);
        // Nothing is forwarded before the socket is open.
        assert!(matches!(s.on_message(pong(WIRE_PROTOCOL_VERSION)), Step::Nothing));
        assert!(matches!(s.on_open(), Step::Send(ClientRequest::Ping)));
        assert_eq!(s.phase(), &Phase::CheckingVersion);
        match s.on_message(pong(WIRE_PROTOCOL_VERSION)) {
            Step::Send(ClientRequest::GatewayAuth(GatewayAuth::Password { email, password })) => {
                assert_eq!((email.as_str(), password.as_str()), ("a@b.c", "pw"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(s.phase(), &Phase::SigningIn);
        match s.on_message(ServerResponse::GatewaySignedIn { token: "tok".into(), user: user() }) {
            Step::SignedIn { token, user: u } => {
                assert_eq!(token, "tok");
                assert_eq!(u.email, "a@b.c");
            }
            other => panic!("{other:?}"),
        }
        assert!(s.is_signed_in());
        assert!(matches!(s.on_message(ServerResponse::Error { message: "x".into() }), Step::Forward(_)));
        s.on_close("closed".into());
        assert!(matches!(s.phase(), Phase::Ended { error: Some(e) } if e.contains("Connection lost")));
    }

    #[test]
    fn version_mismatch_and_refusals_end_the_connection() {
        let mut s = GatewaySession::new(GatewayAuth::Password { email: "a".into(), password: "b".into() });
        s.on_open();
        match s.on_message(pong(WIRE_PROTOCOL_VERSION + 1)) {
            Step::Fail { error, token_refused } => {
                assert!(error.contains("wire protocol"), "{error}");
                assert!(!token_refused);
            }
            other => panic!("{other:?}"),
        }
        assert!(s.is_ended());
        // A close after the failure keeps the failure's message.
        s.on_close("bye".into());
        assert!(matches!(s.phase(), Phase::Ended { error: Some(e) } if e.contains("wire protocol")));

        // Wrong password: the hub's message, the (password) credentials are not a stored token.
        let mut s = GatewaySession::new(GatewayAuth::Password { email: "a".into(), password: "b".into() });
        s.on_open();
        s.on_message(pong(WIRE_PROTOCOL_VERSION));
        match s.on_message(ServerResponse::Error { message: "Invalid email or password".into() }) {
            Step::Fail { error, token_refused } => {
                assert_eq!(error, "Invalid email or password");
                assert!(!token_refused);
            }
            other => panic!("{other:?}"),
        }

        // Expired token: the app must forget it.
        let mut s = GatewaySession::new(GatewayAuth::Token { token: "old".into() });
        s.on_open();
        assert!(matches!(s.on_message(pong(WIRE_PROTOCOL_VERSION)), Step::Send(ClientRequest::GatewayAuth(GatewayAuth::Token { .. }))));
        assert!(matches!(
            s.on_message(ServerResponse::Error { message: "Session expired".into() }),
            Step::Fail { token_refused: true, .. }
        ));

        // A socket that never opens.
        let mut s = GatewaySession::new(GatewayAuth::Token { token: "t".into() });
        s.on_close("refused".into());
        assert!(matches!(s.phase(), Phase::Ended { error: Some(e) } if e.contains("Could not reach")));
        assert!(matches!(s.on_open(), Step::Nothing));
    }

    #[test]
    fn unexpected_handshake_replies_and_garbage_fail_closed() {
        let mut s = GatewaySession::new(GatewayAuth::Token { token: "t".into() });
        s.on_open();
        assert!(matches!(s.on_message(ServerResponse::Meshes { meshes: vec![] }), Step::Fail { .. }));
        let mut s = GatewaySession::new(GatewayAuth::Token { token: "t".into() });
        s.on_open();
        s.on_message(pong(WIRE_PROTOCOL_VERSION));
        assert!(matches!(s.on_garbage("text frame".into()), Step::Fail { .. }));
        assert!(s.is_ended());
        let mut s = GatewaySession::new(GatewayAuth::Token { token: "t".into() });
        s.sign_out();
        assert_eq!(s.phase(), &Phase::Ended { error: None });
    }
}
