#![forbid(unsafe_code)]
//! [`SharedMesh`]: an `Arc`-shared, content-hashed part mesh.
//!
//! * Cloning is O(1) (snapshots, catalogs, undo copies and per-client broadcasts share one
//!   allocation).
//! * The 128-bit content hash (BLAKE3 over every mesh array) is computed lazily **once per mesh
//!   allocation** and cached inside the `Arc`; every clone sees it. Mutating through
//!   [`DerefMut`] / [`SharedMesh::make_mut`] copies-on-write and invalidates the hash, so it can
//!   never go stale.
//! * On the wire a mesh is `(hash, stub, mesh)`. A **stub** carries only the hash, bounds and
//!   element counts (empty arrays): the node sends it to a connection that already received the
//!   full mesh; the client rehydrates it from its hash-keyed mesh store (or asks for it with
//!   `ClientRequest::RequestMeshes`).

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, OnceLock, Weak};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::scene::{BRepSceneMesh, FaceSurfaceKind};

/// Content hash of a mesh. `0` = no hash (empty mesh / legacy).
pub type MeshHash = u128;

/// Element counts of a stubbed mesh (the arrays themselves are not sent).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshStubInfo {
    pub vertex_count: u32,
    pub index_count: u32,
    pub face_count: u32,
    pub edge_count: u32,
}

struct MeshData {
    mesh: BRepSceneMesh,
    hash: OnceLock<MeshHash>,
    stub: Option<MeshStubInfo>,
}

impl Clone for MeshData {
    fn clone(&self) -> Self {
        let hash = OnceLock::new();
        if let Some(&h) = self.hash.get() {
            let _ = hash.set(h);
        }
        Self { mesh: self.mesh.clone(), hash, stub: self.stub }
    }
}

/// Shared, content-hashed part mesh (see the module docs).
#[derive(Clone)]
pub struct SharedMesh(Arc<MeshData>);

/// Weak handle to a [`SharedMesh`] (does not keep the mesh alive).
#[derive(Clone, Default)]
pub struct WeakMesh(Weak<MeshData>);

impl WeakMesh {
    pub fn upgrade(&self) -> Option<SharedMesh> {
        self.0.upgrade().map(SharedMesh)
    }
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

fn mesh_is_empty(m: &BRepSceneMesh) -> bool {
    m.positions_mm.is_empty() && m.indices.is_empty() && m.edges.is_empty() && m.faces.is_empty()
}

/// Full BLAKE3 content hash of a mesh (128-bit, never 0 for a non-empty mesh).
pub fn compute_mesh_hash(m: &BRepSceneMesh) -> MeshHash {
    if mesh_is_empty(m) {
        return 0;
    }
    let mut h = blake3::Hasher::new();
    let len = |h: &mut blake3::Hasher, n: usize| {
        h.update(&(n as u64).to_le_bytes());
    };
    len(&mut h, m.positions_mm.len());
    h.update(bytemuck::cast_slice(&m.positions_mm));
    len(&mut h, m.normals.len());
    h.update(bytemuck::cast_slice(&m.normals));
    len(&mut h, m.vertex_face_ids.len());
    h.update(bytemuck::cast_slice(&m.vertex_face_ids));
    len(&mut h, m.indices.len());
    h.update(bytemuck::cast_slice(&m.indices));
    len(&mut h, m.faces.len());
    for f in &m.faces {
        h.update(&f.face_id.to_le_bytes());
        h.update(&f.area_mm2.to_bits().to_le_bytes());
        match f.kind {
            FaceSurfaceKind::Plane { origin, normal } => {
                h.update(&[1]);
                for v in origin.to_array().into_iter().chain(normal.to_array()) {
                    h.update(&v.to_bits().to_le_bytes());
                }
            }
            FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => {
                h.update(&[2]);
                for v in axis_origin.to_array().into_iter().chain(axis_dir.to_array()).chain([radius_mm]) {
                    h.update(&v.to_bits().to_le_bytes());
                }
            }
            FaceSurfaceKind::Other => {
                h.update(&[3]);
            }
        }
    }
    for list in [&m.face_makers, &m.edge_makers] {
        len(&mut h, list.len());
        for (id, maker) in list {
            h.update(&id.to_le_bytes());
            h.update(&maker.to_le_bytes());
        }
    }
    len(&mut h, m.smooth_edges.len());
    for id in &m.smooth_edges {
        h.update(&id.to_le_bytes());
    }
    len(&mut h, m.edges.len());
    for e in &m.edges {
        h.update(&e.edge_id.to_le_bytes());
        h.update(&e.part_id.to_le_bytes());
        h.update(&e.local_edge_index.to_le_bytes());
        len(&mut h, e.points_mm.len());
        h.update(bytemuck::cast_slice(&e.points_mm));
    }
    match m.bounds {
        Some(b) => {
            h.update(&[1]);
            h.update(bytemuck::cast_slice(&b.min.to_array()));
            h.update(bytemuck::cast_slice(&b.max.to_array()));
        }
        None => {
            h.update(&[0]);
        }
    }
    let bytes = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes.as_bytes()[..16]);
    let v = u128::from_le_bytes(out);
    if v == 0 { 1 } else { v }
}

