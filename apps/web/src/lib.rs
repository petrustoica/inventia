//! `inventia-web`: the Inventia app in a browser tab (`wasm32-unknown-unknown`, D13).
//!
//! The interface is the desktop's (`inventia-studio`) on a `<canvas>`; this crate adds the
//! connection: every tab loads its own copy of the wasm module, opens its own WebSocket to the
//! hub's web gateway and is its own node registration. Geometry, vault and sync run on the
//! server.
//!
//! Platform-neutral (native tests): [`wire`] (frames + sign-in state machine), [`client`] (one
//! connection over any [`client::FrameSink`]), [`link`] (sign-in, reconnect). wasm32 only: `ws`
//! (browser WebSocket), `page` (stored token, addresses) and the `start` entry point called by
//! `index.html`.

#![forbid(unsafe_code)]

pub mod client;
pub mod link;
pub mod wire;

#[cfg(target_arch = "wasm32")]
mod page;
#[cfg(target_arch = "wasm32")]
mod ws;

#[cfg(target_arch = "wasm32")]
pub use web_entry::start;

#[cfg(target_arch = "wasm32")]
mod web_entry {
    use wasm_bindgen::prelude::*;

    use crate::link::WebLink;
    use crate::page::{BrowserPage, gateway_url};

    /// Starts the app on `<canvas id="{canvas_id}">`. Called once by `index.html`; every tab
    /// runs its own instance.
    #[wasm_bindgen]
    pub fn start(canvas_id: String) -> Result<(), JsValue> {
        console_error_panic_hook::set_once();
        let _ = console_log::init_with_level(log::Level::Info);
        let document = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
        let canvas = document
            .get_element_by_id(&canvas_id)
            .ok_or_else(|| format!("no element #{canvas_id}"))?
            .dyn_into::<web_sys::HtmlCanvasElement>()?;
        let url = gateway_url();
        inventia_studio::run_web(canvas, url.clone(), move |wake| {
            let (rpc, mut link) = WebLink::new(BrowserPage::new(wake), url);
            (rpc, Box::new(move || link.pump()))
        })
        .map_err(JsValue::from)
    }
}
