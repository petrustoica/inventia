//! Snapshot -> retained-scene drawables (the desktop's `scene_sync::collect_drawables` without
//! selection, simulation and editing state): Part Studio bodies with an identity transform, or
//! assembly instances with their pose; the merged `snapshot.scene` mesh when a document has no
//! per-part bodies. Platform-neutral (unit-tested natively).

#![forbid(unsafe_code)]

use std::collections::HashMap;

use inventia_protocol::{BRepSceneMesh, DocumentSnapshot, PartBody, PartId, SharedMesh};
use inventia_render::{DrawableDesc, DrawableKind, SceneSyncInput, assembly_instance_matrix};

/// Part id of the merged `snapshot.scene` fallback mesh.
pub const SCENE_FALLBACK_PART_ID: PartId = PartId::MAX;

/// Drawables plus their index-aligned server mesh hashes and "mesh pending" flags (a wire stub
/// whose arrays have not arrived yet: the scene keeps the previous version until they do).
pub struct Drawables<'a> {
    pub drawables: Vec<DrawableDesc<'a>>,
    pub content_hashes: Vec<u64>,
    pub mesh_pending: Vec<bool>,
}

impl<'a> Drawables<'a> {
    pub fn from_snapshot(snap: &'a DocumentSnapshot) -> Self {
        let mut out = Self { drawables: Vec::new(), content_hashes: Vec::new(), mesh_pending: Vec::new() };
        let tab = snap.active_tab_id;
        if !snap.assembly_instances.is_empty() {
            let mut catalog: HashMap<(u64, PartId), &PartBody> = HashMap::new();
            let mut per_instance: HashMap<u64, &PartBody> = HashMap::new();
            for c in &snap.part_catalog {
                match c.instance_id {
                    Some(id) => {
                        per_instance.insert(id, &c.part);
                    }
                    None => {
                        catalog.insert((c.tab_id, c.part.part_id), &c.part);
                    }
                }
            }
            for inst in &snap.assembly_instances {
                let (source_tab, part) = match per_instance
                    .get(&inst.instance_id)
                    .or_else(|| catalog.get(&(inst.source_tab_id, inst.source_part_id)))
                {
                    Some(p) => (inst.source_tab_id, *p),
                    None => match snap.parts.iter().find(|p| p.part_id == inst.source_part_id) {
                        Some(p) => (tab, p),
                        None => continue,
                    },
                };
                out.push(
                    DrawableKind::Instance { instance_id: inst.instance_id },
                    source_tab,
                    part,
                    assembly_instance_matrix(inst),
                    inst.visible,
                );
            }
        } else if !snap.parts.is_empty() {
            for part in &snap.parts {
                out.push(DrawableKind::Part { tab_id: tab, part_id: part.part_id }, tab, part, glam::Mat4::IDENTITY, part.visible);
            }
        } else if !is_empty_mesh(&snap.scene) {
            out.content_hashes.push(0);
            out.mesh_pending.push(false);
            out.drawables.push(DrawableDesc {
                kind: DrawableKind::Part { tab_id: tab, part_id: SCENE_FALLBACK_PART_ID },
                source_tab: tab,
                source_part: SCENE_FALLBACK_PART_ID,
                mesh: &snap.scene,
                model: glam::Mat4::IDENTITY,
                color: [0.76, 0.80, 0.85, 1.0],
                visible: true,
                transparent: false,
                selected: false,
                highlight_edges: false,
            });
        }
        out
    }

    fn push(&mut self, kind: DrawableKind, source_tab: u64, part: &'a PartBody, model: glam::Mat4, visible: bool) {
        let pending = part.mesh.is_stub();
        let hash = mesh_key_hash(&part.mesh);
        if pending && hash == 0 {
            return; // a stub without a hash cannot be resolved
        }
        self.content_hashes.push(hash);
        self.mesh_pending.push(pending);
        self.drawables.push(DrawableDesc {
            kind,
            source_tab,
            source_part: part.part_id,
            mesh: &part.mesh,
            model,
            color: part.color_rgba,
            visible,
            transparent: part.transparent,
            selected: false,
            highlight_edges: false,
        });
    }

