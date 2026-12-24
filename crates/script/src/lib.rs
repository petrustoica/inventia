#![forbid(unsafe_code)]
//! Inventia custom-script support.
//!
//! * [`runner`]: runs a custom-feature Python script (output: an op list) in an external Python
//!   interpreter with a timeout, captured errors and a result cache.
//! * [`runtime`]: the embedded Python modules (`inventia_fs`, bootstrap).
//!
//! Security: scripts run with the privileges of the user running Inventia, without a sandbox, so
//! only sources the user wrote or trusted run ([`runner::trust_script`]).

pub mod runner;
pub mod runtime;
