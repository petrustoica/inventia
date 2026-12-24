//! Platform-neutral client logic shared by `apps/desktop` and the future `apps/web`.
//!
//! Nothing here touches `winit`, `wgpu` surfaces, sockets, processes or the filesystem, and the
//! crate builds for `wasm32-unknown-unknown` (`inventia-protocol` without its `net` feature).
//! See `README.md` for the module list and what still lives in `apps/desktop`.

#![forbid(unsafe_code)]

pub mod collab;
pub mod mesh_store;
pub mod rpc;
pub mod selection;
pub mod sketch_refs;
pub mod variables_logic;
