#![forbid(unsafe_code)]
//! Bridges the UI snapshot to the retained, instanced viewport scene.
//!
//! * [`ViewportScene::sync`] maps `ui_state.snapshot` to drawables (`O(parts + instances)`,
//!   no mesh copies unless a mesh fingerprint is new) and is cheap enough to run on every
//!   `geometry_dirty`: colour / visibility / selection / transform edits only rewrite the
//!   affected instance records.
//! * The current [`PickScene`] is published in a thread-local so picking helpers anywhere in
//!   the UI thread (`viewport_input.rs`) can use the BVHs without signature changes. It is
//!   cleared whenever it may be stale (new snapshot, scene changed during a drag), in which
//!   case callers fall back to the legacy brute-force pickers.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use inventia_math::PlaneFrame3;
use inventia_protocol::{AssemblyInstance, BRepSceneMesh, CatalogPartEntry, PartBody, PartId, SharedMesh};
use inventia_render::{
    BuiltGpuGeometry, DrawableDesc, DrawableKind, PickScene, RetainedScene, SceneConfig, SceneSyncInput,
    assembly_instance_matrix,
};

use crate::selection::{EdgeKey, FaceKey, GeomOwner};
use inventia_render::{GpuEntityKey, InstanceHighlight};
use crate::ui_state::ClientUiState;

/// Part id used for the merged `snapshot.scene` fallback mesh (no per-part bodies).
pub const SCENE_FALLBACK_PART_ID: PartId = PartId::MAX;

thread_local! {
    static CURRENT_PICK: RefCell<Option<Arc<PickScene>>> = const { RefCell::new(None) };
}

/// Accelerated pick scene matching the current snapshot, if one is available.
pub fn current_pick_scene() -> Option<Arc<PickScene>> {
    CURRENT_PICK.with(|c| c.borrow().clone())
}

pub fn set_current_pick_scene(scene: Option<Arc<PickScene>>) {
    CURRENT_PICK.with(|c| *c.borrow_mut() = scene);
}

pub struct ViewportScene {
    pub scene: RetainedScene,
    /// Bumped whenever the snapshot (and therefore mesh data) was replaced.
    pub generation: u64,
    section_caps: Option<(u64, [u64; 6], BuiltGpuGeometry)>,
}

impl Default for ViewportScene {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewportScene {
    pub fn new() -> Self {
        // No worker threads in a browser: meshes are prepared inside `sync`.
        let scene = if crate::platform::IS_WEB { RetainedScene::new_synchronous() } else { RetainedScene::new(SceneConfig::default()) };
        Self { scene, generation: 1, section_caps: None }
    }

    /// Call when `ui_state.snapshot` was replaced: meshes may have changed.
    pub fn on_snapshot_replaced(&mut self) {
        self.generation += 1;
        set_current_pick_scene(None);
    }

    /// Re-resolves all drawables from the snapshot. Cheap when meshes did not change.
    pub fn sync(&mut self, ui: &ClientUiState) {
        let (drawables, content_hashes, mesh_pending) = collect_drawables(ui);
        // Typed selection -> (drawable, local id); the scene resolves it to exact GPU slots.
        let tab = ui.snapshot.active_tab_id;
        let kind = |o: GeomOwner| match o {
            GeomOwner::Instance(instance_id) => DrawableKind::Instance { instance_id },
            GeomOwner::Part(part_id) => DrawableKind::Part { tab_id: tab, part_id },
        };
        // Replicate dialog targets highlight like selected faces (they are not selection:
        // Delete must not remove their instances).
        let replicate_targets = ui.assembly_replicate_dialog.iter().flat_map(|d| d.targets.iter());
        // So does what is in the selection boxes of an open dialog.
        let part = |(part_id, id): (inventia_protocol::PartId, u32)| (DrawableKind::Part { tab_id: tab, part_id }, id);
        let (picked_faces, picked_edges) = ui.modelling_dialog.as_ref().map(|d| d.picked()).unwrap_or_default();
        let faces: Vec<(DrawableKind, u32)> =
            ui.selected_faces.iter().chain(replicate_targets).map(|k| (kind(k.owner), k.face_id)).chain(picked_faces.into_iter().map(part)).collect();
        // Picked replicate rims (circular edge targets) highlight like selected edges.
        let replicate_edges = ui
            .assembly_replicate_dialog
            .iter()
            .flat_map(|d| d.edge_targets.iter())
            .map(|t| (DrawableKind::Instance { instance_id: t.instance_id }, t.edge_id));
        let edges: Vec<(DrawableKind, u32)> =
            ui.selected_edges.iter().map(|k| (kind(k.owner), k.edge_id)).chain(replicate_edges).chain(picked_edges.into_iter().map(part)).collect();
        self.scene.sync(&SceneSyncInput {
            generation: self.generation,
            drawables,
            selected_faces: &faces,
            selected_edges: &edges,
            content_hashes: &content_hashes,
            mesh_pending: &mesh_pending,
        });
    }

