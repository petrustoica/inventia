#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! `inventia-client`: the desktop app. Reads the command line and opens the shared interface
//! (`inventia-studio`) in a window: `inventia-client [--no-autospawn] [<node host:port>]`.

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .filter_module("wgpu_core::instance", log::LevelFilter::Error)
        .filter_module("wgpu_core::device", log::LevelFilter::Error)
        .filter_module("wgpu_hal::vulkan::conv", log::LevelFilter::Error)
        .filter_module("wgpu_hal", log::LevelFilter::Error)
        .init();
    let mut addr = inventia_protocol::DEFAULT_SERVER_ADDR.to_string();
    let mut autospawn = true;
    for arg in std::env::args().skip(1) {
        if arg == "--no-autospawn" {
            autospawn = false;
        } else {
            addr = arg;
        }
    }
    inventia_studio::run_desktop(addr, autospawn);
}
