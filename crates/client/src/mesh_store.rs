#![forbid(unsafe_code)]
//! Client-side mesh store keyed by server content hash ("mesh transfer once").
//!
//! The node sends every part mesh in full only once per connection and stubs it afterwards
//! (hash + bounds + counts, see `inventia_protocol::shared_mesh`). The RPC reader thread runs
//! [`MeshStore::rehydrate_snapshot`] on every snapshot **before** it reaches the UI thread:
//! full meshes are remembered, stubs are replaced by the stored `Arc` (pointer copy, no array
//! copies). Stubs the store does not have are reported so the reader can send
//! `ClientRequest::RequestMeshes`; the answer (`ServerResponse::Meshes`) is fed to
//! [`MeshStore::on_meshes`] and the UI patches its snapshot with [`patch_stubs`].
//!
//! Memory: entries still referenced elsewhere (the current snapshot) are never evicted; the
//! unreferenced remainder is LRU-bounded by `budget_bytes`.

use std::collections::{HashMap, HashSet};

use inventia_protocol::{DocumentSnapshot, MeshHash, SharedMesh};

/// Unreferenced meshes kept for tab switches / undo (bytes of mesh arrays).
pub const DEFAULT_BUDGET_BYTES: usize = 512 << 20;

struct Entry {
    mesh: SharedMesh,
    bytes: usize,
    last_use: u64,
}

pub struct MeshStore {
    map: HashMap<MeshHash, Entry>,
    bytes: usize,
    budget_bytes: usize,
    tick: u64,
    /// Hashes requested from the server and not answered yet (no duplicate requests).
    requested: HashSet<MeshHash>,
}

impl Default for MeshStore {
    fn default() -> Self {
        Self::new(DEFAULT_BUDGET_BYTES)
    }
}

