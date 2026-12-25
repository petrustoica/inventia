#![forbid(unsafe_code)]
//! The side of an open document that never waits for the engine: who is connected, what each tab
//! looked like last, and what is being computed.
//!
//! While the engine computes, other clients open the document, change tabs, leave and cancel
//! through this. What they are shown meanwhile is marked `computing`; [`CollabHub::finish`]
//! sends them the current state.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use inventia_kernel::work::Work;
use inventia_protocol::cloud::{DocumentInfo, OpenTarget};
use inventia_protocol::{ConnectedPeerInfo, DocumentSnapshot, MeshHash, ServerResponse, SharedMesh, StudioTabId, StudioTabSummary, WorkProgress};

use inventia_vault::DocRecord;

use crate::ServerEngine;

/// Work shorter than this is not reported.
const REPORT_AFTER: Duration = Duration::from_millis(700);

struct Client {
    active_tab_id: StudioTabId,
    sender: mpsc::Sender<ServerResponse>,
    email: String,
    spectating_target: Option<u64>,
    agent: bool,
    /// What it last said it looks at (a `SpectateFrame`), for who starts to follow it.
    last_view: Option<ServerResponse>,
}

/// What a client that opens the document is told first.
#[derive(Clone)]
pub struct Opened {
    pub info: DocumentInfo,
    pub target: OpenTarget,
    pub read_only: bool,
    pub branch: String,
    pub record: DocRecord,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkKind {
    /// The document is being opened; wanted only as long as somebody waits for it.
    Loading,
    Edit,
    /// Of the feature being edited: the next preview replaces it.
    Preview,
    Other,
}

struct Running {
    work: Arc<Work>,
    kind: WorkKind,
    what: String,
    /// 0 = nobody in particular.
    client_id: u64,
    /// Somebody pressed Cancel (not: nobody waits any more).
    by_user: bool,
}

#[derive(Default)]
struct State {
    clients: HashMap<u64, Client>,
    next_client_id: u64,
    last: HashMap<StudioTabId, DocumentSnapshot>,
    tabs: Vec<StudioTabSummary>,
    default_tab: Option<StudioTabId>,
    opened: Option<Opened>,
    /// What the engine computes.
    running: Option<Running>,
    /// Computed without the engine, oldest first.
    beside: Vec<Running>,
    /// Shown an older state because the engine was busy.
    outdated: HashSet<u64>,
    reported: bool,
}

impl State {
    /// What clients are told about, and what Cancel stops.
    fn shown(&self) -> Option<&Running> {
        self.running.iter().filter(|r| r.work.since.elapsed() >= REPORT_AFTER).chain(&self.beside).chain(&self.running).next()
    }

    /// Nothing worth telling is computed any more.
    fn tell_done(&mut self) {
        if self.shown().is_none_or(|r| r.work.since.elapsed() < REPORT_AFTER) && std::mem::take(&mut self.reported) {
            for c in self.clients.values() {
                let _ = c.sender.send(ServerResponse::Progress(None));
            }
        }
    }
}

/// Something computed without the engine, until this is dropped.
pub struct Beside<'a> {
    hub: &'a CollabHub,
    work: Arc<Work>,
}

impl Beside<'_> {
    pub fn work(&self) -> &Arc<Work> {
        &self.work
    }
}

impl Drop for Beside<'_> {
    fn drop(&mut self) {
        let mut s = self.hub.lock();
        s.beside.retain(|r| !Arc::ptr_eq(&r.work, &self.work));
        s.tell_done();
    }
}

#[derive(Default)]
pub struct CollabHub {
    state: Mutex<State>,
    idle: Condvar,
}

impl CollabHub {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    // ---- clients ----

    pub fn register(&self, active_tab_id: StudioTabId, sender: mpsc::Sender<ServerResponse>) -> u64 {
        let id = self.lock().next_client_id.max(1);
        self.register_with_id(id, active_tab_id, sender, "engineer@inventia.cad".to_string());
        id
    }

    /// Register with a node-global client id (connections move between sessions).
    pub fn register_with_id(&self, id: u64, active_tab_id: StudioTabId, sender: mpsc::Sender<ServerResponse>, email: String) {
        let mut s = self.lock();
        s.next_client_id = s.next_client_id.max(id + 1);
        s.clients.insert(id, Client { active_tab_id, sender, email, spectating_target: None, agent: false, last_view: None });
    }