    /// Scene input for `generation` (bump it whenever the snapshot or its meshes changed).
    pub fn sync_input(&self, generation: u64) -> SceneSyncInput<'_> {
        SceneSyncInput {
            generation,
            drawables: self.drawables.clone(),
            selected_faces: &[],
            selected_edges: &[],
            content_hashes: &self.content_hashes,
            mesh_pending: &self.mesh_pending,
        }
    }
}

/// Server content hash folded to the 64-bit `MeshKey` fingerprint (`0` = unknown).
fn mesh_key_hash(m: &SharedMesh) -> u64 {
    match m.known_hash() {
        Some(h) if h != 0 => {
            let f = (h as u64) ^ ((h >> 64) as u64);
            if f == 0 { 1 } else { f }
        }
        _ => 0,
    }
}

fn is_empty_mesh(m: &BRepSceneMesh) -> bool {
    m.indices.is_empty() && m.edges.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_protocol::{AssemblyInstance, CatalogPartEntry};

    fn tri_part(part_id: PartId) -> PartBody {
        let mesh = BRepSceneMesh {
            positions_mm: vec![[0.0, 0.0, 0.0], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0]],
            normals: vec![[0.0, 0.0, 1.0]; 3],
            vertex_face_ids: vec![1; 3],
            indices: vec![0, 1, 2],
            ..Default::default()
        };
        // Meshes from the server carry their content hash; compute it like the node does.
        let mesh = SharedMesh::new(mesh);
        mesh.content_hash();
        PartBody {
            part_id,
            name: format!("P{part_id}"),
            color_rgba: [1.0, 0.0, 0.0, 1.0],
            visible: true,
            mesh,
            material: Default::default(),
            mass_props: Default::default(),
            transparent: false,
            mate_references: Vec::new(),
        }
    }

    #[test]
    fn part_studio_parts_become_identity_drawables_with_server_hashes() {
        let mut snap = DocumentSnapshot { active_tab_id: 4, ..Default::default() };
        snap.parts = vec![tri_part(1), tri_part(2)];
        snap.parts[1].visible = false;
        let d = Drawables::from_snapshot(&snap);
        assert_eq!(d.drawables.len(), 2);
        assert_eq!(d.drawables[0].kind, DrawableKind::Part { tab_id: 4, part_id: 1 });
        assert!(!d.drawables[1].visible);
        assert!(d.content_hashes.iter().all(|h| *h != 0));
        assert_eq!(d.mesh_pending, vec![false, false]);
        assert_eq!(d.sync_input(7).drawables.len(), 2);
    }

    #[test]
    fn assembly_instances_resolve_through_the_catalog_and_skip_unknown_parts() {
        let mut snap = DocumentSnapshot { active_tab_id: 9, is_assembly: true, ..Default::default() };
        snap.part_catalog = vec![CatalogPartEntry { tab_id: 1, tab_name: "Part Studio".into(), part: tri_part(5), instance_id: None }];
        let inst = |id: u64, part: PartId, x: f64| AssemblyInstance {
            instance_id: id,
            name: format!("I{id}"),
            source_tab_id: 1,
            source_part_id: part,
            translation_mm: [x, 0.0, 0.0],
            rotation_deg: [0.0; 3],
            visible: true,
            external_doc_path: None,
            config_overrides: Vec::new(),
            grounded: false,
            source_version_tag: None,
        };
        snap.assembly_instances = vec![inst(10, 5, 0.0), inst(11, 5, 50.0), inst(12, 99, 0.0)];
        let d = Drawables::from_snapshot(&snap);
        assert_eq!(d.drawables.len(), 2, "the instance of an unknown part is skipped");
        assert_eq!(d.drawables[1].kind, DrawableKind::Instance { instance_id: 11 });
        assert_eq!(d.drawables[1].source_tab, 1);
        let moved = d.drawables[1].model.transform_point3(glam::Vec3::ZERO);
        assert!((moved.x - 50.0).abs() < 1e-4, "{moved:?}");
        assert_eq!(d.content_hashes[0], d.content_hashes[1], "both instances share one mesh");
    }

    #[test]
    fn stubs_are_pending_and_empty_documents_draw_nothing() {
        let mut snap = DocumentSnapshot::default();
        assert!(Drawables::from_snapshot(&snap).drawables.is_empty());
        let mut p = tri_part(1);
        p.mesh = p.mesh.to_stub();
        snap.parts = vec![p];
        let d = Drawables::from_snapshot(&snap);
        assert_eq!(d.mesh_pending, vec![true]);
    }
}