impl MeshStore {
    pub fn new(budget_bytes: usize) -> Self {
        Self { map: HashMap::new(), bytes: 0, budget_bytes, tick: 0, requested: HashSet::new() }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Remember a full mesh (stubs / empty meshes are ignored).
    pub fn insert(&mut self, m: &SharedMesh) {
        if m.is_stub() || m.is_empty() {
            return;
        }
        let h = m.content_hash();
        if h == 0 {
            return;
        }
        self.tick += 1;
        let tick = self.tick;
        if let Some(e) = self.map.get_mut(&h) {
            e.last_use = tick;
            return;
        }
        let bytes = m.approx_bytes();
        self.bytes += bytes;
        self.map.insert(h, Entry { mesh: m.clone(), bytes, last_use: tick });
        self.evict_if_needed();
    }

    pub fn get(&mut self, h: MeshHash) -> Option<SharedMesh> {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(&h).map(|e| {
            e.last_use = tick;
            e.mesh.clone()
        })
    }

    fn evict_if_needed(&mut self) {
        if self.bytes <= self.budget_bytes {
            return;
        }
        // Only meshes nobody else holds (strong count 1 = just this store) can go.
        let mut victims: Vec<(u64, MeshHash)> =
            self.map.iter().filter(|(_, e)| e.mesh.strong_count() == 1).map(|(h, e)| (e.last_use, *h)).collect();
        victims.sort_unstable();
        let target = self.budget_bytes / 10 * 9;
        for (_, h) in victims {
            if self.bytes <= target {
                break;
            }
            if let Some(e) = self.map.remove(&h) {
                self.bytes -= e.bytes;
            }
        }
    }

    /// Store full meshes of `snap`, replace its stubs by stored meshes. Returns the stub
    /// hashes still missing that were not requested yet (the caller requests them).
    pub fn rehydrate_snapshot(&mut self, snap: &mut DocumentSnapshot) -> Vec<MeshHash> {
        // Pass 1: full meshes first, so a stub later in the same snapshot resolves.
        for p in &snap.parts {
            self.insert(&p.mesh);
        }
        for c in &snap.part_catalog {
            self.insert(&c.part.mesh);
        }
        // Pass 2: stubs.
        let mut missing = Vec::new();
        let meshes = snap.parts.iter_mut().map(|p| &mut p.mesh).chain(snap.part_catalog.iter_mut().map(|c| &mut c.part.mesh));
        for m in meshes {
            if !m.is_stub() {
                continue;
            }
            let h = m.content_hash();
            match self.get(h) {
                Some(full) => *m = full,
                None => {
                    if self.requested.insert(h) {
                        missing.push(h);
                    }
                }
            }
        }
        missing
    }

    /// Answer of a `RequestMeshes`: store the meshes and clear the pending requests (hashes
    /// the server could not find are re-requested by the next snapshot that stubs them).
    pub fn on_meshes(&mut self, meshes: &[SharedMesh]) {
        for m in meshes {
            self.insert(m);
        }
        self.requested.clear();
    }

    /// New connection: the server starts with an empty per-connection ledger and pending
    /// requests died with the old socket.
    pub fn on_reconnect(&mut self) {
        self.requested.clear();
    }
}

/// Replace stubs in `snap` by matching meshes (UI thread, after `ServerResponse::Meshes`).
/// `O(parts + catalog)` pointer swaps. Returns `true` if anything was patched.
pub fn patch_stubs(snap: &mut DocumentSnapshot, meshes: &[SharedMesh]) -> bool {
    if meshes.is_empty() {
        return false;
    }
    let by_hash: HashMap<MeshHash, &SharedMesh> = meshes.iter().filter(|m| !m.is_stub()).map(|m| (m.content_hash(), m)).collect();
    let mut patched = false;
    let all = snap.parts.iter_mut().map(|p| &mut p.mesh).chain(snap.part_catalog.iter_mut().map(|c| &mut c.part.mesh));
    for m in all {
        if m.is_stub()
            && let Some(full) = by_hash.get(&m.content_hash())
        {
            *m = (*full).clone();
            patched = true;
        }
    }
    patched
}

/// Apply an `InstancePosesUpdated` delta. Returns `true` if the snapshot is for `tab_id` and
/// at least one instance changed.
pub fn apply_instance_poses(snap: &mut DocumentSnapshot, tab_id: u64, poses: &[inventia_protocol::InstancePose]) -> bool {
    if snap.active_tab_id != tab_id || poses.is_empty() {
        return false;
    }
    let mut changed = false;
    if poses.len() > 8 {
        let idx: HashMap<u64, usize> = snap.assembly_instances.iter().enumerate().map(|(i, x)| (x.instance_id, i)).collect();
        for (id, t, r) in poses {
            if let Some(&i) = idx.get(id) {
                let inst = &mut snap.assembly_instances[i];
                changed |= inst.translation_mm != *t || inst.rotation_deg != *r;
                inst.translation_mm = *t;
                inst.rotation_deg = *r;
            }
        }
    } else {
        for (id, t, r) in poses {
            if let Some(inst) = snap.assembly_instances.iter_mut().find(|x| x.instance_id == *id) {
                changed |= inst.translation_mm != *t || inst.rotation_deg != *r;
                inst.translation_mm = *t;
                inst.rotation_deg = *r;
            }
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::{BRepSceneMesh, PartBody};

    fn mesh(seed: f32) -> SharedMesh {
        SharedMesh::new(BRepSceneMesh {
            positions_mm: vec![[seed, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            vertex_face_ids: vec![1; 3],
            indices: vec![0, 1, 2],
            ..Default::default()
        })
    }

    fn part(id: u32, m: SharedMesh) -> PartBody {
        PartBody {
            part_id: id,
            name: String::new(),
            color_rgba: [1.0; 4],
            visible: true,
            mesh: m,
            material: None,
            mass_props: Default::default(),
            transparent: false,
            mate_references: Vec::new(),
            info: Default::default(),
        }
    }

    #[test]
    fn rehydrates_stubs_without_copying_and_requests_missing_once() {
        let a = mesh(0.0);
        let b = mesh(5.0);
        let mut store = MeshStore::default();
        let mut s1 = DocumentSnapshot { parts: vec![part(1, a.clone())], ..Default::default() };
        assert!(store.rehydrate_snapshot(&mut s1).is_empty());

        let mut s2 = DocumentSnapshot { parts: vec![part(1, a.to_stub()), part(2, b.to_stub())], ..Default::default() };
        let missing = store.rehydrate_snapshot(&mut s2);
        assert_eq!(missing, vec![b.content_hash()]);
        assert!(SharedMesh::ptr_eq(&s2.parts[0].mesh, &s1.parts[0].mesh), "stub resolved to the stored Arc");
        assert!(s2.parts[1].mesh.is_stub());
        // Still pending: not requested twice.
        let mut s3 = DocumentSnapshot { parts: vec![part(2, b.to_stub())], ..Default::default() };
        assert!(store.rehydrate_snapshot(&mut s3).is_empty());

        store.on_meshes(std::slice::from_ref(&b));
        assert!(patch_stubs(&mut s2, std::slice::from_ref(&b)));
        assert!(!s2.parts[1].mesh.is_stub());
        assert_eq!(s2.parts[1].mesh.indices.len(), 3);
    }

    #[test]
    fn eviction_keeps_referenced_meshes() {
        let mut store = MeshStore::new(1); // everything unreferenced is over budget
        let held = mesh(1.0);
        store.insert(&held);
        let gone = mesh(2.0);
        store.insert(&gone);
        let gone_hash = gone.content_hash();
        drop(gone); // only the store holds it now
        let held2 = mesh(3.0);
        store.insert(&held2); // eviction pass
        assert!(store.get(held.content_hash()).is_some());
        assert!(store.get(held2.content_hash()).is_some());
        assert!(store.get(gone_hash).is_none());
        assert_eq!(store.len(), 2);
    }
}