    /// The client left. What only it waited for is stopped.
    pub fn unregister(&self, client_id: u64) {
        let mut s = self.lock();
        s.clients.remove(&client_id);
        s.outdated.remove(&client_id);
        for c in s.clients.values_mut() {
            if c.spectating_target == Some(client_id) {
                c.spectating_target = None;
            }
        }
        if let Some(r) = &s.running
            && (r.kind == WorkKind::Preview && r.client_id == client_id || r.kind == WorkKind::Loading && s.clients.is_empty())
        {
            r.work.cancel();
        }
        for r in s.beside.iter().filter(|r| r.client_id == client_id) {
            r.work.cancel();
        }
    }

    pub fn contains(&self, client_id: u64) -> bool {
        self.lock().clients.contains_key(&client_id)
    }

    pub fn client_ids(&self) -> Vec<u64> {
        self.lock().clients.keys().copied().collect()
    }

    pub fn client_count(&self) -> u32 {
        self.lock().clients.len() as u32
    }

    pub fn email_of(&self, client_id: u64) -> Option<String> {
        self.lock().clients.get(&client_id).map(|c| c.email.clone())
    }

    pub fn set_active_tab(&self, client_id: u64, tab_id: StudioTabId) {
        if let Some(c) = self.lock().clients.get_mut(&client_id) {
            c.active_tab_id = tab_id;
        }
    }

    pub fn set_email(&self, client_id: u64, email: String) {
        if let Some(c) = self.lock().clients.get_mut(&client_id) {
            c.email = email;
        }
    }

    pub fn set_agent(&self, client_id: u64, agent: bool) {
        if let Some(c) = self.lock().clients.get_mut(&client_id) {
            c.agent = agent;
        }
    }

    /// Follows what `target` looks at, beginning with what it looks at now.
    pub fn set_spectating(&self, client_id: u64, target: Option<u64>) {
        let mut s = self.lock();
        let now = target.and_then(|t| s.clients.get(&t)).and_then(|t| t.last_view.clone());
        if let Some(c) = s.clients.get_mut(&client_id) {
            c.spectating_target = target;
            if let Some(view) = now {
                let _ = c.sender.send(view);
            }
        }
    }

    // ---- sending ----

    pub fn send_to_all(&self, resp: &ServerResponse) {
        for c in self.lock().clients.values() {
            let _ = c.sender.send(resp.clone());
        }
    }

    pub fn send_to(&self, client_id: u64, resp: ServerResponse) {
        if let Some(c) = self.lock().clients.get(&client_id) {
            let _ = c.sender.send(resp);
        }
    }

    pub fn broadcast_response_to_others(&self, exclude_client_id: u64, resp: ServerResponse) {
        for (id, c) in &self.lock().clients {
            if *id != exclude_client_id {
                let _ = c.sender.send(resp.clone());
            }
        }
    }

    pub fn build_peers_list(&self) -> Vec<ConnectedPeerInfo> {
        peers(&self.lock())
    }

    pub fn broadcast_peers_list(&self) {
        let s = self.lock();
        let peers = peers(&s);
        for (id, c) in &s.clients {
            let spectator_count_for_you = s.clients.values().filter(|o| o.spectating_target == Some(*id)).count() as u32;
            let _ = c.sender.send(ServerResponse::PeersListUpdated { peers: peers.clone(), your_client_id: *id, spectator_count_for_you });
        }
    }

    pub fn forward_spectate_frame(&self, source_client_id: u64, frame: ServerResponse) {
        let mut s = self.lock();
        for c in s.clients.values().filter(|c| c.spectating_target == Some(source_client_id)) {
            let _ = c.sender.send(frame.clone());
        }
        if let Some(c) = s.clients.get_mut(&source_client_id) {
            c.last_view = Some(frame);
        }
    }

    pub fn broadcast_snapshot_to_all(&self, engine: &ServerEngine) {
        self.broadcast_snapshots(None, engine);
    }

    pub fn broadcast_snapshot_to_others(&self, exclude_client_id: u64, engine: &ServerEngine) {
        self.broadcast_snapshots(Some(exclude_client_id), engine);
    }

    /// One snapshot per distinct active tab; clients share it (meshes are `Arc`s, so the
    /// per-client copy is shallow; each connection writer stubs meshes its client holds).
    fn broadcast_snapshots(&self, exclude: Option<u64>, engine: &ServerEngine) {
        let to: Vec<(u64, StudioTabId)> = self.lock().clients.iter().filter(|(id, _)| Some(**id) != exclude).map(|(id, c)| (*id, c.active_tab_id)).collect();
        let mut built: HashMap<StudioTabId, DocumentSnapshot> = HashMap::new();
        for (id, tab) in to {
            let snap = built.entry(tab).or_insert_with(|| self.snapshot(engine, tab));
            self.send_to(id, ServerResponse::Snapshot(Box::new(snap.clone())));
        }
    }