impl SharedMesh {
    pub fn new(mesh: BRepSceneMesh) -> Self {
        Self(Arc::new(MeshData { mesh, hash: OnceLock::new(), stub: None }))
    }

    /// Content hash (computed once per allocation, then cached). `0` for an empty mesh.
    pub fn content_hash(&self) -> MeshHash {
        *self.0.hash.get_or_init(|| compute_mesh_hash(&self.0.mesh))
    }

    /// The hash if it was already computed (or received), without computing it.
    pub fn known_hash(&self) -> Option<MeshHash> {
        self.0.hash.get().copied()
    }

    /// `true` for a wire stub: arrays are empty, only hash / bounds / counts are valid.
    pub fn is_stub(&self) -> bool {
        self.0.stub.is_some()
    }

    pub fn stub_info(&self) -> Option<MeshStubInfo> {
        self.0.stub
    }

    /// `true` when the mesh has no geometry at all (never stubbed, never stored).
    pub fn is_empty(&self) -> bool {
        self.0.stub.is_none() && mesh_is_empty(&self.0.mesh)
    }

    /// Stub of this mesh: same hash, bounds and counts, no arrays.
    pub fn to_stub(&self) -> SharedMesh {
        if self.is_stub() {
            return self.clone();
        }
        let m = &self.0.mesh;
        let hash = OnceLock::new();
        let _ = hash.set(self.content_hash());
        SharedMesh(Arc::new(MeshData {
            mesh: BRepSceneMesh { bounds: m.bounds, ..Default::default() },
            hash,
            stub: Some(MeshStubInfo {
                vertex_count: m.positions_mm.len() as u32,
                index_count: m.indices.len() as u32,
                face_count: m.faces.len() as u32,
                edge_count: m.edges.len() as u32,
            }),
        }))
    }

    pub fn ptr_eq(a: &SharedMesh, b: &SharedMesh) -> bool {
        Arc::ptr_eq(&a.0, &b.0)
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }

    pub fn downgrade(&self) -> WeakMesh {
        WeakMesh(Arc::downgrade(&self.0))
    }

    /// Approximate heap size of the mesh arrays in bytes.
    pub fn approx_bytes(&self) -> usize {
        let m = &self.0.mesh;
        m.positions_mm.len() * 12
            + m.normals.len() * 12
            + m.vertex_face_ids.len() * 4
            + m.indices.len() * 4
            + m.faces.len() * std::mem::size_of::<crate::scene::FaceDescriptor>()
            + m.edges.iter().map(|e| 24 + e.points_mm.len() * 12).sum::<usize>()
    }

    /// Mutable access (copy-on-write when shared). Invalidates the cached hash and the stub
    /// flag.
    pub fn make_mut(&mut self) -> &mut BRepSceneMesh {
        let d = Arc::make_mut(&mut self.0);
        d.hash = OnceLock::new();
        d.stub = None;
        &mut d.mesh
    }

    /// The plain mesh (clones the arrays only when shared).
    pub fn into_mesh(self) -> BRepSceneMesh {
        match Arc::try_unwrap(self.0) {
            Ok(d) => d.mesh,
            Err(a) => a.mesh.clone(),
        }
    }
}

impl Default for SharedMesh {
    fn default() -> Self {
        Self::new(BRepSceneMesh::default())
    }
}

impl From<BRepSceneMesh> for SharedMesh {
    fn from(mesh: BRepSceneMesh) -> Self {
        Self::new(mesh)
    }
}

impl Deref for SharedMesh {
    type Target = BRepSceneMesh;
    fn deref(&self) -> &BRepSceneMesh {
        &self.0.mesh
    }
}

impl DerefMut for SharedMesh {
    fn deref_mut(&mut self) -> &mut BRepSceneMesh {
        self.make_mut()
    }
}

