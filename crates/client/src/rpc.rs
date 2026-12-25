#![forbid(unsafe_code)]
//! Request / response state of the client's link to its node, independent of the transport.
//!
//! The UI talks to an [`RpcClientHandle`]: it queues [`ClientRequest`]s (preview requests are
//! coalesced to the latest one), holds back mutating requests while the document is view-only,
//! and hands out [`NetEvent`]s. A transport (desktop: TCP / TLS worker thread in
//! `crates/studio/src/tcp_link.rs`; web: a WebSocket) moves requests out and responses
//! in through a [`TransportLink`]. Responses pass through [`TransportLink::on_response`], which
//! rehydrates mesh stubs ([`MeshStore`]) before the UI sees the snapshot and queues
//! `RequestMeshes` for stubs this client no longer holds.
//!
//! Blocking waits ([`TransportLink::next_request`], [`TransportLink::wait`],
//! [`TransportLink::wait_for_credentials`]) are for transports that own a thread. A browser
//! transport must use the non-blocking [`TransportLink::try_next_request`] instead (blocking a
//! `Condvar` is not possible on the browser main thread).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use inventia_protocol::cloud::UserInfo;
use inventia_protocol::gateway::GatewayAuth;
use inventia_protocol::{ClientRequest, FeatureNode, ServerResponse};

use crate::mesh_store::MeshStore;

#[allow(clippy::large_enum_variant)] // ServerResponse is moved once per message; boxing buys nothing
pub enum NetEvent {
    Connected { addr: String },
    Disconnected { reason: String },
    Response(ServerResponse),
    /// The node at `addr` is on another computer and needs a hub account
    /// ([`RpcClientHandle::gateway_sign_in`]); `error` = why the last attempt was refused (the
    /// hub's message). Nothing is sent to that node until the sign-in succeeds.
    SignInRequired { addr: String, error: Option<String> },
    /// The remote node accepted the hub account (`GatewaySignedIn`); `Connected` follows.
    NodeSignedIn { addr: String, user: UserInfo },
}

/// The platform part of a link, owned by its [`RpcClientHandle`]. It is dropped with the handle
/// after the link was closed ([`TransportLink::is_closed`] turns `true`); background work driving
/// the link must stop on its own when it sees that.
pub trait Transport: Send {
    /// Called once when the handle is dropped, after the link was closed.
    fn close(&mut self) {}
}

struct WorkerInbox {
    ordered_cmds: VecDeque<ClientRequest>,
    latest_preview: Option<Option<FeatureNode>>,
    closed: bool,
}

struct SharedQueue {
    inbox: Mutex<WorkerInbox>,
    cvar: Condvar,
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    /// Hash-keyed mesh store: snapshots are rehydrated before they reach the UI (see `mesh_store`).
    meshes: Mutex<MeshStore>,
    /// View-only gate (read-only document): mutating requests never reach the node.
    view_only: AtomicBool,
    /// Mutating requests held back by the view-only gate, drained by the UI each frame
    /// (display ones become client-local overrides, see `apps/desktop` `view_only.rs`).
    diverted: Mutex<Vec<ClientRequest>>,
    /// Hub credentials for a remote node: set by the sign-in form, replaced by the
    /// session token after `GatewaySignedIn` (so reconnects resume it and the password is not
    /// kept), cleared on a refusal.
    gateway_auth: Mutex<Option<GatewayAuth>>,
    /// "Sign out" was pressed; the transport has not seen it yet.
    sign_out: AtomicBool,
    /// Heavy requests (rebuilds, imports, exports) sent and not answered yet.
    in_flight: AtomicUsize,
    /// The connection broke and is not back yet.
    link_down: AtomicBool,
    /// Changes the user made that never reached the node because the connection broke.
    lost_changes: AtomicUsize,
    /// Preview requests sent on the current connection and not answered yet (at most one).
    in_flight_previews: AtomicUsize,
}

impl SharedQueue {
    fn new() -> Self {
        Self {
            inbox: Mutex::new(WorkerInbox { ordered_cmds: VecDeque::new(), latest_preview: None, closed: false }),
            cvar: Condvar::new(),
            waker: Mutex::new(None),
            meshes: Mutex::new(MeshStore::default()),
            view_only: AtomicBool::new(false),
            diverted: Mutex::new(Vec::new()),
            gateway_auth: Mutex::new(None),
            sign_out: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
            link_down: AtomicBool::new(false),
            lost_changes: AtomicUsize::new(0),
            in_flight_previews: AtomicUsize::new(0),
        }
    }

