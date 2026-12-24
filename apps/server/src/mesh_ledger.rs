#![forbid(unsafe_code)]
//! Per-connection mesh de-duplication ("mesh transfer once").
//!
//! Every node connection owns one [`MeshLedger`]: the set of mesh content hashes that were
//! already written to that client. The connection's writer thread runs [`MeshLedger::prepare`]
//! on every outgoing response just before serializing it: meshes the client already received
//! are replaced by stubs (hash + bounds + counts), new ones are sent in full and recorded.
//! Because it runs at the single point where bytes leave for that client, no request handler
//! or broadcast path needs to know about it, and a reconnect (new connection) starts empty.
//!
//! The ledger keeps `Weak` handles so a client that lost a mesh (`RequestMeshes`) can be
//! served from whatever is still alive on the node without searching the engines. Every stub
//! re-points its entry at the allocation it was made from, and the meshes stubbed by the last
//! [`RECENT_RESPONSES`] responses are held strongly: a stub the client cannot resolve can always
//! be answered even if the part was rebuilt or removed right after the stub was written.

use std::collections::{HashMap, VecDeque};

use inventia_protocol::{MeshHash, ServerResponse, SharedMesh, WeakMesh};

const MIN_PRUNE_AT: usize = 4096;
/// Responses whose stubbed meshes stay strongly referenced (see the module docs).
pub const RECENT_RESPONSES: usize = 2;

pub struct MeshLedger {
    sent: HashMap<MeshHash, WeakMesh>,
    prune_at: usize,
    /// Meshes stubbed by the most recent responses (strong; bounded by RECENT_RESPONSES).
    recent: VecDeque<Vec<SharedMesh>>,
    /// Statistics (tests / logging).
    pub full_sent: u64,
    pub stubs_sent: u64,
}

impl Default for MeshLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl MeshLedger {
    pub fn new() -> Self {
        Self { sent: HashMap::new(), prune_at: MIN_PRUNE_AT, recent: VecDeque::new(), full_sent: 0, stubs_sent: 0 }
    }

    pub fn knows(&self, h: MeshHash) -> bool {
        self.sent.contains_key(&h)
    }

    pub fn len(&self) -> usize {
        self.sent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }

    fn record(&mut self, m: &SharedMesh) {
        let h = m.content_hash();
        if h == 0 {
            return;
        }
        self.sent.insert(h, m.downgrade());
        self.full_sent += 1;
        if self.sent.len() > self.prune_at {
            // Forget meshes that died on the node (old geometry): if identical content comes
            // back it is simply sent in full again.
            self.sent.retain(|_, w| w.is_alive());
            self.prune_at = (self.sent.len() * 2).max(MIN_PRUNE_AT);
        }
    }

    /// Stub or record one mesh; stubbed originals are collected in `kept`.
    fn dedupe(&mut self, m: &mut SharedMesh, kept: &mut Vec<SharedMesh>) {
        if m.is_empty() || m.is_stub() {
            return;
        }
        let h = m.content_hash();
        if h == 0 {
            return;
        }
        if let Some(w) = self.sent.get_mut(&h) {
            // Same content, possibly a new allocation (rebuild / undo): point the entry at the
            // live one so `RequestMeshes` can still be served from it.
            if !w.is_alive() {
                *w = m.downgrade();
            }
            kept.push(m.clone());
            *m = m.to_stub();
            self.stubs_sent += 1;
        } else {
            self.record(m);
        }
    }

    /// Rewrite `resp` for this connection (see the module docs). `Meshes` answers are always
    /// full and recorded; everything else carrying part meshes is de-duplicated.
    pub fn prepare(&mut self, resp: &mut ServerResponse) {
        match resp {
            ServerResponse::Snapshot(snap) => {
                let mut kept = Vec::new();
                for p in &mut snap.parts {
                    self.dedupe(&mut p.mesh, &mut kept);
                }
                for e in &mut snap.part_catalog {
                    self.dedupe(&mut e.part.mesh, &mut kept);
                }
                // Rotate on EVERY snapshot (even stub-free ones) so replaced models are released.
                self.recent.push_back(kept);
                while self.recent.len() > RECENT_RESPONSES {
                    self.recent.pop_front();
                }
            }
            ServerResponse::Meshes { meshes } => {
                for m in meshes.iter() {
                    if !m.is_stub() && !m.is_empty() {
                        self.record(m);
                    }
                }
            }
            _ => {}
        }
    }

    /// The client reported it lacks `hashes`: forget them (so they are sent in full again) and
    /// return those still alive on the node plus the hashes that must be looked up elsewhere.
    pub fn take_requested(&mut self, hashes: &[MeshHash]) -> (Vec<SharedMesh>, Vec<MeshHash>) {
        let mut found = Vec::new();
        let mut missing = Vec::new();
        for &h in hashes {
            let live = self.sent.remove(&h).and_then(|w| w.upgrade());
            let held = || self.recent.iter().flatten().find(|m| m.content_hash() == h).cloned();
            match live.or_else(held) {
                Some(m) => found.push(m),
                None => missing.push(h),
            }
        }
        (found, missing)
    }
}
