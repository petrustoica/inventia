//! Keeps the interface connected to the gateway: opens the socket when there are credentials,
//! asks for a sign-in when there are none, and reconnects with the session token after a
//! dropped connection. [`WebLink::pump`] is called on every event of the page; nothing blocks.
//!
//! It drives the same sign-in the desktop has for a node on another computer
//! (`NetEvent::SignInRequired` -> form -> `RpcClientHandle::gateway_sign_in`).

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use inventia_client_core::rpc::{NetEvent, RpcClientHandle, Transport, TransportLink};
use inventia_protocol::gateway::GatewayAuth;

use crate::client::{FrameSink, GatewayClient, SessionEvent};

/// Wait before trying again after a lost or failed connection.
pub const RETRY_AFTER: Duration = Duration::from_secs(2);

/// What a socket reports, in order.
pub enum SocketEvent {
    Open,
    Binary(Vec<u8>),
    Text,
    Closed(String),
}

pub type Inbox = Rc<RefCell<VecDeque<SocketEvent>>>;

/// The page around the connection: sockets, the stored session token and the clock.
pub trait Page {
    type Socket: FrameSink;
    /// Opens `url`; events go to the inbox.
    fn open(&mut self, url: &str) -> Result<(Self::Socket, Inbox), String>;
    fn stored_token(&self) -> Option<String>;
    fn store_token(&mut self, token: &str);
    fn forget_token(&mut self);
    /// Starts over with an empty page (after a sign-out: nothing of the account stays visible).
    fn restart(&self);
    /// Have [`WebLink::pump`] called again after `delay` (an idle page gets no events).
    fn wake_after(&self, delay: Duration);
    /// Time since any fixed moment.
    fn now(&self) -> Duration;
}

struct WebTransport;
impl Transport for WebTransport {}

pub struct WebLink<P: Page> {
    page: P,
    url: String,
    link: TransportLink,
    conn: Option<(GatewayClient<P::Socket>, Inbox)>,
    retry_at: Option<Duration>,
    /// The sign-in form is open: do not ask again on every call.
    asked: bool,
    /// Signing in with a password right now (a failure goes back to the form).
    with_password: bool,
}

impl<P: Page> WebLink<P> {
    /// The interface's handle and the connection behind it. A stored token signs in at once.
    pub fn new(page: P, url: impl Into<String>) -> (RpcClientHandle, Self) {
        let mut slot = None;
        let rpc = RpcClientHandle::with_transport(|link| {
            slot = Some(link);
            Box::new(WebTransport)
        });
        let link = slot.expect("with_transport calls its builder");
        link.set_gateway_auth(page.stored_token().map(|token| GatewayAuth::Token { token }));
        (rpc, Self { page, url: url.into(), link, conn: None, retry_at: None, asked: false, with_password: false })
    }

    /// Moves everything that can move: socket events in, queued requests out.
    pub fn pump(&mut self) {
        self.receive();
        // Signed out by the interface (`RpcClientHandle::gateway_sign_out`).
        if self.link.take_sign_out() {
            self.conn = None;
            self.retry_at = None;
            self.asked = false;
            self.page.forget_token();
            self.link.on_link_lost("Signed out".into());
            self.page.restart();
        }
        if self.conn.is_none() {
            self.connect();
        }
        if let Some((client, _)) = &mut self.conn {
            client.flush();
        }
    }

    fn receive(&mut self) {
        let Some((client, inbox)) = &mut self.conn else { return };
        let events: Vec<SocketEvent> = inbox.borrow_mut().drain(..).collect();
        for ev in events {
            match ev {
                SocketEvent::Open => client.on_open(),
                SocketEvent::Binary(bytes) => client.on_binary(&bytes),
                SocketEvent::Text => client.on_text(),
                SocketEvent::Closed(reason) => client.on_closed(reason),
            }
        }
        let closed = client.is_closed();
        for ev in client.take_session_events() {
            match ev {
                SessionEvent::SignedIn { token, user } => {
                    self.page.store_token(&token);
                    // Reconnects resume the session; the password is not kept.
                    self.link.set_gateway_auth(Some(GatewayAuth::Token { token }));
                    self.asked = false;
                    self.with_password = false;
                    self.link.emit(NetEvent::NodeSignedIn { addr: self.url.clone(), user });
                }
                SessionEvent::Failed { error, token_refused } => {
                    if token_refused {
                        self.page.forget_token();
                    }
                    if token_refused || self.with_password {
                        self.link.set_gateway_auth(None);
                        self.asked = true;
                        self.link.emit(NetEvent::SignInRequired { addr: self.url.clone(), error: Some(error) });
                    } else {
                        self.link.emit(NetEvent::Disconnected { reason: error });
                    }
                }
            }
        }
        if closed {
            self.conn = None;
            self.retry_at = Some(self.page.now() + RETRY_AFTER);
            self.page.wake_after(RETRY_AFTER);
        }
    }

    fn connect(&mut self) {
        let Some(auth) = self.link.gateway_auth() else {
            if !self.asked {
                self.asked = true;
                self.link.emit(NetEvent::SignInRequired { addr: self.url.clone(), error: None });
            }
            return;
        };
        self.with_password = matches!(auth, GatewayAuth::Password { .. });
        // A person who just pressed "Sign in" does not wait.
        if !self.with_password && self.retry_at.is_some_and(|t| self.page.now() < t) {
            return;
        }
        match self.page.open(&self.url) {
            Ok((socket, inbox)) => {
                self.conn = Some((GatewayClient::new(socket, self.url.clone(), auth, self.link.clone()), inbox));
            }
            Err(e) => {
                self.link.set_gateway_auth(None);
                self.asked = true;
                self.link.emit(NetEvent::SignInRequired { addr: self.url.clone(), error: Some(format!("Cannot open {}: {e}", self.url)) });
            }
        }
    }
}