    fn notify_waker(&self) {
        if let Ok(guard) = self.waker.lock()
            && let Some(w) = guard.as_ref()
        {
            (w)();
        }
    }
}

pub struct RpcClientHandle {
    shared: Arc<SharedQueue>,
    rx: Receiver<NetEvent>,
    transport: Option<Box<dyn Transport>>,
}

impl RpcClientHandle {
    /// A handle whose requests are carried by the transport `start` builds from the link.
    pub fn with_transport(start: impl FnOnce(TransportLink) -> Box<dyn Transport>) -> Self {
        let shared = Arc::new(SharedQueue::new());
        let (evt_tx, rx) = mpsc::channel::<NetEvent>();
        let transport = start(TransportLink { shared: Arc::clone(&shared), events: evt_tx });
        Self { shared, rx, transport: Some(transport) }
    }

    /// Handle without a transport: requests only queue up (see [`Self::take_queued`]). Used by
    /// tests and headless tools.
    pub fn detached_for_test() -> Self {
        let shared = Arc::new(SharedQueue::new());
        let (_tx, rx) = mpsc::channel::<NetEvent>();
        Self { shared, rx, transport: None }
    }

    /// Drains what a detached handle received: ordered requests plus the pending preview
    /// (`Some(None)` = "clear the preview").
    pub fn take_queued(&self) -> (Vec<ClientRequest>, Option<Option<FeatureNode>>) {
        let mut inbox = self.shared.inbox.lock().unwrap();
        (inbox.ordered_cmds.drain(..).collect(), inbox.latest_preview.take())
    }

    /// Hub credentials for a remote node: the transport signs in with them on its next
    /// connection attempt (`NetEvent::SignInRequired` asked for them).
    pub fn gateway_sign_in(&self, auth: GatewayAuth) {
        *self.shared.gateway_auth.lock().unwrap() = Some(auth);
        let _inbox = self.shared.inbox.lock().unwrap();
        self.shared.cvar.notify_all();
    }

    /// Forget the credentials and close the connection (browser: the account button's "Sign
    /// out"). The transport sees it with [`TransportLink::take_sign_out`].
    pub fn gateway_sign_out(&self) {
        *self.shared.gateway_auth.lock().unwrap() = None;
        self.shared.sign_out.store(true, Ordering::SeqCst);
        self.shared.cvar.notify_all();
    }

    /// The credentials the transport will use next (inspection of the sign-in form).
    pub fn pending_gateway_auth(&self) -> Option<GatewayAuth> {
        self.shared.gateway_auth.lock().unwrap().clone()
    }

    pub fn set_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.shared.waker.lock() {
            *guard = Some(waker);
        }
    }

    pub fn is_busy(&self) -> bool {
        self.shared.in_flight.load(Ordering::Relaxed) > 0
    }

    pub fn in_flight_count(&self) -> usize {
        self.shared.in_flight.load(Ordering::Relaxed)
    }

    /// Turns the view-only gate on / off (the UI mirrors `ClientUiState::is_read_only()`).
    pub fn set_view_only(&self, on: bool) {
        self.shared.view_only.store(on, Ordering::Relaxed);
    }

    pub fn is_view_only(&self) -> bool {
        self.shared.view_only.load(Ordering::Relaxed)
    }

    /// Mutating requests the view-only gate held back since the last call.
    pub fn take_diverted(&self) -> Vec<ClientRequest> {
        std::mem::take(&mut *self.shared.diverted.lock().unwrap())
    }

    pub fn send(&self, req: ClientRequest) {
        // View-only: nothing the user does may change the shared document. Mutating
        // requests stay on this machine; the UI turns display ones into local overrides.
        if self.is_view_only() && is_mutating_request(&req) {
            self.shared.diverted.lock().unwrap().push(req);
            return;
        }
        let mut inbox = self.shared.inbox.lock().unwrap();
        // The document is opened again once the connection is back; what was meant for the old
        // one would arrive before that.
        if self.shared.link_down.load(Ordering::SeqCst) && needs_open_document(&req) {
            self.shared.lost_changes.fetch_add(usize::from(is_mutating_request(&req)), Ordering::SeqCst);
            return;
        }
        match req {
            ClientRequest::SetPreviewFeature { feature } => {
                inbox.latest_preview = Some(feature);
            }
            other => {
                if is_document_mutation(&other) {
                    inbox.latest_preview = None;
                }
                inbox.ordered_cmds.push_back(other);
            }
        }
        self.shared.cvar.notify_one();
    }

    /// How many changes were lost with the connection since the last call.
    pub fn take_lost_changes(&self) -> usize {
        self.shared.lost_changes.swap(0, Ordering::SeqCst)
    }

    pub fn set_preview(&self, feature: Option<FeatureNode>) {
        self.send(ClientRequest::SetPreviewFeature { feature });
    }

    pub fn try_recv(&self) -> Option<NetEvent> {
        self.rx.try_recv().ok()
    }
}

