//! Platform-neutral client logic shared by the interface (`crates/studio`) and the web connection
//! (`apps/web`).
//!
//! Nothing here touches `winit`, `wgpu` surfaces, sockets, processes or the filesystem, and the
//! crate builds for `wasm32-unknown-unknown` (`inventia-protocol` without its `net` feature).
//! See `README.md` for the module list and the rules.

#![forbid(unsafe_code)]

pub mod collab;
pub mod mesh_store;
pub mod rpc;
pub mod selection;
pub mod sketch_refs;
pub mod variables_logic;

/// Browser storage key: the user wants to stay signed in in this browser.
pub const REMEMBER_KEY: &str = "inventia.gateway.remember";
