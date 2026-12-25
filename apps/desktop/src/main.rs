#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! `inventia-client`: the desktop app. Reads the command line and opens the shared interface
//! (`inventia-studio`) in a window: `inventia-client [--no-autospawn] [--tour <document>] [<node host:port>]`.

fn main() {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
    let _running = inventia_log::start(inventia_log::Setup {
        name: "client",
        version: inventia_protocol::APP_VERSION_LABEL,
        dir: inventia_log::user_logs_dir(),
        file: None,
        filter: &filter,
        echo: true,
    });
    let mut addr = inventia_protocol::DEFAULT_SERVER_ADDR.to_string();
    let mut autospawn = true;
    let mut tour = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--no-autospawn" {
            autospawn = false;
        } else if arg == "--tour" {
            tour = args.next();
        } else {
            addr = arg;
        }
    }
    inventia_studio::run_desktop(addr, autospawn, tour);
}
