#![forbid(unsafe_code)]

//! `inventia-mcp` executable: MCP over stdin / stdout. Diagnostics go to stderr only (stdout
//! carries the protocol).

use std::process::ExitCode;

use inventia_mcp::config::HELP;
use inventia_mcp::{Cli, McpServer, parse_args};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cfg = match parse_args(&args) {
        Ok(Cli::Run(c)) => c,
        Ok(Cli::Help) => {
            eprint!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("inventia-mcp: {e}\nRun `inventia-mcp --help` for usage.");
            return ExitCode::from(2);
        }
    };
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
    let _running = inventia_log::start(inventia_log::Setup {
        name: "mcp",
        version: inventia_protocol::APP_VERSION_LABEL,
        dir: inventia_log::user_logs_dir(),
        file: None,
        filter: &filter,
        echo: false,
    });
    eprintln!(
        "inventia-mcp: serving MCP on stdio for the node at {} (edits {}, scripts {}, exports {})",
        cfg.node_addr,
        if cfg.allow_edits { "on" } else { "off" },
        if cfg.allow_scripts { "on" } else { "off" },
        cfg.export_dir.as_ref().map_or("off".to_string(), |d| format!("to {}", d.display()))
    );
    let stdin = std::io::stdin().lock();
    let stdout = std::io::stdout().lock();
    match McpServer::new(cfg).run(stdin, stdout) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("inventia-mcp: {e}");
            ExitCode::FAILURE
        }
    }
}
