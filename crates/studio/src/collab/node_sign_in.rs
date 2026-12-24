#![forbid(unsafe_code)]
//! Sign-in to a node on another computer. A non-loopback node serves only clients
//! signed in with an account of its hub (`apps/server` `remote_clients`): the RPC worker reports
//! `NetEvent::SignInRequired`, this form collects the hub account (email + password, or an
//! existing hub session token) and hands it to `RpcClientHandle::gateway_sign_in`; the worker
//! sends `GatewayAuth` and reports `NodeSignedIn` or the hub's refusal. The password lives in the
//! form only until it is sent.

use egui::RichText;
#[cfg(test)]
use inventia_protocol::cloud::UserInfo;
#[cfg(test)]
use inventia_protocol::gateway::GatewayAuth;

use super::state::CloudState;
use super::util::{DANGER, MUTED};
use crate::rpc_client::RpcClientHandle;

/// The node sign-in window (drawn by `collab::draw_global` while a sign-in is needed).
pub fn draw_node_sign_in(ctx: &egui::Context, cloud: &mut CloudState, rpc: &RpcClientHandle) {
    let Some(form) = cloud.node_sign_in.as_mut() else { return };
    let mut submit = false;
    egui::Modal::new(egui::Id::new("node_sign_in")).show(ctx, |ui| {
        ui.set_width(420.0);
        if crate::platform::IS_WEB {
            ui.label(RichText::new("Sign in to Inventia").size(17.0).strong());
            ui.label(RichText::new(format!("Server: {}", form.addr)).color(MUTED));
        } else {
        ui.label(RichText::new(format!("Sign in to the node at {}", form.addr)).size(17.0).strong());
        ui.label(
            RichText::new("This node runs on another computer. Sign in with your account on the node's hub; you work there as that account.")
                .color(MUTED),
        );
        }
        ui.add_space(6.0);
        ui.add_enabled_ui(!form.pending, |ui| {
            if !crate::platform::IS_WEB {
                ui.checkbox(&mut form.use_token, "Use a hub session token");
            }
            if form.use_token {
                ui.label("Session token");
                ui.add(egui::TextEdit::singleline(&mut form.token).password(true).desired_width(f32::INFINITY));
            } else {
                ui.label("Email");
                ui.add(egui::TextEdit::singleline(&mut form.email).desired_width(f32::INFINITY));
                ui.label("Password");
                let pw = ui.add(egui::TextEdit::singleline(&mut form.password).password(true).desired_width(f32::INFINITY));
                if pw.lost_focus() && super::util::enter_pressed(ui) {
                    submit = true;
                }
            }
        });
        if crate::platform::IS_WEB {
            let mut keep = crate::platform::remembers_sign_in();
            if ui.checkbox(&mut keep, "Keep me signed in on this browser").changed() {
                crate::platform::remember_sign_in(keep);
            }
        }
        if let Some(err) = &form.error {
            ui.label(RichText::new(err).color(DANGER));
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if form.pending {
                ui.spinner();
                ui.label(RichText::new("Signing in...").color(MUTED));
            } else if ui.add_enabled(form.auth().is_some(), egui::Button::new("Sign in")).clicked() {
                submit = true;
            }
        });
    });
    if submit && !form.pending && let Some(auth) = form.auth() {
        rpc.gateway_sign_in(auth);
        form.password.clear();
        form.token.clear();
        form.error = None;
        form.pending = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ui::UiHarness;

    /// The form asks for the hub account, hands it to the RPC worker and forgets the
    /// password; a refusal shows the hub's message; signing in closes it.
    #[test]
    fn node_sign_in_form_sends_the_hub_account_and_shows_refusals() {
        let rpc = RpcClientHandle::detached_for_test();
        let mut cloud = CloudState::new();
        cloud.on_node_sign_in_required("10.0.0.5:7878", None);
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_node_sign_in(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Sign in to the node at 10.0.0.5:7878"));
        assert!(h.has_text("Email") && h.has_text("Password"));

        let form = cloud.node_sign_in.as_mut().unwrap();
        form.email = "a@x".into();
        form.password = "secret-pw".into();
        let mut draw = |ctx: &egui::Context| draw_node_sign_in(ctx, &mut cloud, &rpc);
        h.settle(&mut draw);
        h.click_exact_text("Sign in", &mut draw);
        drop(draw);
        assert!(
            matches!(rpc.pending_gateway_auth(), Some(GatewayAuth::Password { email, password }) if email == "a@x" && password == "secret-pw")
        );
        let form = cloud.node_sign_in.as_ref().unwrap();
        assert!(form.pending && form.password.is_empty(), "the password is not kept in the form");

        cloud.on_node_sign_in_required("10.0.0.5:7878", Some("Wrong email or password".into()));
        h.settle(|ctx| draw_node_sign_in(ctx, &mut cloud, &rpc));
        assert!(h.has_text("Wrong email or password"));
        assert!(!cloud.node_sign_in.as_ref().unwrap().pending);

        let form = cloud.node_sign_in.as_mut().unwrap();
        form.use_token = true;
        form.token = "tok-9".into();
        assert!(matches!(form.auth(), Some(GatewayAuth::Token { token }) if token == "tok-9"));

        cloud.on_node_signed_in("10.0.0.5:7878", &UserInfo { email: "a@x".into(), ..Default::default() });
        assert!(cloud.node_sign_in.is_none());
    }
}
