#![forbid(unsafe_code)]

//! Collaboration / document-management UI: home screen, servers & accounts, teams, sharing,
//! versions & branches, merge, cross-document insert picker, toasts.
//! All state lives in [`CloudState`] (inside `ClientUiState::cloud`); the local node is the
//! only peer this code talks to (`ClientRequest::Cloud`).

pub mod accounts;
pub mod dialogs;
pub mod doc_picker;
pub mod home;
pub mod node_sign_in;
pub mod share;
pub mod state;
pub mod toasts;
pub mod util;
pub mod versions;

pub use state::{CloudEffect, CloudState};

use inventia_protocol::DocumentSnapshot;

use crate::rpc_client::RpcClientHandle;

/// Dialogs and overlays shared by the home screen and the workspace. Call once per frame
/// after the screen content.
pub fn draw_global(ctx: &egui::Context, cloud: &mut CloudState, snapshot: &DocumentSnapshot, rpc: &RpcClientHandle) {
    cloud.tick(ctx, rpc);
    dialogs::draw_accounts_window(ctx, cloud, rpc);
    share::draw_share_dialog(ctx, cloud, rpc);
    versions::draw_merge_dialog(ctx, cloud, snapshot, rpc);
    dialogs::draw_new_doc_dialog(ctx, cloud, rpc);
    dialogs::draw_cloud_dialog(ctx, cloud, snapshot, rpc);
    accounts::draw_forced_password_change(ctx, cloud, rpc);
    node_sign_in::draw_node_sign_in(ctx, cloud, rpc);
    toasts::draw_toasts(ctx, cloud);
}
