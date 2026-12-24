//! Web gateway contract: a browser tab talks to the server's WebSocket gateway
//! (`wss://host:DEFAULT_GATEWAY_PORT/`) with the same `ClientRequest` / `ServerResponse` enums as
//! the desktop, one bincode value per **binary** WebSocket message (no length prefix: the
//! WebSocket message carries the length). See [`encode_message`] / [`decode_message`].
//!
//! Handshake per connection (= per browser tab, each its own client registration):
//! 1. optional `ClientRequest::Ping` -> `ServerResponse::Pong` (version check, allowed before
//!    sign-in);
//! 2. `ClientRequest::GatewayAuth(GatewayAuth::Password { .. } | GatewayAuth::Token { .. })` ->
//!    `ServerResponse::GatewaySignedIn { token, user }` (the hub verified the account) or
//!    `ServerResponse::Error`; keep the token (e.g. `sessionStorage`) to resume in a new tab;
//! 3. then every normal node request (`Cloud(OpenDocument ..)`, engine requests, ...), run with
//!    that hub account's permissions.
//!
//! Before step 2 a message may be at most `PRE_AUTH_MAX_FRAME_BYTES` (64 KiB).
#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

/// Default TCP port of the web gateway (`[gateway] port`).
pub const DEFAULT_GATEWAY_PORT: u16 = 7880;

/// Failed `GatewayAuth` attempts after which the gateway closes the WebSocket.
pub const MAX_GATEWAY_AUTH_ATTEMPTS: u32 = 5;

/// Sign-in of one gateway connection with a hub account. Only valid on gateway connections
/// (a node refuses it).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum GatewayAuth {
    /// Resume a hub session (the token of an earlier `GatewaySignedIn`).
    Token { token: String },
    /// Sign in with hub credentials; the reply carries a fresh session token.
    Password { email: String, password: String },
}