impl AsRef<BRepSceneMesh> for SharedMesh {
    fn as_ref(&self) -> &BRepSceneMesh {
        &self.0.mesh
    }
}

impl PartialEq for SharedMesh {
    fn eq(&self, other: &Self) -> bool {
        if Arc::ptr_eq(&self.0, &other.0) {
            return true;
        }
        if let (Some(a), Some(b)) = (self.known_hash(), other.known_hash())
            && a != b
        {
            return false;
        }
        self.0.stub == other.0.stub && self.0.mesh == other.0.mesh
    }
}

impl fmt::Debug for SharedMesh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedMesh")
            .field("hash", &self.known_hash().map(|h| format!("{h:032x}")))
            .field("stub", &self.0.stub)
            .field("vertices", &self.0.mesh.positions_mm.len())
            .field("indices", &self.0.mesh.indices.len())
            .field("faces", &self.0.mesh.faces.len())
            .field("edges", &self.0.mesh.edges.len())
            .finish()
    }
}

#[derive(Serialize)]
struct WireRef<'a> {
    hash: MeshHash,
    stub: Option<MeshStubInfo>,
    mesh: &'a BRepSceneMesh,
}

#[derive(Deserialize)]
struct WireOwned {
    #[serde(default)]
    hash: MeshHash,
    #[serde(default)]
    stub: Option<MeshStubInfo>,
    mesh: BRepSceneMesh,
}

impl Serialize for SharedMesh {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        WireRef { hash: self.content_hash(), stub: self.0.stub, mesh: &self.0.mesh }.serialize(s)
    }
}

impl<'de> Deserialize<'de> for SharedMesh {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let w = WireOwned::deserialize(d)?;
        let hash = OnceLock::new();
        if w.hash != 0 {
            let _ = hash.set(w.hash);
        }
        // A stub without a hash is meaningless; treat it as a (bounds-only) mesh.
        let stub = if w.hash != 0 { w.stub } else { None };
        Ok(SharedMesh(Arc::new(MeshData { mesh: w.mesh, hash, stub })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::EdgePolyline;

    fn sample(seed: f32) -> BRepSceneMesh {
        BRepSceneMesh {
            positions_mm: vec![[0.0, 0.0, seed], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            vertex_face_ids: vec![1, 1, 1],
            indices: vec![0, 1, 2],
            faces: Vec::new(),
            edges: vec![EdgePolyline { edge_id: 7, part_id: 1, local_edge_index: 1, points_mm: vec![[0.0; 3], [1.0, 0.0, 0.0]] }],
            bounds: None,
            ..Default::default()
        }
    }

    #[test]
    fn hash_is_cached_shared_and_invalidated_on_mutation() {
        let a = SharedMesh::new(sample(0.0));
        let b = a.clone();
        assert!(b.known_hash().is_none());
        let h = a.content_hash();
        assert_ne!(h, 0);
        assert_eq!(b.known_hash(), Some(h), "clones share the cached hash");
        assert_eq!(SharedMesh::new(sample(0.0)).content_hash(), h, "hash is content based");
        let mut c = b.clone();
        c.positions_mm[0][2] = 5.0; // DerefMut: copy-on-write + hash reset
        assert!(c.known_hash().is_none());
        assert_ne!(c.content_hash(), h);
        assert_eq!(a.positions_mm[0][2], 0.0, "original untouched");
        assert_eq!(SharedMesh::default().content_hash(), 0);
    }

    #[test]
    fn stub_and_full_roundtrip_bincode() {
        let a = SharedMesh::new(sample(2.0));
        let bytes = bincode::serialize(&a).unwrap();
        let back: SharedMesh = bincode::deserialize(&bytes).unwrap();
        assert_eq!(back.known_hash(), Some(a.content_hash()));
        assert_eq!(*back, *a);
        assert!(!back.is_stub());

        let stub = a.to_stub();
        let sb = bincode::serialize(&stub).unwrap();
        assert!(sb.len() < bytes.len());
        let sback: SharedMesh = bincode::deserialize(&sb).unwrap();
        assert!(sback.is_stub());
        assert_eq!(sback.content_hash(), a.content_hash());
        assert_eq!(sback.stub_info().unwrap().vertex_count, 3);
        assert!(sback.positions_mm.is_empty());

        let json = serde_json::to_string(&a).unwrap();
        let jback: SharedMesh = serde_json::from_str(&json).unwrap();
        assert_eq!(jback.content_hash(), a.content_hash());
    }
}
