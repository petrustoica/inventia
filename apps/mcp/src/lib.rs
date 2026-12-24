#![forbid(unsafe_code)]

//! `inventia-mcp`: Model Context Protocol server (stdio) exposing Inventia CAD tools to AI
//! agents over the local node's wire protocol. Off by default (only an MCP client starts it;
//! edits and exports need operator flags), never listens on the network, and every request goes
//! through the node's own permission and read-only checks. See `apps/mcp/README.md`.

pub mod config;
pub mod geometry;
pub mod node;
pub mod picture;
pub mod server;
pub mod sketch;
pub mod tools;

pub use config::{Cli, McpConfig, parse_args};
pub use server::McpServer;