    /// Publishes the pick scene for UI-thread picking helpers. During drags the rebuild is
    /// skipped (helpers fall back to brute force for that frame instead of paying the
    /// top-level BVH rebuild on every mouse move).
    pub fn publish_pick_scene(&mut self, allow_rebuild: bool, section: &inventia_render::SectionViewConfig) {
        if allow_rebuild || self.scene.pick_scene_is_current() {
            let scene = self.scene.pick_scene();
            scene.set_section(section.enabled.then(|| (section.normal.as_dvec3(), f64::from(section.offset_mm))));
            set_current_pick_scene(Some(scene));
        } else {
            set_current_pick_scene(None);
        }
    }

    /// Section caps for `frame`, rebuilt only when the plane or the scene changed.
    pub fn section_caps(&mut self, frame: &PlaneFrame3) -> &BuiltGpuGeometry {
        let key = [
            frame.origin.x.to_bits(),
            frame.origin.y.to_bits(),
            frame.origin.z.to_bits(),
            frame.normal.x.to_bits(),
            frame.normal.y.to_bits(),
            frame.normal.z.to_bits(),
        ];
        let rev = self.scene.revision();
        let stale = self.section_caps.as_ref().is_none_or(|(r, k, _)| *r != rev || *k != key);
        if stale {
            let caps = self.scene.pick_scene().build_section_caps(frame);
            self.section_caps = Some((rev, key, caps));
        }
        &self.section_caps.as_ref().expect("just built").2
    }
}

// ---------------------------------------------------------------------------------------------
// GPU highlight keys: the ONLY place typed selection / hover keys meet the GPU. The scene owns
// the dense slot of each drawable; no key is ever derived from instance-id bits.
// ---------------------------------------------------------------------------------------------

/// Drawable that shows a face / edge owner in the current studio.
pub fn drawable_kind(ui: &ClientUiState, owner: GeomOwner) -> DrawableKind {
    match owner {
        GeomOwner::Instance(instance_id) => DrawableKind::Instance { instance_id },
        GeomOwner::Part(part_id) => DrawableKind::Part { tab_id: ui.snapshot.active_tab_id, part_id },
    }
}

pub fn gpu_face_key(scene: &RetainedScene, ui: &ClientUiState, key: FaceKey) -> Option<GpuEntityKey> {
    scene.gpu_key(drawable_kind(ui, key.owner), key.face_id)
}

pub fn gpu_edge_key(scene: &RetainedScene, ui: &ClientUiState, key: EdgeKey) -> Option<GpuEntityKey> {
    scene.gpu_key(drawable_kind(ui, key.owner), key.edge_id)
}

/// Typed hover keys of the current hover state (`None` when nothing is hovered).
pub fn hovered_keys(ui: &ClientUiState) -> (Option<FaceKey>, Option<EdgeKey>) {
    let assy = ui.snapshot.is_assembly;
    let face = ui.hovered_face_id.and_then(|fid| {
        if assy {
            ui.hovered_instance_id.map(|i| FaceKey::instance(i, fid))
        } else {
            ui.hovered_face_part_id.map(|p| FaceKey::part(p, fid))
        }
    });
    let edge = ui.hovered_edge.and_then(|e| {
        if assy {
            ui.hovered_edge_instance_id.map(|i| EdgeKey::instance(i, e.edge_id))
        } else {
            Some(EdgeKey::part(e.part_id, e.edge_id))
        }
    });
    (face, edge)
}

/// Per-frame hover / primary-selection highlight for the instanced scene.
pub fn instance_highlight(scene: &RetainedScene, ui: &ClientUiState) -> InstanceHighlight {
    let (hf, he) = hovered_keys(ui);
    InstanceHighlight {
        hovered_face: hf.and_then(|k| gpu_face_key(scene, ui, k)),
        selected_face: ui.primary_face().and_then(|k| gpu_face_key(scene, ui, k)),
        hovered_edge: he.and_then(|k| gpu_edge_key(scene, ui, k)),
    }
}

/// Catalog entry of an assembly instance: the per-instance entry (linked / configured) by
/// `instance_id` first, then the plain `(tab_id, part_id)` entry.
pub fn catalog_entry_for_instance<'a>(
    catalog: &'a [CatalogPartEntry],
    inst: &AssemblyInstance,
) -> Option<&'a CatalogPartEntry> {
    catalog
        .iter()
        .find(|c| c.instance_id == Some(inst.instance_id))
        .or_else(|| {
            catalog
                .iter()
                .find(|c| c.instance_id.is_none() && c.tab_id == inst.source_tab_id && c.part.part_id == inst.source_part_id)
        })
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