impl Drop for RpcClientHandle {
    fn drop(&mut self) {
        {
            let mut inbox = self.shared.inbox.lock().unwrap();
            inbox.closed = true;
            self.shared.cvar.notify_all();
        }
        if let Some(mut transport) = self.transport.take() {
            transport.close();
        }
    }
}

/// The transport's side of a link: takes queued requests, reports connection changes and feeds
/// responses back. Cheap to clone (one per reader / writer thread).
#[derive(Clone)]
pub struct TransportLink {
    shared: Arc<SharedQueue>,
    events: Sender<NetEvent>,
}

impl TransportLink {
    /// The handle was dropped: stop.
    pub fn is_closed(&self) -> bool {
        self.shared.inbox.lock().unwrap().closed
    }

    /// Report an event to the UI and wake it.
    pub fn emit(&self, evt: NetEvent) {
        let _ = self.events.send(evt);
        self.shared.notify_waker();
    }

    /// Wake every blocked wait (link state changed).
    pub fn notify_all(&self) {
        self.shared.cvar.notify_all();
    }

    /// Blocks up to `timeout` or until a request, credentials or close arrive. `false` = closed.
    pub fn wait(&self, timeout: Duration) -> bool {
        let inbox = self.shared.inbox.lock().unwrap();
        if inbox.closed {
            return false;
        }
        let _ = self.shared.cvar.wait_timeout(inbox, timeout).unwrap();
        true
    }

    /// Blocks until sign-in credentials are set or the handle is dropped. `false` = closed.
    pub fn wait_for_credentials(&self) -> bool {
        let mut inbox = self.shared.inbox.lock().unwrap();
        loop {
            if inbox.closed {
                return false;
            }
            if self.shared.gateway_auth.lock().unwrap().is_some() {
                return true;
            }
            inbox = self.shared.cvar.wait_timeout(inbox, Duration::from_millis(500)).unwrap().0;
        }
    }

    /// Credentials to sign in to a remote node with (see [`RpcClientHandle::gateway_sign_in`]).
    pub fn gateway_auth(&self) -> Option<GatewayAuth> {
        self.shared.gateway_auth.lock().unwrap().clone()
    }

    /// After a sign-in: the session token (so the password is not kept), or `None` on a refusal.
    pub fn set_gateway_auth(&self, auth: Option<GatewayAuth>) {
        *self.shared.gateway_auth.lock().unwrap() = auth;
    }

    /// The user signed out since the last call.
    pub fn take_sign_out(&self) -> bool {
        self.shared.sign_out.swap(false, Ordering::SeqCst)
    }

    /// A new connection is up (and signed in, if needed): the node's per-connection mesh ledger
    /// starts empty, so it re-sends full meshes.
    pub fn on_connected(&self, addr: &str) {
        if let Ok(mut store) = self.shared.meshes.lock() {
            store.on_reconnect();
        }
        self.shared.in_flight_previews.store(0, Ordering::SeqCst);
        self.shared.link_down.store(false, Ordering::SeqCst);
        self.emit(NetEvent::Connected { addr: addr.to_string() });
        self.shared.cvar.notify_one();
    }

