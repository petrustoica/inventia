//! Transport-side contract of `inventia_client_core::rpc` as a non-blocking (browser-style)
//! transport sees it: ordered requests first, previews coalesced to the latest and one in flight,
//! the view-only gate, and responses reaching the UI as `NetEvent`s.

use std::sync::{Arc, Mutex};

use inventia_client_core::rpc::{NetEvent, RpcClientHandle, Transport, TransportLink};
use inventia_protocol::{ClientRequest, ServerResponse};

struct Nothing;
impl Transport for Nothing {}

fn handle_and_link() -> (RpcClientHandle, TransportLink) {
    let slot: Arc<Mutex<Option<TransportLink>>> = Arc::default();
    let s = Arc::clone(&slot);
    let handle = RpcClientHandle::with_transport(move |link| {
        *s.lock().unwrap() = Some(link);
        Box::new(Nothing)
    });
    let link = slot.lock().unwrap().take().unwrap();
    (handle, link)
}

#[test]
fn non_blocking_transport_gets_ordered_requests_then_the_latest_preview() {
    let (handle, link) = handle_and_link();
    link.on_connected("tab");
    assert!(matches!(handle.try_recv(), Some(NetEvent::Connected { addr }) if addr == "tab"));

    handle.set_preview(None);
    handle.send(ClientRequest::RequestPeersList);
    handle.set_preview(None);
    assert!(matches!(link.try_next_request(), Some(ClientRequest::RequestPeersList)));
    assert!(matches!(link.try_next_request(), Some(ClientRequest::SetPreviewFeature { feature: None })));
    assert!(link.try_next_request().is_none(), "previews are coalesced");

    handle.set_preview(None);
    assert!(link.try_next_request().is_none(), "one preview in flight at a time");
    link.on_response(ServerResponse::PreviewUpdated { epoch: 1, preview_mesh: None, preview_is_cut: false, eval_ms: 0.0 });
    assert!(matches!(handle.try_recv(), Some(NetEvent::Response(ServerResponse::PreviewUpdated { .. }))));
    assert!(matches!(link.try_next_request(), Some(ClientRequest::SetPreviewFeature { .. })));
}

#[test]
fn view_only_requests_never_reach_the_transport_and_drop_closes_the_link() {
    let (handle, link) = handle_and_link();
    handle.set_view_only(true);
    handle.send(ClientRequest::Undo);
    handle.send(ClientRequest::Ping);
    assert!(matches!(link.try_next_request(), Some(ClientRequest::Ping)));
    assert!(link.try_next_request().is_none());
    assert!(matches!(handle.take_diverted().as_slice(), [ClientRequest::Undo]));

    assert!(!link.is_closed());
    drop(handle);
    assert!(link.is_closed());
}
