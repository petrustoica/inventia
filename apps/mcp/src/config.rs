//! Command line of `inventia-mcp`. Everything that writes is off unless asked for.

use std::net::ToSocketAddrs;
use std::path::PathBuf;

use inventia_protocol::DEFAULT_SERVER_ADDR;

pub const HELP: &str = "\
inventia-mcp: Model Context Protocol server for Inventia (stdio transport).

An MCP client starts this program and talks JSON-RPC 2.0 over its stdin / stdout (one message
per line). It connects to the inventia-server node already running on this computer and acts as
that node's signed-in user; it never listens on the network and never starts a node.

Usage: inventia-mcp [--node <host:port>] [--allow-edits] [--export-dir <dir>]

  --node <host:port>   Local node address (default 127.0.0.1:7878). Loopback only.
  --allow-edits        Enable tools that change documents (upsert_feature). Off by default.
  --export-dir <dir>   Enable export_step; files are written only inside <dir>. Off by default.
  --help               Print this text.
";

#[derive(Clone, Debug, PartialEq)]
pub struct McpConfig {
    /// Node address; always a loopback address (checked by [`parse_args`]).
    pub node_addr: String,
    /// `upsert_feature` is refused unless set.
    pub allow_edits: bool,
    /// `export_step` is refused unless set; exports are written only inside this folder.
    pub export_dir: Option<PathBuf>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self { node_addr: DEFAULT_SERVER_ADDR.to_string(), allow_edits: false, export_dir: None }
    }
}

/// Result of [`parse_args`].
#[derive(Debug, PartialEq)]
pub enum Cli {
    Run(McpConfig),
    Help,
}

/// Parse the arguments (without the program name). Errors name the bad argument.
pub fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut cfg = McpConfig::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => return Ok(Cli::Help),
            "--allow-edits" => cfg.allow_edits = true,
            "--node" => cfg.node_addr = it.next().ok_or("--node needs <host:port>")?.clone(),
            "--export-dir" => {
                let d = it.next().ok_or("--export-dir needs a folder")?;
                if d.trim().is_empty() {
                    return Err("--export-dir needs a folder".into());
                }
                cfg.export_dir = Some(PathBuf::from(d));
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    check_loopback(&cfg.node_addr)?;
    Ok(Cli::Run(cfg))
}

/// The MCP server talks to a node on this computer only: every address `addr` resolves to must
/// be loopback (a node on another machine would need TLS and a hub sign-in).
pub fn check_loopback(addr: &str) -> Result<(), String> {
    let addrs: Vec<_> = addr.to_socket_addrs().map_err(|e| format!("bad node address {addr:?}: {e}"))?.collect();
    if addrs.is_empty() {
        return Err(format!("node address {addr:?} resolves to nothing"));
    }
    if let Some(a) = addrs.iter().find(|a| !a.ip().is_loopback()) {
        return Err(format!("node address {addr:?} ({a}) is not on this computer; inventia-mcp only talks to a local node"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_are_read_only_and_local() {
        let Cli::Run(c) = parse_args(&[]).unwrap() else { panic!() };
        assert_eq!(c, McpConfig::default());
        assert!(!c.allow_edits && c.export_dir.is_none());
        assert_eq!(c.node_addr, "127.0.0.1:7878");
    }

    #[test]
    fn remote_nodes_are_refused() {
        assert!(parse_args(&args(&["--node", "192.0.2.1:7878"])).is_err());
        assert!(parse_args(&args(&["--node", "[::1]:7878"])).is_ok());
        assert!(parse_args(&args(&["--bogus"])).is_err());
        assert_eq!(parse_args(&args(&["--help"])).unwrap(), Cli::Help);
    }
}
