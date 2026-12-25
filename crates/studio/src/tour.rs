//! For developers: `inventia-client --tour <document>` opens that document and goes round its
//! tabs for as long as the program runs, turning, zooming and pointing at the model through the
//! same events a mouse makes. The log then has comparable frame times (`frame_log`).

use inventia_protocol::cloud::OpenTarget;
use inventia_protocol::{ClientRequest, StudioTabId};
use web_time::{Duration, Instant};
use winit::dpi::PhysicalPosition;
use winit::event::{DeviceId, ElementState, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent};

const PER_TAB: Duration = Duration::from_secs(12);

pub struct Tour {
    document: String,
    asked: bool,
    tab: Option<(StudioTabId, Instant)>,
    turning: bool,
    step: u32,
}

/// What the tour sees of the app.
pub struct View<'a> {
    pub ui: &'a mut crate::ui_state::ClientUiState,
    pub rpc: &'a inventia_client_core::rpc::RpcClientHandle,
    pub size: (f64, f64),
}

impl Tour {
    pub fn new(document: String) -> Self {
        Self { document, asked: false, tab: None, turning: false, step: 0 }
    }

    /// The mouse events of the next frame.
    pub fn next(&mut self, now: Instant, v: View) -> Vec<WindowEvent> {
        let cloud = &mut v.ui.cloud;
        if cloud.open_doc.as_ref().is_none_or(|d| d.name != self.document) {
            if !self.asked && let Some(d) = cloud.docs.iter().find(|d| d.name == self.document).cloned() {
                self.asked = true;
                log::info!("Tour: opens the document");
                cloud.open_document(v.rpc, &d.doc_id, OpenTarget::Branch(d.default_branch));
            }
            return Vec::new();
        }
        let tabs = &v.ui.snapshot.tabs;
        let device_id = DeviceId::dummy();
        let right = |state| WindowEvent::MouseInput { device_id, state, button: MouseButton::Right };
        let mut out = Vec::new();
        if self.tab.is_none_or(|(_, since)| now.duration_since(since) >= PER_TAB) && !tabs.is_empty() {
            let last = self.tab.and_then(|(id, _)| tabs.iter().position(|t| t.id == id));
            let next = &tabs[last.map_or(0, |i| (i + 1) % tabs.len())];
            log::info!("Tour: tab {} ({:?})", next.id, next.kind);
            v.rpc.send(ClientRequest::SelectTab { tab_id: next.id });
            self.tab = Some((next.id, now));
        }
        self.step += 1;
        let a = f64::from(self.step) * 0.03;
        let position = PhysicalPosition::new(v.size.0 * (0.55 + 0.12 * a.cos()), v.size.1 * (0.5 + 0.2 * (0.7 * a).sin()));
        // Turn, point at things, zoom; then again.
        let phase = self.step % 360;
        let turn = phase < 200;
        if turn != self.turning {
            self.turning = turn;
            out.push(right(if turn { ElementState::Pressed } else { ElementState::Released }));
        }
        out.push(WindowEvent::CursorMoved { device_id, position });
        if phase > 300 {
            let y = if phase < 330 { 0.5 } else { -0.5 };
            out.push(WindowEvent::MouseWheel { device_id, delta: MouseScrollDelta::LineDelta(0.0, y), phase: TouchPhase::Moved });
        }
        out
    }
}