    // ---- what was shown last ----

    /// The tab as it is now (also kept for those who ask while the engine is busy).
    pub fn snapshot(&self, engine: &ServerEngine, tab: StudioTabId) -> DocumentSnapshot {
        let snap = engine.snapshot_for_tab(tab, self.client_count());
        self.remember(&snap);
        snap
    }

    pub fn remember(&self, snap: &DocumentSnapshot) {
        let mut s = self.lock();
        s.tabs.clone_from(&snap.tabs);
        s.last.retain(|id, _| snap.tabs.iter().any(|t| t.id == *id));
        if let (Some(o), Some(d)) = (&mut s.opened, &snap.document) {
            o.info = d.clone();
            o.read_only = snap.read_only;
        }
        s.last.insert(snap.active_tab_id, snap.clone());
    }

    /// Changes what is kept of a tab and shows it to those who look at it meanwhile.
    pub fn amend(&self, tab: StudioTabId, change: impl FnOnce(&mut DocumentSnapshot)) {
        let mut s = self.lock();
        let Some(snap) = s.last.get_mut(&tab) else { return };
        change(snap);
        let mut snap = snap.clone();
        snap.computing = true;
        for (_, c) in s.clients.iter().filter(|(id, c)| c.active_tab_id == tab && s.outdated.contains(id)) {
            let _ = c.sender.send(ServerResponse::Snapshot(Box::new(snap.clone())));
        }
    }

    pub fn set_opened(&self, opened: Opened) {
        self.lock().opened = Some(opened);
    }

    pub fn opened(&self) -> Option<Opened> {
        self.lock().opened.clone()
    }

    pub fn has_tab(&self, tab: StudioTabId) -> bool {
        self.lock().tabs.iter().any(|t| t.id == tab)
    }

    /// The tab a client without a wish is shown.
    pub fn first_tab(&self) -> StudioTabId {
        let s = self.lock();
        s.default_tab.filter(|d| s.tabs.iter().any(|t| t.id == *d)).or(s.tabs.first().map(|t| t.id)).unwrap_or_default()
    }

    pub fn set_default_tab(&self, tab: StudioTabId) {
        self.lock().default_tab = Some(tab);
    }

    pub fn tab_name(&self, tab: StudioTabId) -> String {
        self.lock().tabs.iter().find(|t| t.id == tab).map(|t| t.name.clone()).unwrap_or_default()
    }

    /// Meshes with these hashes among what was shown.
    pub fn find_meshes(&self, hashes: &[MeshHash]) -> Vec<SharedMesh> {
        let mut wanted: HashSet<MeshHash> = hashes.iter().copied().filter(|h| *h != 0).collect();
        let s = self.lock();
        let all = s.last.values().flat_map(|d| d.parts.iter().map(|p| &p.mesh).chain(d.part_catalog.iter().map(|c| &c.part.mesh)));
        all.filter(|m| !m.is_empty() && !m.is_stub() && wanted.remove(&m.content_hash())).cloned().collect()
    }

    // ---- computing ----

    /// The engine (whose lock the caller holds) starts to compute.
    pub fn begin(&self, kind: WorkKind, what: impl Into<String>, client_id: u64) -> Arc<Work> {
        let work = Arc::new(Work::default());
        self.lock().running = Some(Running { work: Arc::clone(&work), kind, what: what.into(), client_id, by_user: false });
        work
    }

