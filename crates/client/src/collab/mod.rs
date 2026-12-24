#![forbid(unsafe_code)]
//! Collaboration / document-management state shared by the desktop and web UIs: the cache of
//! what the node said about remotes, accounts, teams, documents and versions ([`state::CloudState`])
//! and the remote-node sign-in form ([`node_sign_in::NodeSignInForm`]). The egui screens that draw
//! it stay in `crates/studio/src/collab/`.

pub mod node_sign_in;
pub mod state;

pub use state::{CloudEffect, CloudState};
