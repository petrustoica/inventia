#![forbid(unsafe_code)]
#![allow(dead_code)]

//! `inventia-studio`: the whole Inventia user interface (`winit` + `egui` + `wgpu`), shared by
//! `apps/desktop` (a window) and `apps/web` (a `<canvas>`). What differs between the two is in
//! `platform` (files, storage, clipboard) and in how the node is reached.

mod app;
mod assembly_drag;
#[cfg(not(target_arch = "wasm32"))]
mod assistant_panel;
#[cfg(not(target_arch = "wasm32"))]
mod assistant_pictures;
mod box_select;
mod collab;
mod config_panel;
mod connector_tree;
mod mate_tree;
mod measure;
mod modelling_dialog;
mod view_nav;
mod dialogs;
mod drawing_ink;
mod drawing_tab;
mod simulation_tab;
mod feature_dialogs;
mod frame3d;
mod frame_pacing;
mod gpu_host;
mod hover_list;
mod inspector_panels;
mod launcher;
mod materials;
mod updater;
mod logo;
mod frame_log;
mod profiler_window;
use inventia_client_core::rpc as rpc_client;
#[cfg(not(target_arch = "wasm32"))]
mod tcp_link;
mod plane_resize;
mod platform;
mod replicate;
mod scene_sync;
mod datum_tree;
use inventia_client_core::selection;
mod selection_actions;
use inventia_client_core::sketch_refs;
mod sketch_session;
mod toolbar;
#[cfg(not(target_arch = "wasm32"))]
mod tour;
mod tree_panel;
mod ui_panels;
mod ui_state;
use inventia_client_core::variables_logic;
mod variables_panel;
mod view_cube;
mod view_fit;
mod view_only;
mod viewport_input;
mod widgets;
#[cfg(test)]
mod test_ui;

#[cfg(not(target_arch = "wasm32"))]
pub use app::run_desktop;
#[cfg(target_arch = "wasm32")]
pub use app::run_web;