    /// `work` of `client_id` goes on without the engine.
    pub fn begin_beside(&self, what: impl Into<String>, client_id: u64, work: Arc<Work>) -> Beside<'_> {
        self.lock().beside.push(Running { work: Arc::clone(&work), kind: WorkKind::Other, what: what.into(), client_id, by_user: false });
        Beside { hub: self, work }
    }

    /// The engine is done (its lock is still held): whoever saw an older state meanwhile gets
    /// the current one.
    pub fn finish(&self, engine: &ServerEngine) {
        loop {
            let outdated = {
                let mut s = self.lock();
                if s.outdated.is_empty() {
                    self.idle(&mut s);
                    return;
                }
                std::mem::take(&mut s.outdated)
            };
            for id in outdated {
                let tab = self.lock().clients.get(&id).map(|c| c.active_tab_id);
                if let Some(tab) = tab {
                    let snap = self.snapshot(engine, tab);
                    self.send_to(id, ServerResponse::Snapshot(Box::new(snap)));
                }
            }
        }
    }

    /// [`Self::finish`] without a usable engine (it panicked).
    pub fn give_up(&self) {
        self.idle(&mut self.lock());
    }

    fn idle(&self, s: &mut State) {
        s.running = None;
        s.tell_done();
        self.idle.notify_all();
    }

    pub fn is_busy(&self) -> bool {
        self.lock().running.is_some()
    }

    /// Computing for longer than `d` already.
    pub fn busy_for(&self, d: Duration) -> bool {
        self.lock().running.as_ref().is_some_and(|r| r.work.since.elapsed() >= d)
    }

    /// Waits at most `limit` for the engine to be done.
    pub fn wait_idle(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        let mut s = self.lock();
        while s.running.is_some() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            s = self.idle.wait_timeout(s, left).unwrap_or_else(|p| p.into_inner()).0;
        }
        true
    }

    /// Shows a client the tab as it was last, because the engine is busy; the current state
    /// follows. `false` when the engine is free (ask it) or the tab was never shown.
    pub fn show_last(&self, client_id: u64, tab: StudioTabId) -> bool {
        let mut s = self.lock();
        if s.running.is_none() {
            return false;
        }
        let Some(mut snap) = s.last.get(&tab).cloned() else { return false };
        snap.computing = true;
        s.outdated.insert(client_id);
        let Some(c) = s.clients.get_mut(&client_id) else { return false };
        c.active_tab_id = tab;
        c.sender.send(ServerResponse::Snapshot(Box::new(snap))).is_ok()
    }

    pub fn stopped_by_user(&self) -> bool {
        self.lock().running.as_ref().is_some_and(|r| r.by_user)
    }

    /// The client gets the current state when the engine is done.
    pub fn mark_outdated(&self, client_id: u64) {
        self.lock().outdated.insert(client_id);
    }

    /// Stops what is computed now, for `client_id`. Someone who may only look can stop only
    /// what they started.
    pub fn cancel(&self, client_id: u64) -> Result<(), String> {
        let mut s = self.lock();
        let only_looks = s.opened.as_ref().is_some_and(|o| o.read_only);
        let Some(work) = s.shown().map(|r| Arc::clone(&r.work)) else { return Ok(()) };
        let State { running, beside, .. } = &mut *s;
        let Some(r) = running.iter_mut().chain(beside).find(|r| Arc::ptr_eq(&r.work, &work)) else { return Ok(()) };
        if r.client_id != client_id && r.kind != WorkKind::Loading && only_looks {
            return Err("You may only look at this document: what others compute goes on".into());
        }
        log::info!("Client {client_id} stopped \"{}\" after {:.1} s", r.what, r.work.since.elapsed().as_secs_f64());
        r.by_user = true;
        r.work.cancel();
        Ok(())
    }

    /// A newer request of this client makes its running preview useless.
    pub fn cancel_preview(&self, client_id: u64) {
        if let Some(r) = &self.lock().running
            && r.kind == WorkKind::Preview
            && r.client_id == client_id
        {
            r.work.cancel();
        }
    }

    /// Tells everybody how far a long computation is. Called regularly.
    pub fn report(&self) {
        let mut s = self.lock();
        let Some(r) = s.shown().filter(|r| r.work.since.elapsed() >= REPORT_AFTER) else { return };
        let (step, done, total) = r.work.progress();
        let progress = WorkProgress {
            what: r.what.clone(),
            client_id: r.client_id,
            by: s.clients.get(&r.client_id).map(|c| c.email.clone()),
            step,
            done,
            total,
            seconds: r.work.since.elapsed().as_secs_f32(),
            stopping: r.work.is_cancelled(),
        };
        s.reported = true;
        for c in s.clients.values() {
            let _ = c.sender.send(ServerResponse::Progress(Some(progress.clone())));
        }
    }
}

fn peers(s: &State) -> Vec<ConnectedPeerInfo> {
    let mut list: Vec<ConnectedPeerInfo> = s
        .clients
        .iter()
        .map(|(id, c)| ConnectedPeerInfo {
            client_id: *id,
            email: c.email.clone(),
            active_tab_id: c.active_tab_id,
            active_tab_name: s.tabs.iter().find(|t| t.id == c.active_tab_id).map_or_else(|| "Unknown Tab".into(), |t| t.name.clone()),
            agent: c.agent,
        })
        .collect();
    list.sort_by_key(|p| p.client_id);
    list
}
