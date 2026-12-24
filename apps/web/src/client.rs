//! The browser's [`Transport`] for the client core: one gateway WebSocket per tab.
//!
//! [`GatewayClient`] owns one connection: the core [`RpcClientHandle`] the UI talks to, the
//! [`TransportLink`] it drives, the sign-in [`GatewaySession`] and the socket (a [`FrameSink`]).
//! Nothing blocks: the browser socket calls [`GatewayClient::on_open`] / [`on_binary`] /
//! [`on_closed`] from its event handlers, and the UI calls [`GatewayClient::flush`] every frame,
//! which sends what the core queued (`TransportLink::try_next_request`; ordered requests first,
//! the latest preview only while none is unanswered). Responses go through
//! `TransportLink::on_response` (mesh stubs rehydrated, missing meshes requested) and reach the
//! UI as `NetEvent::Response` from [`RpcClientHandle::try_recv`].
//!
//! Generic over the socket so the whole flow runs in native tests (`tests/gateway_client.rs`);
//! the browser socket is `ws::BrowserSocket` (wasm32 only).
//!
//! [`on_binary`]: GatewayClient::on_binary
//! [`on_closed`]: GatewayClient::on_closed

#![forbid(unsafe_code)]

use inventia_client_core::rpc::{NetEvent, RpcClientHandle, Transport, TransportLink};
use inventia_protocol::ServerResponse;
use inventia_protocol::cloud::UserInfo;
use inventia_protocol::gateway::GatewayAuth;

use crate::wire::{GatewaySession, Phase, Step, decode_response, encode_request};

/// The socket side of a connection: sends one binary message, closes.
pub trait FrameSink {
    fn send_frame(&mut self, bytes: &[u8]) -> Result<(), String>;
    fn close(&mut self);
}

/// The core's handle owns this; the socket itself belongs to the [`GatewayClient`] (browser
/// sockets are not `Send`), which closes it when dropped.
struct WebTransport;
impl Transport for WebTransport {}

/// Sign-in outcome for the UI (taken with [`GatewayClient::take_session_events`]).
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEvent {
    /// Keep `token` for this tab (and optionally the browser) to resume without the password.
    SignedIn { token: String, user: UserInfo },
    /// The connection ended before or during sign-in; `token_refused` = forget the stored token.
    Failed { error: String, token_refused: bool },
}

pub struct GatewayClient<S: FrameSink> {
    rpc: RpcClientHandle,
    link: TransportLink,
    session: GatewaySession,
    sink: S,
    url: String,
    events: Vec<SessionEvent>,
    closed: bool,
}

impl<S: FrameSink> GatewayClient<S> {
    /// A connection over `sink` (opening) to the gateway at `url`, signing in with `auth`.
    pub fn new(sink: S, url: impl Into<String>, auth: GatewayAuth) -> Self {
        let mut slot = None;
        let rpc = RpcClientHandle::with_transport(|link| {
            slot = Some(link);
            Box::new(WebTransport)
        });
        let link = slot.expect("with_transport calls its builder");
        Self { rpc, link, session: GatewaySession::new(auth), sink, url: url.into(), events: Vec::new(), closed: false }
    }

    /// What the UI sends requests through and reads `NetEvent`s from.
    pub fn rpc(&self) -> &RpcClientHandle {
        &self.rpc
    }

    pub fn phase(&self) -> &Phase {
        self.session.phase()
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn take_session_events(&mut self) -> Vec<SessionEvent> {
        std::mem::take(&mut self.events)
    }

    /// The socket opened.
    pub fn on_open(&mut self) {
        let step = self.session.on_open();
        self.apply(step);
    }

    /// One binary message.
    pub fn on_binary(&mut self, bytes: &[u8]) {
        let step = match decode_response(bytes) {
            Ok(resp) => self.session.on_message(resp),
            Err(e) => self.session.on_garbage(e.to_string()),
        };
        self.apply(step);
    }

    /// A text message: the gateway never sends one.
    pub fn on_text(&mut self) {
        let step = self.session.on_garbage("text message".into());
        self.apply(step);
    }

    /// The socket closed or failed.
    pub fn on_closed(&mut self, reason: String) {
        if self.closed {
            return;
        }
        self.closed = true;
        let was_signed_in = self.session.is_signed_in();
        self.session.on_close(reason.clone());
        if was_signed_in {
            self.link.on_link_lost(reason);
        } else if let Phase::Ended { error: Some(error) } = self.session.phase() {
            self.events.push(SessionEvent::Failed { error: error.clone(), token_refused: false });
        }
    }

    /// Sends everything the core queued (signed in only). Call once per UI frame and after
    /// `rpc().send(..)`.
    pub fn flush(&mut self) {
        if !self.session.is_signed_in() || self.closed {
            return;
        }
        while let Some(req) = self.link.try_next_request() {
            match encode_request(&req) {
                Ok(bytes) => {
                    if let Err(e) = self.sink.send_frame(&bytes) {
                        self.close_with(format!("send failed: {e}"));
                        return;
                    }
                }
                Err(e) => {
                    // Too large to send (never seen in practice): tell the UI like a server error.
                    self.link.emit(NetEvent::Response(ServerResponse::Error { message: format!("Request not sent: {e}") }));
                }
            }
        }
    }

    /// Sign out of this tab: close the socket (the hub session stays valid until it expires; the
    /// gateway refuses `Logout`).
    pub fn sign_out(&mut self) {
        self.session.sign_out();
        if !self.closed {
            self.closed = true;
            self.sink.close();
        }
    }

    fn apply(&mut self, step: Step) {
        match step {
            Step::Nothing => {}
            Step::Send(req) => match encode_request(&req) {
                Ok(bytes) => {
                    if let Err(e) = self.sink.send_frame(&bytes) {
                        self.close_with(format!("send failed: {e}"));
                    }
                }
                Err(e) => self.close_with(e.to_string()),
            },
            Step::SignedIn { token, user } => {
                self.events.push(SessionEvent::SignedIn { token, user });
                // Fresh node registration: the core resets its mesh ledger and reports Connected.
                self.link.on_connected(&self.url);
            }
            Step::Forward(resp) => self.link.on_response(resp),
            Step::Fail { error, token_refused } => {
                self.events.push(SessionEvent::Failed { error, token_refused });
                self.closed = true;
                self.sink.close();
            }
        }
    }

    fn close_with(&mut self, reason: String) {
        self.sink.close();
        self.on_closed(reason);
    }
}

impl<S: FrameSink> Drop for GatewayClient<S> {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            self.sink.close();
        }
    }
}