/// Drawables plus their index-aligned server mesh hashes and "mesh pending" flags. A part
/// whose mesh is still a wire stub is passed with its real hash and `pending = true`: the
/// scene never ingests the stub, it draws a resident mesh of that hash or keeps the previous
/// version of the same part until the real mesh arrives (no flicker / vanishing parts).
fn collect_drawables(ui: &ClientUiState) -> (Vec<DrawableDesc<'_>>, Vec<u64>, Vec<bool>) {
    let snap = &ui.snapshot;
    let active_tab = snap.active_tab_id;
    let mut out = Vec::with_capacity(snap.assembly_instances.len().max(snap.parts.len()).max(1));
    let mut hashes = Vec::with_capacity(out.capacity());
    let mut pending_flags = Vec::with_capacity(out.capacity());
    // The colour-mapped result surface or the study mesh (dynamic overlay)
    // replaces the model.
    let shown = !crate::simulation_tab::model_hidden(ui);

    if !snap.assembly_instances.is_empty() {
        let mut catalog: HashMap<(u64, PartId), &PartBody> = HashMap::with_capacity(snap.part_catalog.len());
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
        let mut local: HashMap<PartId, &PartBody> = HashMap::with_capacity(snap.parts.len());
        for p in &snap.parts {
            local.entry(p.part_id).or_insert(p);
        }
        // Brightened instances == the drag set (instances + face / edge owners).
        let selected: HashSet<u64> = ui.selected_instance_set().into_iter().collect();
        for inst in &snap.assembly_instances {
            // Per-instance entry first, then catalog (tab, part); legacy fallback: the active
            // tab's part by id.
            let (tab, part) = match per_instance.get(&inst.instance_id).or_else(|| catalog.get(&(inst.source_tab_id, inst.source_part_id))) {
                Some(p) => (inst.source_tab_id, *p),
                None => match local.get(&inst.source_part_id) {
                    Some(p) => (active_tab, *p),
                    None => continue,
                },
            };
            let pending = part.mesh.is_stub();
            let hash = mesh_key_hash(&part.mesh);
            if pending && hash == 0 {
                continue; // a stub without a hash cannot be resolved
            }
            hashes.push(hash);
            pending_flags.push(pending);
            let sel = selected.contains(&inst.instance_id);
            out.push(DrawableDesc {
                kind: DrawableKind::Instance { instance_id: inst.instance_id },
                source_tab: tab,
                source_part: part.part_id,
                mesh: &part.mesh,
                model: assembly_instance_matrix(inst),
                color: part.color_rgba,
                visible: inst.visible && shown,
                transparent: part.transparent,
                selected: sel,
                highlight_edges: sel,
            });
        }
    } else if !snap.parts.is_empty() {
        let selected: HashSet<PartId> = ui.selected_part_ids.iter().copied().chain(ui.selected_part_id).collect();
        for part in &snap.parts {
            let pending = part.mesh.is_stub();
            let hash = mesh_key_hash(&part.mesh);
            if pending && hash == 0 {
                continue; // a stub without a hash cannot be resolved
            }
            hashes.push(hash);
            pending_flags.push(pending);
            out.push(DrawableDesc {
                kind: DrawableKind::Part { tab_id: active_tab, part_id: part.part_id },
                source_tab: active_tab,
                source_part: part.part_id,
                mesh: &part.mesh,
                model: glam::Mat4::IDENTITY,
                color: part.color_rgba,
                visible: part.visible && shown,
                transparent: part.transparent,
                selected: selected.contains(&part.part_id),
                highlight_edges: false,
            });
        }
    } else if !is_empty_mesh(&snap.scene) {
        hashes.push(0);
        pending_flags.push(false);
        out.push(DrawableDesc {
            kind: DrawableKind::Part { tab_id: active_tab, part_id: SCENE_FALLBACK_PART_ID },
            source_tab: active_tab,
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
    debug_assert_eq!(out.len(), hashes.len());
    debug_assert_eq!(out.len(), pending_flags.len());
    (out, hashes, pending_flags)
}

fn is_empty_mesh(m: &BRepSceneMesh) -> bool {
    m.indices.is_empty() && m.edges.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assembly_drag::tests::inst;
    use inventia_protocol::CatalogPartEntry;

    /// Two instances whose salted ids share their low bits, showing ONE shared mesh, plus
    /// the scene synced from the snapshot.
    fn colliding_scene() -> (ClientUiState, ViewportScene, u64, u64) {
        let mut ui = ClientUiState::default();
        ui.snapshot.is_assembly = true;
        ui.snapshot.part_catalog =
            vec![CatalogPartEntry { tab_id: 1, tab_name: "P".into(), part: crate::measure::tests::plate_part(), instance_id: None }];
        let (a, b) = ((1u64 << 32) | 5, (2u64 << 32) | 5);
        ui.snapshot.assembly_instances = vec![inst(a, [0.0; 3], [0.0; 3]), inst(b, [0.0, 0.0, 30.0], [0.0; 3])];
        let mut vs = ViewportScene::new();
        vs.sync(&ui);
        let t0 = web_time::Instant::now();
        // No GPU in tests: ingest on the workers, then mark the meshes resident directly.
        while vs.scene.is_busy() && t0.elapsed() < std::time::Duration::from_secs(10) {
            vs.scene.poll_workers();
            vs.scene.mark_all_ready_resident();
            std::thread::yield_now();
        }
        vs.sync(&ui);
        (ui, vs, a, b)
    }

    /// Failing-first identity test (user bug: hovering one part highlights the same face on
    /// its duplicates). Failed with the old 12-bit id prefix; passes with scene slots.
    #[test]
    fn colliding_instance_ids_get_distinct_gpu_keys() {
        let (mut ui, vs, a, b) = colliding_scene();
        let ka = gpu_face_key(&vs.scene, &ui, FaceKey::instance(a, 7)).expect("instance a drawn");
        let kb = gpu_face_key(&vs.scene, &ui, FaceKey::instance(b, 7)).expect("instance b drawn");
        assert_ne!(ka, kb, "same face on two instances must be two GPU keys");
        let ea = gpu_edge_key(&vs.scene, &ui, EdgeKey::instance(a, 3)).expect("edge a");
        let eb = gpu_edge_key(&vs.scene, &ui, EdgeKey::instance(b, 3)).expect("edge b");
        assert_ne!(ea, eb);

        // Hover on `a` highlights exactly `a`'s key.
        ui.hovered_face_id = Some(7);
        ui.hovered_instance_id = Some(a);
        let h = instance_highlight(&vs.scene, &ui);
        assert_eq!(h.hovered_face, Some(ka));
        assert_ne!(h.hovered_face, Some(kb));
        // Selecting `b`'s face selects only `b`'s key.
        ui.selected_faces = vec![FaceKey::instance(b, 7)];
        assert_eq!(instance_highlight(&vs.scene, &ui).selected_face, Some(kb));
    }

    #[test]
    fn unknown_owner_has_no_gpu_key() {
        let (ui, vs, ..) = colliding_scene();
        assert!(gpu_face_key(&vs.scene, &ui, FaceKey::instance(3u64 << 32 | 5, 7)).is_none());
    }
}
