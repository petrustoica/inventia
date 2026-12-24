//! Browser WebSocket (wasm32 only): binary messages in, binary messages out.
//!
//! The event handlers only queue [`SocketEvent`]s in this socket's own [`Inbox`] and wake egui;
//! the app drains the inbox into its [`crate::client::GatewayClient`] once per frame (no work in
//! callbacks, no shared state between tabs or between connections of one tab).

#![forbid(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{BinaryType, CloseEvent, Event, MessageEvent, WebSocket};

use crate::client::FrameSink;

pub enum SocketEvent {
    Open,
    Binary(Vec<u8>),
    Text,
    Closed(String),
}

pub type Inbox = Rc<RefCell<VecDeque<SocketEvent>>>;

pub struct BrowserSocket {
    ws: WebSocket,
    _onopen: Closure<dyn FnMut(Event)>,
    _onmessage: Closure<dyn FnMut(MessageEvent)>,
    _onclose: Closure<dyn FnMut(CloseEvent)>,
}

fn js_err(v: JsValue) -> String {
    v.as_string().unwrap_or_else(|| format!("{v:?}"))
}

impl BrowserSocket {
    /// Opens `url` (`wss://..` or loopback `ws://..`). Returns the socket and its inbox.
    pub fn open(url: &str, wake: impl Fn() + 'static) -> Result<(Self, Inbox), String> {
        let ws = WebSocket::new(url).map_err(js_err)?;
        ws.set_binary_type(BinaryType::Arraybuffer);
        let inbox: Inbox = Rc::new(RefCell::new(VecDeque::new()));
        let wake = Rc::new(wake);

        let (i, w) = (inbox.clone(), wake.clone());
        let onopen = Closure::<dyn FnMut(Event)>::new(move |_e: Event| {
            i.borrow_mut().push_back(SocketEvent::Open);
            w();
        });
        let (i, w) = (inbox.clone(), wake.clone());
        let onmessage = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            let ev = match e.data().dyn_into::<js_sys::ArrayBuffer>() {
                Ok(buf) => SocketEvent::Binary(js_sys::Uint8Array::new(&buf).to_vec()),
                Err(_) => SocketEvent::Text,
            };
            i.borrow_mut().push_back(ev);
            w();
        });
        // `error` is always followed by `close` (which has the code), so only `close` is handled.
        let (i, w) = (inbox.clone(), wake);
        let onclose = Closure::<dyn FnMut(CloseEvent)>::new(move |e: CloseEvent| {
            let reason = match (e.code(), e.reason()) {
                (1000, r) if r.is_empty() => "closed".to_string(),
                // 1006: no close frame (refused connection, TLS / certificate error, 403 Origin).
                (1006, _) => "connection failed (server down, untrusted certificate or origin not allowed)".to_string(),
                (code, r) if r.is_empty() => format!("closed (code {code})"),
                (code, r) => format!("closed (code {code}: {r})"),
            };
            i.borrow_mut().push_back(SocketEvent::Closed(reason));
            w();
        });
        ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
        ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
        ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
        Ok((Self { ws, _onopen: onopen, _onmessage: onmessage, _onclose: onclose }, inbox))
    }
}

impl FrameSink for BrowserSocket {
    fn send_frame(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.ws.ready_state() != WebSocket::OPEN {
            return Err("socket not open".into());
        }
        self.ws.send_with_u8_array(bytes).map_err(js_err)
    }

    fn close(&mut self) {
        let _ = self.ws.close();
    }
}

impl Drop for BrowserSocket {
    fn drop(&mut self) {
        // The closures die with `self`: detach them first so a late event cannot call freed code.
        self.ws.set_onopen(None);
        self.ws.set_onmessage(None);
        self.ws.set_onclose(None);
        let _ = self.ws.close();
    }
}
