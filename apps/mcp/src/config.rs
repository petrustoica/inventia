//! Command line of `inventia-mcp`. Everything that writes is off unless asked for.

use std::path::PathBuf;

use inventia_assistant::tools::{ToolsConfig, check_loopback};

pub const HELP: &str = "\
inventia-mcp: Model Context Protocol server for Inventia (stdio transport).

An MCP client starts this program and talks JSON-RPC 2.0 over its stdin / stdout (one message
per line). It connects to the inventia-server node already running on this computer and acts as
that node's signed-in user; it never listens on the network and never starts a node.

Usage: inventia-mcp [--node <host:port>] [--allow-edits] [--allow-scripts] [--export-dir <dir>]

  --node <host:port>   Local node address (default 127.0.0.1:7878). Loopback only.
  --allow-edits        Enable tools that change documents. Off by default.
  --allow-scripts      Let the agent run Python code it writes (add_script). Scripts are not
                       sandboxed: they can read and change your files. Off by default.
  --export-dir <dir>   Enable export_step; files are written only inside <dir>. Off by default.
  --help               Print this text.
";

/// Result of [`parse_args`].
#[derive(Debug, PartialEq)]
pub enum Cli {
    Run(ToolsConfig),
    Help,
}

/// Parse the arguments (without the program name). Errors name the bad argument.
pub fn parse_args(args: &[String]) -> Result<Cli, String> {
    let mut cfg = ToolsConfig::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => return Ok(Cli::Help),
            "--allow-edits" => cfg.allow_edits = true,
            "--allow-scripts" => cfg.allow_scripts = true,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn defaults_are_read_only_and_local() {
        let Cli::Run(c) = parse_args(&[]).unwrap() else { panic!() };
        assert_eq!(c, ToolsConfig::default());
        assert!(!c.allow_edits && !c.allow_scripts && c.export_dir.is_none());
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
