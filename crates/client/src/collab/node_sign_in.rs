#![forbid(unsafe_code)]
//! State of the sign-in to a node on another computer. A non-loopback node serves only
//! clients signed in with an account of its hub (`apps/server` `remote_clients`): the transport
//! reports `NetEvent::SignInRequired`, the form (drawn by `apps/desktop` `collab/node_sign_in.rs`)
//! collects the hub account (email + password, or an existing hub session token) and hands it to
//! `RpcClientHandle::gateway_sign_in`. The password lives in the form only until it is sent.

use inventia_protocol::cloud::UserInfo;
use inventia_protocol::gateway::GatewayAuth;

use super::state::{CloudState, ToastKind};

/// The "Sign in to the node" form (`CloudState::node_sign_in`).
#[derive(Clone, Debug, Default)]
pub struct NodeSignInForm {
    /// Node address (`host:port`).
    pub addr: String,
    pub email: String,
    pub password: String,
    /// Sign in with a hub session token instead of email + password.
    pub use_token: bool,
    pub token: String,
    /// The hub's message for the last refused attempt.
    pub error: Option<String>,
    /// Credentials handed to the RPC worker, answer outstanding.
    pub pending: bool,
}

impl NodeSignInForm {
    /// What the form would send (`None` while incomplete).
    pub fn auth(&self) -> Option<GatewayAuth> {
        if self.use_token {
            let token = self.token.trim();
            (!token.is_empty()).then(|| GatewayAuth::Token { token: token.to_string() })
        } else {
            let email = self.email.trim();
            (!email.is_empty() && !self.password.is_empty())
                .then(|| GatewayAuth::Password { email: email.to_string(), password: self.password.clone() })
        }
    }
}

impl CloudState {
    /// `NetEvent::SignInRequired`: open (or re-arm with the refusal) the node sign-in form.
    pub fn on_node_sign_in_required(&mut self, addr: &str, error: Option<String>) {
        let form = self.node_sign_in.get_or_insert_with(|| NodeSignInForm { addr: addr.to_string(), ..Default::default() });
        form.addr = addr.to_string();
        form.error = error;
        form.pending = false;
    }

    /// `NetEvent::NodeSignedIn`: the form closes.
    pub fn on_node_signed_in(&mut self, addr: &str, user: &UserInfo) {
        self.node_sign_in = None;
        self.toast(ToastKind::Success, format!("Signed in to the node at {addr} as {}", user.email));
    }
}