    /// The connection broke (read or write failed): nothing is in flight any more.
    pub fn on_link_lost(&self, reason: String) {
        self.shared.in_flight_previews.store(0, Ordering::SeqCst);
        self.shared.in_flight.store(0, Ordering::SeqCst);
        {
            let mut inbox = self.shared.inbox.lock().unwrap();
            self.shared.link_down.store(true, Ordering::SeqCst);
            inbox.latest_preview = None;
            inbox.ordered_cmds.retain(|r| {
                let lost = needs_open_document(r);
                self.shared.lost_changes.fetch_add(usize::from(lost && is_mutating_request(r)), Ordering::SeqCst);
                !lost
            });
        }
        self.emit(NetEvent::Disconnected { reason });
        self.shared.cvar.notify_all();
    }

    /// One response from the node: mesh stubs are rehydrated here (off the UI thread for a
    /// threaded transport; pointer swaps only) and meshes this client no longer holds are
    /// requested; then the UI gets it as [`NetEvent::Response`].
    pub fn on_response(&self, mut resp: ServerResponse) {
        let shared = &self.shared;
        match &mut resp {
            ServerResponse::Snapshot(snap) => {
                let missing = match shared.meshes.lock() {
                    Ok(mut store) => store.rehydrate_snapshot(snap),
                    Err(_) => Vec::new(),
                };
                if !missing.is_empty()
                    && let Ok(mut inbox) = shared.inbox.lock()
                {
                    inbox.ordered_cmds.push_front(ClientRequest::RequestMeshes { hashes: missing });
                    shared.cvar.notify_one();
                }
            }
            ServerResponse::Meshes { meshes } => {
                if let Ok(mut store) = shared.meshes.lock() {
                    store.on_meshes(meshes);
                }
            }
            _ => {}
        }
        match &resp {
            ServerResponse::PreviewUpdated { .. } => {
                let _ = shared.in_flight_previews.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
                shared.cvar.notify_one();
            }
            ServerResponse::Snapshot { .. } | ServerResponse::StepExported { .. } | ServerResponse::FileExported { .. } | ServerResponse::Error { .. } => {
                shared.in_flight.store(0, Ordering::SeqCst);
            }
            // Appearance deltas arrive in < 1 ms and wake the UI immediately (`emit`).
            ServerResponse::PartAppearanceUpdated { .. } => {}
            _ => {}
        }
        self.emit(NetEvent::Response(resp));
        let _ = shared.in_flight.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
    }

    /// Blocks until there is a request to write; `None` once the handle is dropped or `alive()`
    /// turns `false` (wake it with [`Self::notify_all`]). Ordered requests go first; the latest
    /// preview goes only while no other preview is unanswered.
    pub fn next_request(&self, alive: &dyn Fn() -> bool) -> Option<ClientRequest> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        loop {
            if inbox.closed || !alive() {
                return None;
            }
            if let Some(req) = self.pop(&mut inbox) {
                return Some(req);
            }
            inbox = self.shared.cvar.wait(inbox).unwrap();
        }
    }

    /// Non-blocking [`Self::next_request`] (for transports without a thread of their own).
    pub fn try_next_request(&self) -> Option<ClientRequest> {
        let mut inbox = self.shared.inbox.lock().unwrap();
        if inbox.closed {
            return None;
        }
        self.pop(&mut inbox)
    }

    fn pop(&self, inbox: &mut WorkerInbox) -> Option<ClientRequest> {
        let req = if let Some(cmd) = inbox.ordered_cmds.pop_front() {
            cmd
        } else if self.shared.in_flight_previews.load(Ordering::SeqCst) == 0
            && let Some(preview) = inbox.latest_preview.take()
        {
            self.shared.in_flight_previews.fetch_add(1, Ordering::SeqCst);
            ClientRequest::SetPreviewFeature { feature: preview }
        } else {
            return None;
        };
        if is_heavy_request(&req) {
            self.shared.in_flight.fetch_add(1, Ordering::SeqCst);
        }
        Some(req)
    }
}

