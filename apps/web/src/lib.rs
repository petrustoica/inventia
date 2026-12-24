//! `inventia-web`: the Inventia browser client (`wasm32-unknown-unknown`, D13).
//!
//! Every browser tab loads its own copy of the wasm module: its own state, its own WebSocket
//! to the hub's web gateway and its own node registration. The app only draws UI; geometry,
//! vault and sync run on the server. It speaks only `ClientRequest` / `ServerResponse`
//! (never kernel types), so an in-browser engine could answer the same messages later.
//!
//! Platform-neutral (native unit tests): [`wire`] (frames + sign-in state machine), [`client`]
//! (the core `Transport` over any [`client::FrameSink`]), [`scene`] (snapshot -> drawables).
//! wasm32 only: `ws` (browser WebSocket), `viewport` (wgpu 3D view), `app` (eframe UI) and the
//! `start` entry point called by `index.html`.

#![forbid(unsafe_code)]

pub mod client;
pub mod scene;
pub mod wire;

#[cfg(target_arch = "wasm32")]
mod app;
#[cfg(target_arch = "wasm32")]
mod viewport;
#[cfg(target_arch = "wasm32")]
mod ws;

#[cfg(target_arch = "wasm32")]
pub use web_entry::start;

#[cfg(target_arch = "wasm32")]
mod web_entry {
    use wasm_bindgen::prelude::*;

    /// Starts the app on `<canvas id="{canvas_id}">`. Called once by `index.html`; every tab
    /// runs its own instance.
    #[wasm_bindgen]
    pub async fn start(canvas_id: String) -> Result<(), JsValue> {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        let document = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
        let canvas = document
            .get_element_by_id(&canvas_id)
            .ok_or_else(|| format!("no element #{canvas_id}"))?
            .dyn_into::<web_sys::HtmlCanvasElement>()?;
        eframe::WebRunner::new()
            .start(canvas, eframe::WebOptions::default(), Box::new(|cc| Ok(Box::new(crate::app::WebApp::new(cc)))))
            .await
    }
}
