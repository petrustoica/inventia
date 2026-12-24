//! The browser side of [`crate::link::Page`] (wasm32 only): sockets, the session token and the
//! gateway's address.
//!
//! The token is kept in `sessionStorage` (this tab, survives reloads); with "Keep me signed in"
//! (`inventia_client_core::REMEMBER_KEY` in `localStorage`) also in `localStorage`, so new tabs
//! of this browser continue without the password.

#![forbid(unsafe_code)]

use std::rc::Rc;
use std::time::Duration;

use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;

use inventia_client_core::REMEMBER_KEY;
use inventia_protocol::gateway::DEFAULT_GATEWAY_PORT;

use crate::link::{Inbox, Page};
use crate::ws::BrowserSocket;

const TOKEN_KEY: &str = "inventia.gateway.token";

pub struct BrowserPage {
    wake: Rc<dyn Fn()>,
}

impl BrowserPage {
    pub fn new(wake: Rc<dyn Fn()>) -> Self {
        Self { wake }
    }
}

fn session_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok()?
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

impl Page for BrowserPage {
    type Socket = BrowserSocket;

    fn open(&mut self, url: &str) -> Result<(BrowserSocket, Inbox), String> {
        let wake = self.wake.clone();
        BrowserSocket::open(url, move || wake())
    }

    fn stored_token(&self) -> Option<String> {
        let get = |s: Option<web_sys::Storage>| s.and_then(|s| s.get_item(TOKEN_KEY).ok().flatten()).filter(|t| !t.is_empty());
        get(session_storage()).or_else(|| get(local_storage()))
    }

    fn store_token(&mut self, token: &str) {
        if let Some(s) = session_storage() {
            let _ = s.set_item(TOKEN_KEY, token);
        }
        if let Some(s) = local_storage().filter(|s| s.get_item(REMEMBER_KEY).ok().flatten().is_some()) {
            let _ = s.set_item(TOKEN_KEY, token);
        }
    }

    fn forget_token(&mut self) {
        for s in [session_storage(), local_storage()].into_iter().flatten() {
            let _ = s.remove_item(TOKEN_KEY);
        }
    }

    fn restart(&self) {
        if let Some(w) = web_sys::window() {
            let _ = w.location().reload();
        }
    }

    fn wake_after(&self, delay: Duration) {
        let wake = self.wake.clone();
        let callback = Closure::once_into_js(move || wake());
        // A little later than asked: timers may fire early by a fraction of a millisecond.
        let ms = delay.as_millis() as i32 + 20;
        if let Some(w) = web_sys::window() {
            let _ = w.set_timeout_with_callback_and_timeout_and_arguments_0(callback.unchecked_ref(), ms);
        }
    }

    fn now(&self) -> Duration {
        Duration::from_secs_f64(js_sys::Date::now().max(0.0) / 1000.0)
    }
}

/// `?gateway=wss://host:port/`, else `wss://<page host>:7880/` (`ws://` when the page itself is
/// plain http, i.e. served from this machine).
pub fn gateway_url() -> String {
    let Some(window) = web_sys::window() else { return format!("ws://127.0.0.1:{DEFAULT_GATEWAY_PORT}/") };
    let location = window.location();
    if let Ok(search) = location.search()
        && let Some(v) = search.trim_start_matches('?').split('&').find_map(|kv| kv.strip_prefix("gateway="))
        && let Ok(decoded) = js_sys::decode_uri_component(v)
        && let Some(url) = decoded.as_string()
        && !url.is_empty()
    {
        return url;
    }
    let secure = location.protocol().map(|p| p == "https:").unwrap_or(true);
    let host = location.hostname().ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "127.0.0.1".into());
    format!("{}://{host}:{DEFAULT_GATEWAY_PORT}/", if secure { "wss" } else { "ws" })
}
