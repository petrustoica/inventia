#![forbid(unsafe_code)]
//! Collaboration state (`CloudState` & co.) lives in `inventia_client_core::collab::state`;
//! re-exported so the UI modules keep their `collab::state::..` paths.

pub use inventia_client_core::collab::state::*;