/// `true` for requests that change the document: everything except reads, exports, presence,
/// rollback, preview, mesh and cloud / sync traffic. The same list the node refuses for
/// read-only sessions (`inventia-server` `node.rs` `is_mutating`).
pub fn is_mutating_request(req: &ClientRequest) -> bool {
    !matches!(
        req,
        ClientRequest::Ping
            | ClientRequest::GetSnapshot
            | ClientRequest::SelectTab { .. }
            | ClientRequest::SetPreviewFeature { .. }
            | ClientRequest::ExportStep { .. }
            | ClientRequest::ExportSelectedStep { .. }
            | ClientRequest::ExportFaceDxf { .. }
            | ClientRequest::ExportDrawing { .. }
            | ClientRequest::InspectBodies { .. }
            | ClientRequest::RequestPeersList
            | ClientRequest::Materials(_)
            | ClientRequest::Introduce { .. }
            | ClientRequest::SpectatePeer { .. }
            | ClientRequest::SendViewportState { .. }
            | ClientRequest::SetRollback { .. }
            | ClientRequest::Cloud(_)
            | ClientRequest::Sync(_)
            | ClientRequest::RequestMeshes { .. }
            | ClientRequest::CancelWork
    )
}

/// Means something only to the document that is open on this connection.
fn needs_open_document(req: &ClientRequest) -> bool {
    !matches!(req, ClientRequest::Ping | ClientRequest::Cloud(_) | ClientRequest::Sync(_) | ClientRequest::GatewayAuth(_))
}

fn is_document_mutation(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::UpsertPlane { .. }
            | ClientRequest::UpsertSketch { .. }
            | ClientRequest::AddExtrude { .. }
            | ClientRequest::UpdateExtrude { .. }
            | ClientRequest::AddRevolve { .. }
            | ClientRequest::UpdateRevolve { .. }
            | ClientRequest::UpsertFeature { .. }
            | ClientRequest::DeleteFeature { .. }
            | ClientRequest::DeleteItems { .. }
            | ClientRequest::InsertSubassembly { .. }
            | ClientRequest::DetachSubassembly { .. }
            | ClientRequest::RenameVariable { .. }
            | ClientRequest::ReplicateInstance { .. }
            | ClientRequest::ClearDocument
            | ClientRequest::Undo
            | ClientRequest::Redo
            | ClientRequest::ReorderFeature { .. }
            | ClientRequest::SetRollback { .. }
            | ClientRequest::SetPartColor { .. }
            | ClientRequest::SetPartMaterial { .. }
            | ClientRequest::SetPartTransparency { .. }
            | ClientRequest::RenamePart { .. }
            | ClientRequest::RenameFeature { .. }
            | ClientRequest::IsolatePart { .. }
            | ClientRequest::ImportStep { .. }
            | ClientRequest::SelectTab { .. }
            | ClientRequest::CreateTab { .. }
            | ClientRequest::RenameTab { .. }
            | ClientRequest::DeleteTab { .. }
            | ClientRequest::UpsertAssemblyInstance { .. }
            | ClientRequest::UpsertAssemblyInstances { .. }
            | ClientRequest::DeleteAssemblyInstance { .. }
            | ClientRequest::UpsertVariables { .. }
            | ClientRequest::UpsertMateReference { .. }
            | ClientRequest::DeleteMateReference { .. }
            | ClientRequest::UpsertAssemblyMate { .. }
            | ClientRequest::DeleteAssemblyMate { .. }
            | ClientRequest::UpsertFolder { .. }
            | ClientRequest::DeleteFolder { .. }
            | ClientRequest::CreateVersion { .. }
            | ClientRequest::CreateBranch { .. }
            | ClientRequest::SwitchBranch { .. }
            | ClientRequest::RestoreHistoryEntry { .. }
            | ClientRequest::MergeBranch { .. }
            | ClientRequest::RegisterCustomScript { .. }
    )
}

/// Requests counted by [`RpcClientHandle::is_busy`] until the node answers.
fn is_heavy_request(req: &ClientRequest) -> bool {
    matches!(
        req,
        ClientRequest::ImportStep { .. }
            | ClientRequest::ExportStep { .. }
            | ClientRequest::ExportSelectedStep { .. }
            | ClientRequest::ExportFaceDxf { .. }
            | ClientRequest::UpsertFeature { .. }
            | ClientRequest::AddExtrude { .. }
            | ClientRequest::UpdateExtrude { .. }
            | ClientRequest::AddRevolve { .. }
            | ClientRequest::UpdateRevolve { .. }
    )
}
