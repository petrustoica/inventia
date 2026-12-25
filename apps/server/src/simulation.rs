#![forbid(unsafe_code)]
//! Simulation tabs: edits of the active Simulation tab's study (every edit is one undo
//! step + one commit and makes the last results stale) and running studies: the study
//! is checked and converted on the request thread (bodies = the kernel tessellation of each
//! part, with face ids, in source coordinates; contacts must have been detected first with
//! `DetectSimulationContacts` and the bodies meshed with `MeshSimulation`, also on a worker
//! thread), then solved by `inventia-fea` on a worker thread. Progress and results come back
//! through a channel that [`ServerEngine::poll_simulations`] drains (the node does that from
//! its event thread when the worker's `sim_notify` fires). Results go stale when the source
//! geometry changes.

use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use inventia_fea::{
    Body, Contact, ContactKind, FaceRef, FaceRefinement, FaceSurface, FeaError, Fixture, FixtureKind, ForceDirection, Load, Material, MeshSettings,
    StaticModel, StaticResult, SurfaceMesh, TET_EDGES, TetMesh, TopologySettings, detect_contacts, mesh_body_cancellable,
    optimize_topology_cancellable, solve_static_cancellable,
};
use inventia_math::DVec3;
use inventia_protocol::{
    AssemblyInstance, FaceId, FaceSurfaceKind, PartBody, ServerResponse, SimBody, SimBodyRef, SimBodyResult, SimContact, SimContactDetection,
    SimBodyMesh, SimContactKind, SimFaceRef, SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind, SimMaterial,
    SimMeshPreview, SimMeshSettings, SimulationDef, SimulationResults, SimulationSource, SimulationStatus, StudioTabId, StudioTabKind,
};

use crate::ServerEngine;

/// A fixture, load or contact (they share one id space and the same upsert rules).
pub(crate) enum SimItem {
    Fixture(SimFixture),
    Load(SimLoad),
    Contact(SimContact),
}

fn err(message: impl Into<String>) -> (ServerResponse, bool) {
    (ServerResponse::Error { message: message.into() }, false)
}

impl ServerEngine {
    fn simulation_tab_idx(&self, tab_id: StudioTabId) -> Result<usize, (ServerResponse, bool)> {
        self.tabs.iter().position(|t| t.id == tab_id && t.simulation.is_some()).ok_or_else(|| err("The active tab is not a Simulation tab"))
    }

    /// Applies `f` to the study of tab `idx` as one undo step / one mutation labelled `what`;
    /// the results become stale.
    fn edit_simulation(&mut self, idx: usize, what: String, connected_clients: u32, f: impl FnOnce(&mut SimulationDef)) -> (ServerResponse, bool) {
        self.epoch += 1;
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        f(tab.simulation.get_or_insert_with(SimulationDef::default));
        tab.simulation_run.mark_stale();
        let (tab_id, tab_name) = (tab.id, tab.name.clone());
        self.record_mutation(format!("{tab_name} : {what}"));
        // New mesh settings or bodies drop the cached mesh before the snapshot goes out.
        self.refresh_simulation_meshes();
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(tab_id, connected_clients))), true)
    }

    /// `true` when `body` exists in the source tab of `source`.
    fn simulation_body_exists(&self, source: SimulationSource, body: SimBodyRef) -> bool {
        let Some(tab) = self.tabs.iter().find(|t| t.id == source.tab_id()) else { return false };
        match (source, body) {
            (SimulationSource::PartStudio { .. }, SimBodyRef::Part { part_id }) => {
                tab.is_part_studio() && tab.parts.iter().any(|p| p.part_id == part_id)
            }
            (SimulationSource::Assembly { .. }, SimBodyRef::Instance { instance_id }) => {
                tab.is_assembly && tab.assembly_instances.iter().any(|i| i.instance_id == instance_id)
            }
            _ => false,
        }
    }

    /// [client] `ClientRequest::SetSimulationSource`.
    pub(crate) fn handle_set_simulation_source(&mut self, tab_id: StudioTabId, source: SimulationSource, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let want = match source {
            SimulationSource::PartStudio { .. } => StudioTabKind::PartStudio,
            SimulationSource::Assembly { .. } => StudioTabKind::Assembly,
        };
        if !self.tabs.iter().any(|t| t.id == source.tab_id() && t.kind() == want) {
            let what = if want == StudioTabKind::Assembly { "an Assembly" } else { "a Part Studio" };
            return err(format!("Simulation model tab #{} is not {what}", source.tab_id()));
        }
        let name = self.tabs.iter().find(|t| t.id == source.tab_id()).map(|t| t.name.clone()).unwrap_or_default();
        self.edit_simulation(idx, format!("Simulate \"{name}\""), connected_clients, |d| {
            if d.source != Some(source) {
                // Body / face ids belong to the old model.
                d.bodies.clear();
                d.fixtures.clear();
                d.loads.clear();
                d.contacts.clear();
                d.mesh.refinements.clear();
            }
            d.source = Some(source);
        })
    }

    /// [client] `ClientRequest::UpsertSimulationBody`.
    pub(crate) fn handle_upsert_simulation_body(&mut self, tab_id: StudioTabId, body: SimBody, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let Some(source) = self.tabs[idx].simulation.as_ref().and_then(|d| d.source) else {
            return err("Pick the model to simulate first");
        };
        if !self.simulation_body_exists(source, body.body) {
            return err(format!("{:?} is not a body of the simulated model", body.body));
        }
        if let Some(problem) = body.material.as_ref().and_then(|m| m.problem_in_study()) {
            return err(problem);
        }
        let label = match &body.material {
            Some(m) => format!("Material \"{}\"", m.name),
            None => "Add Body".into(),
        };
        self.edit_simulation(idx, label, connected_clients, |d| match d.bodies.iter_mut().find(|b| b.body == body.body) {
            Some(b) => *b = body,
            None => d.bodies.push(body),
        })
    }

    /// [client] `ClientRequest::DeleteSimulationBody`.
    pub(crate) fn handle_delete_simulation_body(&mut self, tab_id: StudioTabId, body: SimBodyRef, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        if self.tabs[idx].simulation.as_ref().and_then(|d| d.body(body)).is_none() {
            return err(format!("{body:?} is not in the study"));
        }
        self.edit_simulation(idx, "Remove Body".into(), connected_clients, |d| d.bodies.retain(|b| b.body != body))
    }

    /// [client] `ClientRequest::SetSimulationMesh`.
    pub(crate) fn handle_set_simulation_mesh(&mut self, tab_id: StudioTabId, mesh: SimMeshSettings, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let positive = |s: f64| s.is_finite() && s > 0.0;
        if !mesh.element_size_mm.is_none_or(positive) || !mesh.refinements.iter().all(|r| positive(r.element_size_mm)) {
            return err("Mesh element sizes must be positive");
        }
        self.edit_simulation(idx, "Mesh Settings".into(), connected_clients, |d| d.mesh = mesh)
    }

    /// [client] `ClientRequest::SetSimulationContactDetection`.
    pub(crate) fn handle_set_simulation_contact_detection(
        &mut self,
        tab_id: StudioTabId,
        detection: SimContactDetection,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        if !(detection.tolerance_mm.is_finite() && detection.tolerance_mm >= 0.0) {
            return err("Contact tolerance must not be negative");
        }
        self.edit_simulation(idx, "Contact Detection".into(), connected_clients, |d| d.contact_detection = detection)
    }

    /// [client] `ClientRequest::UpsertSimulationFixture` / `Load` / `Contact`.
    pub(crate) fn handle_upsert_simulation_item(&mut self, tab_id: StudioTabId, mut item: SimItem, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let def = self.tabs[idx].simulation.as_ref().expect("simulation tab");
        if def.source.is_none() {
            return err("Pick the model to simulate first");
        }
        let id = match &mut item {
            SimItem::Fixture(f) => &mut f.id,
            SimItem::Load(l) => &mut l.id,
            SimItem::Contact(c) => &mut c.id,
        };
        if *id == 0 {
            *id = self.ids.next_id();
        } else {
            let same_list = match &item {
                SimItem::Fixture(f) => def.fixtures.iter().any(|x| x.id == f.id),
                SimItem::Load(l) => def.loads.iter().any(|x| x.id == l.id),
                SimItem::Contact(c) => def.contacts.iter().any(|x| x.id == c.id),
            };
            let id = match &item {
                SimItem::Fixture(f) => f.id,
                SimItem::Load(l) => l.id,
                SimItem::Contact(c) => c.id,
            };
            if !same_list && def.item_ids().any(|x| x == id) {
                return err(format!("Simulation item #{id} is of another kind"));
            }
            self.ids.observe(id);
        }
        let label = match &item {
            SimItem::Fixture(f) => format!("Fixture \"{}\"", f.name),
            SimItem::Load(l) => format!("Load \"{}\"", l.name),
            SimItem::Contact(_) => "Contact".into(),
        };
        fn upsert<T>(list: &mut Vec<T>, item: T, id_of: impl Fn(&T) -> u64) {
            let id = id_of(&item);
            match list.iter_mut().find(|x| id_of(x) == id) {
                Some(x) => *x = item,
                None => list.push(item),
            }
        }
        self.edit_simulation(idx, label, connected_clients, |d| match item {
            SimItem::Fixture(f) => upsert(&mut d.fixtures, f, |x| x.id),
            SimItem::Load(l) => upsert(&mut d.loads, l, |x| x.id),
            SimItem::Contact(c) => upsert(&mut d.contacts, c, |x| x.id),
        })
    }

    /// [client] `ClientRequest::DeleteSimulationItem`.
    pub(crate) fn handle_delete_simulation_item(&mut self, tab_id: StudioTabId, id: u64, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        if !self.tabs[idx].simulation.as_ref().is_some_and(|d| d.item_ids().any(|x| x == id)) {
            return err(format!("Simulation item #{id} not found"));
        }
        self.edit_simulation(idx, format!("Delete #{id}"), connected_clients, |d| {
            d.fixtures.retain(|x| x.id != id);
            d.loads.retain(|x| x.id != id);
            d.contacts.retain(|x| x.id != id);
        })
    }
}

// ---- running studies -----------------------------------------------------------------

/// Called (from the worker thread) after every progress / result message of a running study:
/// the node posts an event that polls the session's engine and broadcasts the snapshot.
pub type SimulationNotify = Arc<dyn Fn() + Send + Sync>;

/// What a worker produced.
enum SimOutcome {
    /// `MeshSimulation`: one volume mesh per study body + its display preview.
    Meshed { meshes: Vec<TetMesh>, preview: SimMeshPreview },
    /// `RunSimulation`: the solved study.
    Solved(SimulationResults),
    /// `optimize_simulation_topology`: the final design's results and its density field.
    Optimized(SimulationResults, SimDensityField),
}

/// A topology optimisation of a Simulation study (generative design): minimum
/// compliance of `design_body` for `volume_fraction` of its volume, on the study's fixtures,
/// loads, contacts and cached mesh. Elements on `keep_out_faces` (faces of the design body)
/// and on the design body's fixture and load faces stay solid; other bodies are not designed.
/// No wire request yet: the engine API is the entry point.
#[derive(Clone, Debug, PartialEq)]
pub struct TopologyStudy {
    pub design_body: SimBodyRef,
    pub keep_out_faces: Vec<SimFaceRef>,
    /// Material to keep, as a fraction of the designable volume, `(0, 1]`.
    pub volume_fraction: f64,
    /// Static solves at most (`None` = `inventia-fea`'s default, 100).
    pub max_iterations: Option<usize>,
}

/// The density field of an optimised design body, laid out like `SimBodyResult` (same node
/// positions, display triangles and element order) so a client can colour it the same way.
#[derive(Clone, Debug, PartialEq)]
pub struct SimDensityField {
    pub body: SimBodyRef,
    pub node_positions_mm: Vec<[f32; 3]>,
    pub surface_triangles: Vec<[u32; 3]>,
    /// Element density averaged to each node, `[0, 1]`.
    pub node_density: Vec<f32>,
    /// Density per volume element, `[0, 1]`.
    pub element_density: Vec<f32>,
    /// Compliance (N mm) of every analysed design; the last one is the result's design.
    pub compliance_history_nmm: Vec<f64>,
    /// Material volume of the designable elements over their volume.
    pub volume_fraction: f64,
    pub converged: bool,
}

/// Message from a study's worker thread.
enum SimMsg {
    Progress(f32, String),
    Done(Result<SimOutcome, String>),
}

/// A mesh or solve job running on a worker thread.
pub(crate) struct SimJob {
    rx: Mutex<mpsc::Receiver<SimMsg>>,
    /// Set to stop a superseded job.
    cancel: Arc<AtomicBool>,
    /// Solve: the result stamp (geometry + body materials, `simulation_result_stamp`) the run
    /// was set up from. Mesh: the mesh key (`simulation_mesh_key`).
    stamp: u64,
}

/// Volume meshes of a study's bodies (`SimulationDef::bodies` order) made by
/// `MeshSimulation`, with the `simulation_mesh_key` they were made for. Runtime only.
pub(crate) struct SimMeshCache {
    key: u64,
    meshes: Arc<Vec<TetMesh>>,
}

impl Drop for SimJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// One study body prepared for the solver (its mesh comes from the mesh cache).
struct PreparedBody {
    body: SimBodyRef,
    material: Material,
    yield_strength_mpa: f64,
}

/// One study body prepared for the mesher: closed face-tagged surface in source coordinates.
struct MeshInput {
    body: SimBodyRef,
    surface: SurfaceMesh,
    settings: MeshSettings,
}

/// Everything the worker needs (owned, no engine access).
struct PreparedStudy {
    bodies: Vec<PreparedBody>,
    fixtures: Vec<Fixture>,
    loads: Vec<Load>,
    contacts: Vec<Contact>,
    contact_tolerance_mm: f64,
}

/// `(rotation, translation)` of an assembly instance, as `assembly.rs` `Iso::of_instance`.
fn instance_iso(inst: &AssemblyInstance) -> (glam::DMat3, DVec3) {
    let [rx, ry, rz] = inst.rotation_deg.map(f64::to_radians);
    (glam::DMat3::from_euler(glam::EulerRot::XYZ, rx, ry, rz), DVec3::from_array(inst.translation_mm))
}

/// The kernel tessellation of `part` (one closed body, per-face vertices) as an FEA surface,
/// transformed by `iso`. Triangle face id = the face id of its first vertex. The kernel's exact
/// plane and cylinder faces go along, so the mesher puts their nodes on the real surface.
fn part_surface(part: &PartBody, iso: Option<(glam::DMat3, DVec3)>) -> SurfaceMesh {
    let mesh = &part.mesh;
    let positions = mesh
        .positions_mm
        .iter()
        .map(|p| {
            let v = DVec3::new(p[0] as f64, p[1] as f64, p[2] as f64);
            match iso {
                Some((r, t)) => (r * v + t).to_array(),
                None => v.to_array(),
            }
        })
        .collect();
    let triangles: Vec<[u32; 3]> = mesh.indices.chunks_exact(3).map(|t| [t[0], t[1], t[2]]).collect();
    let face_ids = triangles.iter().map(|t| mesh.vertex_face_ids.get(t[0] as usize).copied().unwrap_or(0) as u64).collect();
    let face_surfaces = mesh
        .faces
        .iter()
        .filter_map(|f| {
            let s = match f.kind {
                FaceSurfaceKind::Plane { origin, normal } => FaceSurface::Plane { origin: origin.to_array(), normal: normal.to_array() },
                FaceSurfaceKind::Cylinder { axis_origin, axis_dir, radius_mm } => {
                    FaceSurface::Cylinder { origin: axis_origin.to_array(), axis: axis_dir.to_array(), radius_mm }
                }
                FaceSurfaceKind::Other => return None,
            };
            let s = match iso {
                Some((r, t)) => {
                    let m = r.transpose().to_cols_array_2d();
                    s.transformed(m, t.to_array())
                }
                None => s,
            };
            Some((f.face_id as u64, s))
        })
        .collect();
    SurfaceMesh { positions, triangles, face_ids, face_surfaces }
}

fn fea_material(m: &SimMaterial) -> Material {
    Material {
        youngs_modulus_mpa: m.youngs_modulus_mpa,
        poisson_ratio: m.poisson_ratio,
        density_t_mm3: m.density_t_mm3(),
        yield_strength_mpa: m.yield_strength_mpa,
    }
}

/// Re-detects contacts between the study bodies (`surfaces` in `def.bodies` order): auto
/// contacts of face pairs still touching keep their id and kind (a user-changed kind
/// survives), new pairs get `default_kind`, pairs no longer touching are dropped; user contacts
/// are never touched. Returns true when the contact list changed.
fn redetect_contacts(def: &mut SimulationDef, surfaces: &[SurfaceMesh], mut next_id: impl FnMut() -> u64) -> bool {
    let detected = detect_contacts(surfaces, def.contact_detection.tolerance_mm);
    let pair = |c: &SimContact| -> Option<(SimFaceRef, SimFaceRef)> {
        match (c.faces_a.as_slice(), c.faces_b.as_slice()) {
            ([a], [b]) => Some((*a, *b)),
            _ => None,
        }
    };
    let same = |c: &SimContact, a: SimFaceRef, b: SimFaceRef| pair(c).is_some_and(|(x, y)| (x == a && y == b) || (x == b && y == a));
    let mut kept: Vec<SimContact> = Vec::new();
    let mut fresh: Vec<SimContact> = Vec::new();
    for d in &detected {
        let a = SimFaceRef { body: def.bodies[d.body_a].body, face_id: d.face_a as FaceId };
        let b = SimFaceRef { body: def.bodies[d.body_b].body, face_id: d.face_b as FaceId };
        if def.contacts.iter().any(|c| !c.auto_detected && same(c, a, b)) {
            continue; // the user defined this contact
        }
        match def.contacts.iter().find(|c| c.auto_detected && same(c, a, b)) {
            Some(c) => kept.push(c.clone()),
            None => fresh.push(SimContact { id: 0, kind: def.contact_detection.default_kind, faces_a: vec![a], faces_b: vec![b], auto_detected: true }),
        }
    }
    let before = def.contacts.clone();
    def.contacts.retain(|c| !c.auto_detected || kept.iter().any(|k| k.id == c.id));
    for mut c in fresh {
        c.id = next_id();
        def.contacts.push(c);
    }
    def.contacts != before
}

impl ServerEngine {
    /// Geometry stamp of a study source: the source tab's geometry revision and, for an
    /// assembly, every instance (pose, source) and the revisions of its source Part Studios.
    pub(crate) fn simulation_source_stamp(&self, source: SimulationSource) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        if let Some(t) = self.tabs.iter().find(|t| t.id == source.tab_id()) {
            t.geometry_rev.hash(&mut h);
            if t.is_assembly {
                for i in &t.assembly_instances {
                    format!("{i:?}").hash(&mut h);
                    if let Some(s) = self.tabs.iter().find(|s| s.id == i.source_tab_id) {
                        s.geometry_rev.hash(&mut h);
                    }
                }
            }
        }
        h.finish()
    }

    /// Stamp of everything a study's results depend on outside the study itself: the source
    /// geometry stamp and the material each body is solved with (a body without a study
    /// override follows its part's material).
    pub(crate) fn simulation_result_stamp(&self, def: &SimulationDef) -> u64 {
        let Some(source) = def.source else { return 0 };
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.simulation_source_stamp(source).hash(&mut h);
        for b in &def.bodies {
            let m = b.material.clone().or_else(|| self.simulation_body_part(source, b.body).and_then(|p| p.0.material));
            format!("{:?} {m:?}", b.body).hash(&mut h);
        }
        h.finish()
    }

    /// Key of the meshes of a study: source geometry stamp, study bodies and mesh
    /// settings. Materials, fixtures, loads and contacts do not change the mesh.
    pub(crate) fn simulation_mesh_key(&self, def: &SimulationDef) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        if let Some(source) = def.source {
            self.simulation_source_stamp(source).hash(&mut h);
        }
        def.bodies.iter().map(|b| b.body).collect::<Vec<_>>().hash(&mut h);
        format!("{:?}", def.mesh).hash(&mut h);
        h.finish()
    }

    /// Drops cached meshes (and their preview) whose study bodies, mesh settings or source
    /// geometry changed; a study whose mesh is still valid and that has no results shows
    /// `Meshed`. Returns true when anything changed.
    pub(crate) fn refresh_simulation_meshes(&mut self) -> bool {
        let mut changed = false;
        for i in 0..self.tabs.len() {
            let Some(def) = self.tabs[i].simulation.as_ref() else { continue };
            let id = self.tabs[i].id;
            let valid = self.sim_meshes.get(&id).is_some_and(|c| c.key == self.simulation_mesh_key(def));
            let had_cache = !valid && self.sim_meshes.remove(&id).is_some();
            let run = &mut self.tabs[i].simulation_run;
            if !valid && (had_cache || run.mesh.is_some()) {
                run.mesh = None;
                if run.status == SimulationStatus::Meshed {
                    run.status = SimulationStatus::NotRun;
                    run.mark_stale();
                }
                changed = true;
            } else if valid && run.status == SimulationStatus::NotRun && run.mesh.is_some() {
                run.status = SimulationStatus::Meshed;
                changed = true;
            }
        }
        if changed {
            self.epoch += 1;
        }
        changed
    }

    /// Marks `Done` results stale when their source geometry or a body's part material changed
    /// since the run, and drops outdated meshes (called after every request and every tab
    /// rebuild). Returns true when anything changed.
    pub(crate) fn refresh_simulation_staleness(&mut self) -> bool {
        let mut changed = self.refresh_simulation_meshes();
        for i in 0..self.tabs.len() {
            let Some(def) = self.tabs[i].simulation.as_ref() else { continue };
            if self.tabs[i].simulation_run.status != SimulationStatus::Done {
                continue;
            }
            let id = self.tabs[i].id;
            if self.sim_result_stamps.get(&id).is_some_and(|s| *s != self.simulation_result_stamp(def)) {
                self.tabs[i].simulation_run.mark_stale();
                self.epoch += 1;
                changed = true;
            }
        }
        changed
    }

    /// The part a study body stands for, with its placement in source coordinates.
    fn simulation_body_part(&self, source: SimulationSource, body: SimBodyRef) -> Option<(PartBody, Option<(glam::DMat3, DVec3)>)> {
        let tab = self.tabs.iter().find(|t| t.id == source.tab_id())?;
        match (source, body) {
            (SimulationSource::PartStudio { .. }, SimBodyRef::Part { part_id }) => {
                tab.parts.iter().find(|p| p.part_id == part_id).map(|p| (p.clone(), None))
            }
            (SimulationSource::Assembly { .. }, SimBodyRef::Instance { instance_id }) => {
                let inst = tab.assembly_instances.iter().find(|i| i.instance_id == instance_id)?;
                let parts = self.evaluate_source_parts_cached(inst.external_doc_path.as_deref(), inst.source_tab_id, &inst.config_overrides);
                parts.iter().find(|p| p.part_id == inst.source_part_id).map(|p| (p.clone(), Some(instance_iso(inst))))
            }
            _ => None,
        }
    }

    /// Stamp of what contact detection depends on: the source geometry, the study
    /// bodies, the detection tolerance and the face pairs of the auto-detected contacts (their
    /// kinds may be changed freely; undoing a detection changes the pairs).
    fn simulation_contact_stamp(&self, def: &SimulationDef) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        if let Some(source) = def.source {
            self.simulation_source_stamp(source).hash(&mut h);
        }
        def.bodies.iter().map(|b| b.body).collect::<Vec<_>>().hash(&mut h);
        def.contact_detection.tolerance_mm.to_bits().hash(&mut h);
        let mut pairs: Vec<(Vec<SimFaceRef>, Vec<SimFaceRef>)> =
            def.contacts.iter().filter(|c| c.auto_detected).map(|c| (c.faces_a.clone(), c.faces_b.clone())).collect();
        pairs.sort();
        pairs.hash(&mut h);
        h.finish()
    }

    /// `true` when the study needs contacts detected before it can run: more than one
    /// body, detection enabled, and no detection since the bodies or the geometry changed.
    fn simulation_contacts_outdated(&self, tab_id: StudioTabId, def: &SimulationDef) -> bool {
        def.bodies.len() > 1
            && def.contact_detection.enabled
            && self.sim_contact_stamps.get(&tab_id) != Some(&self.simulation_contact_stamp(def))
    }

    /// (mesh up to date, contacts up to date) of the study of `tab_id`, exactly as
    /// `handle_run_simulation` judges them; sent in every snapshot (`SimulationRun`).
    pub(crate) fn simulation_readiness(&self, tab_id: StudioTabId, def: &SimulationDef) -> (bool, bool) {
        let mesh = self.sim_meshes.get(&tab_id).is_some_and(|c| c.key == self.simulation_mesh_key(def));
        (mesh, !self.simulation_contacts_outdated(tab_id, def))
    }

    /// The FEA surface of every study body (`def.bodies` order, source coordinates).
    fn simulation_surfaces(&self, def: &SimulationDef) -> Result<Vec<SurfaceMesh>, String> {
        let Some(source) = def.source else { return Err("No model selected".into()) };
        let mut out = Vec::new();
        let mut missing = Vec::new();
        for b in &def.bodies {
            match self.simulation_body_part(source, b.body) {
                Some((p, iso)) => out.push(part_surface(&p, iso)),
                None => missing.push(format!("{:?} no longer exists in the model", b.body)),
            }
        }
        if def.bodies.is_empty() {
            missing.push("No bodies in the study".into());
        }
        if missing.is_empty() { Ok(out) } else { Err(missing.join("; ")) }
    }

    /// [client] `ClientRequest::DetectSimulationContacts`: detects touching faces
    /// between the study bodies now. A changed contact list is one undoable "Detect Contacts"
    /// edit (committed); either way the study counts as detected for this geometry.
    pub(crate) fn handle_detect_simulation_contacts(&mut self, tab_id: StudioTabId, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let mut def = self.tabs[idx].simulation.clone().unwrap_or_default();
        if def.bodies.len() < 2 {
            return err("Contacts need at least two bodies in the study");
        }
        let surfaces = match self.simulation_surfaces(&def) {
            Ok(s) => s,
            Err(e) => return err(e),
        };
        let ids = &mut self.ids;
        let changed = redetect_contacts(&mut def, &surfaces, || ids.next_id());
        let stamp = self.simulation_contact_stamp(&def);
        self.sim_contact_stamps.insert(tab_id, stamp);
        if changed {
            let contacts = def.contacts;
            return self.edit_simulation(idx, "Detect Contacts".into(), connected_clients, |d| d.contacts = contacts);
        }
        self.epoch += 1;
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(tab_id, connected_clients))), true)
    }

    /// Converts the study of Simulation tab `idx` for the solver (bodies, faces checked
    /// against the current geometry). Err = every problem found.
    fn prepare_simulation(&self, idx: usize) -> Result<PreparedStudy, String> {
        let mut def = self.tabs[idx].simulation.clone().unwrap_or_default();
        let Some(source) = def.source else { return Err(def.problems().join("; ")) };
        let mut missing = Vec::new();
        let mut parts = Vec::new();
        for b in &mut def.bodies {
            match self.simulation_body_part(source, b.body) {
                Some(p) => {
                    // A body without a study override uses its part's material.
                    if b.material.is_none() {
                        b.material = p.0.material.clone();
                        if b.material.is_none() {
                            missing.push(format!("\"{}\" has no material: give the part one, or choose one for it in the study", p.0.name));
                        }
                    }
                    parts.push(Some(p));
                }
                None => {
                    missing.push(format!("{:?} no longer exists in the model", b.body));
                    parts.push(None);
                }
            }
        }
        // `missing` names the bodies without a material.
        let mut problems: Vec<String> = def.problems().into_iter().filter(|p| !p.ends_with(" has no material")).collect();
        problems.extend(missing);
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        let parts: Vec<(PartBody, Option<(glam::DMat3, DVec3)>)> = parts.into_iter().flatten().collect();

        let index_of = |b: SimBodyRef| def.bodies.iter().position(|x| x.body == b);
        let faces_of = |what: &str, faces: &[SimFaceRef], problems: &mut Vec<String>| -> Vec<FaceRef> {
            let mut out = Vec::new();
            for f in faces {
                let Some(i) = index_of(f.body) else { continue };
                if !parts[i].0.mesh.faces.iter().any(|x| x.face_id == f.face_id) {
                    problems.push(format!("{what}: face #{} of {:?} no longer exists", f.face_id, f.body));
                    continue;
                }
                out.push(FaceRef { body: i, face_id: f.face_id as u64 });
            }
            out
        };
        let mut problems = Vec::new();
        let fixtures = def
            .fixtures
            .iter()
            .map(|f| Fixture {
                kind: match f.kind {
                    SimFixtureKind::Fixed => FixtureKind::Fixed,
                    SimFixtureKind::Pinned => FixtureKind::Pinned,
                    SimFixtureKind::Roller => FixtureKind::Roller,
                    SimFixtureKind::PrescribedDisplacement { displacement_mm } => FixtureKind::PrescribedDisplacement { displacement_mm },
                },
                faces: faces_of(&format!("Fixture \"{}\"", f.name), &f.faces, &mut problems),
            })
            .collect();
        let loads = def
            .loads
            .iter()
            .map(|l| {
                let what = format!("Load \"{}\"", l.name);
                match &l.kind {
                    SimLoadKind::Force { faces, direction, magnitude_n } => Load::Force {
                        faces: faces_of(&what, faces, &mut problems),
                        direction: match direction {
                            SimForceDirection::Vector { dir } => ForceDirection::Vector(*dir),
                            SimForceDirection::Normal => ForceDirection::Normal,
                        },
                        magnitude_n: *magnitude_n,
                    },
                    SimLoadKind::Pressure { faces, pressure_mpa } => {
                        Load::Pressure { faces: faces_of(&what, faces, &mut problems), pressure_mpa: *pressure_mpa }
                    }
                    SimLoadKind::Gravity { acceleration_mm_s2 } => Load::Gravity { acceleration_mm_s2: *acceleration_mm_s2 },
                }
            })
            .collect();
        let contacts = def
            .contacts
            .iter()
            .map(|c| Contact {
                kind: match c.kind {
                    SimContactKind::Bonded => ContactKind::Bonded,
                    SimContactKind::NoSeparation => ContactKind::NoSeparation,
                },
                faces_a: faces_of("Contact", &c.faces_a, &mut problems),
                faces_b: faces_of("Contact", &c.faces_b, &mut problems),
            })
            .collect();
        let bodies = def
            .bodies
            .iter()
            .map(|b| {
                let m = b.material.as_ref().expect("checked by problems()");
                PreparedBody { body: b.body, material: fea_material(m), yield_strength_mpa: m.yield_strength_mpa }
            })
            .collect();
        problems.dedup();
        if !problems.is_empty() {
            return Err(problems.join("; "));
        }
        Ok(PreparedStudy { bodies, fixtures, loads, contacts, contact_tolerance_mm: def.contact_detection.tolerance_mm })
    }

    /// [client] `ClientRequest::CancelSimulation`: stops the running mesh / solve job of
    /// Simulation tab `tab_id`. Its cancel flag reaches `inventia-fea` (`mesh_body_cancellable`
    /// / `solve_static_cancellable`), so the worker ends soon; it never reports. The status
    /// becomes `Cancelled` at once; previous results and the cached mesh are kept. Never
    /// committed, but broadcast.
    pub(crate) fn handle_cancel_simulation(&mut self, tab_id: StudioTabId, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        // Dropping the job sets its cancel flag.
        if self.sim_jobs.remove(&tab_id).is_none() {
            return err("No simulation is running in this tab");
        }
        self.epoch += 1;
        self.tabs[idx].simulation_run.status = SimulationStatus::Cancelled;
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(tab_id, connected_clients))), true)
    }

    /// The mesher input of every study body: its surface and the mesh settings with the
    /// refinements of its faces (checked against the current geometry).
    fn prepare_mesh(&self, def: &SimulationDef) -> Result<Vec<MeshInput>, String> {
        let surfaces = self.simulation_surfaces(def)?;
        let mut problems = Vec::new();
        for r in &def.mesh.refinements {
            if r.faces.is_empty() {
                problems.push("Mesh refinement has no faces".to_string());
            }
            for f in &r.faces {
                if def.body(f.body).is_none() {
                    problems.push(format!("Mesh refinement uses a face of {:?}, which is not in the study", f.body));
                }
            }
        }
        let mut out = Vec::new();
        for (b, surface) in def.bodies.iter().zip(surfaces) {
            let refinements = def
                .mesh
                .refinements
                .iter()
                .filter_map(|r| {
                    let mut face_ids = Vec::new();
                    for f in r.faces.iter().filter(|f| f.body == b.body) {
                        if surface.face_ids.contains(&(f.face_id as u64)) {
                            face_ids.push(f.face_id as u64);
                        } else {
                            problems.push(format!("Mesh refinement: face #{} of {:?} no longer exists", f.face_id, f.body));
                        }
                    }
                    (!face_ids.is_empty()).then_some(FaceRefinement { face_ids, element_size_mm: r.element_size_mm })
                })
                .collect();
            let settings = MeshSettings { element_size_mm: def.mesh.element_size_mm, quadratic: def.mesh.quadratic, refinements };
            out.push(MeshInput { body: b.body, surface, settings });
        }
        problems.dedup();
        if problems.is_empty() { Ok(out) } else { Err(problems.join("; ")) }
    }

    /// Starts `work` on a worker thread as the job of Simulation tab `idx` (superseding its
    /// running job): status `Running { stage }`, or `Error` when no thread can be started.
    fn spawn_simulation_job(
        &mut self,
        idx: usize,
        stamp: u64,
        stage: &str,
        work: impl FnOnce(&AtomicBool, &dyn Fn(SimMsg)) -> Result<SimOutcome, String> + Send + 'static,
    ) {
        let tab_id = self.tabs[idx].id;
        self.sim_jobs.remove(&tab_id);
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let notify = self.sim_notify.clone();
        let stop = cancel.clone();
        let live = WorkerGuard::enter(&self.sim_workers);
        let spawned = std::thread::Builder::new().name(format!("simulation-{tab_id}")).spawn(move || {
            let _live = live;
            let send = |m: SimMsg| {
                let _ = tx.send(m);
                if let Some(n) = &notify {
                    n();
                }
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&stop, &send)))
                .unwrap_or_else(|_| Err("The solver crashed (isolated)".into()));
            if !stop.load(Ordering::Relaxed) {
                send(SimMsg::Done(result));
            }
        });
        self.tabs[idx].simulation_run.status = match spawned {
            Ok(_) => {
                self.sim_jobs.insert(tab_id, SimJob { rx: Mutex::new(rx), cancel, stamp });
                SimulationStatus::Running { progress: 0.0, stage: stage.into() }
            }
            Err(e) => SimulationStatus::Error { message: format!("Could not start the solver thread: {e}") },
        };
    }

    /// [client] `ClientRequest::MeshSimulation`: meshes every study body on a worker
    /// thread without solving. Never committed, but broadcast; the mesh arrives through
    /// [`Self::poll_simulations`] as `SimulationRun::mesh` with status `Meshed` and is cached
    /// for the next run while the bodies, mesh settings and source geometry stay the same.
    pub(crate) fn handle_mesh_simulation(&mut self, tab_id: StudioTabId, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let def = self.tabs[idx].simulation.clone().unwrap_or_default();
        self.epoch += 1;
        match self.prepare_mesh(&def) {
            Err(message) => {
                self.sim_jobs.remove(&tab_id);
                self.tabs[idx].simulation_run.status = SimulationStatus::Error { message };
            }
            Ok(inputs) => {
                let key = self.simulation_mesh_key(&def);
                self.spawn_simulation_job(idx, key, "Meshing", move |stop, send| mesh_study(inputs, stop, send));
            }
        }
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(tab_id, connected_clients))), true)
    }

    /// [client] `ClientRequest::RunSimulation`: never a commit (results are runtime state),
    /// but the new status is broadcast. A valid study is solved on a worker thread with the
    /// cached meshes (status `Running`); progress and the result arrive through
    /// [`Self::poll_simulations`]. The run neither meshes nor detects contacts; it is
    /// refused (status unchanged) until `MeshSimulation` meshed the current bodies, settings
    /// and geometry and, for several bodies with detection on, `DetectSimulationContacts`
    /// detected their contacts.
    pub(crate) fn handle_run_simulation(&mut self, tab_id: StudioTabId, connected_clients: u32) -> (ServerResponse, bool) {
        let idx = match self.simulation_tab_idx(tab_id) {
            Ok(i) => i,
            Err(e) => return e,
        };
        let prepared = self.prepare_simulation(idx);
        if prepared.is_ok() && self.simulation_contacts_outdated(tab_id, self.tabs[idx].simulation.as_ref().expect("simulation tab")) {
            return err("Detect contacts first: the study bodies or their geometry changed since the last detection");
        }
        let def = self.tabs[idx].simulation.as_ref().expect("simulation tab");
        let mesh_key = self.simulation_mesh_key(def);
        let meshes = self.sim_meshes.get(&tab_id).filter(|c| c.key == mesh_key).map(|c| Arc::clone(&c.meshes));
        if prepared.is_ok() && meshes.is_none() {
            return err("Mesh the study first: there is no mesh of the current bodies, mesh settings and geometry");
        }
        let stamp = self.simulation_result_stamp(def);
        self.epoch += 1;
        match prepared {
            Err(message) => {
                self.sim_jobs.remove(&tab_id);
                self.tabs[idx].simulation_run.status = SimulationStatus::Error { message };
            }
            Ok(study) => {
                let meshes = meshes.expect("checked");
                self.spawn_simulation_job(idx, stamp, "Starting", move |stop, send| run_study(study, &meshes, stop, send));
            }
        }
        (ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(tab_id, connected_clients))), true)
    }

    /// Starts a topology optimisation of the study of Simulation tab `tab_id`
    /// on the simulation worker thread, with the same preconditions as `RunSimulation` (valid
    /// study, current mesh, contacts detected). Progress arrives as `Running` stages through
    /// [`Self::poll_simulations`]; the end state is `Done` with the final design's results in
    /// `SimulationRun::results` and its density in [`Self::simulation_density_field`]. Err =
    /// refused (status unchanged); a study that fails later ends in `Error`.
    pub fn optimize_simulation_topology(&mut self, tab_id: StudioTabId, study: TopologyStudy) -> Result<(), String> {
        let message = |e: (ServerResponse, bool)| match e.0 {
            ServerResponse::Error { message } => message,
            other => format!("{other:?}"),
        };
        let idx = self.simulation_tab_idx(tab_id).map_err(message)?;
        let prepared = self.prepare_simulation(idx)?;
        let def = self.tabs[idx].simulation.as_ref().expect("simulation tab");
        if self.simulation_contacts_outdated(tab_id, def) {
            return Err("Detect contacts first: the study bodies or their geometry changed since the last detection".into());
        }
        let mesh_key = self.simulation_mesh_key(def);
        let Some(meshes) = self.sim_meshes.get(&tab_id).filter(|c| c.key == mesh_key).map(|c| Arc::clone(&c.meshes)) else {
            return Err("Mesh the study first: there is no mesh of the current bodies, mesh settings and geometry".into());
        };
        let Some(design) = def.bodies.iter().position(|b| b.body == study.design_body) else {
            return Err(format!("{:?} is not in the study", study.design_body));
        };
        if let Some(f) = study.keep_out_faces.iter().find(|f| f.body != study.design_body) {
            return Err(format!("Keep-out face #{} is not on the design body", f.face_id));
        }
        let mut settings = TopologySettings::new(design, study.volume_fraction);
        settings.keep_faces = study.keep_out_faces.iter().map(|f| f.face_id as u64).collect();
        if let Some(n) = study.max_iterations {
            settings.max_iterations = n;
        }
        let stamp = self.simulation_result_stamp(def);
        self.epoch += 1;
        self.spawn_simulation_job(idx, stamp, "Optimising", move |stop, send| run_topology(prepared, &meshes, settings, stop, send));
        Ok(())
    }

    /// Density field of the last topology optimisation of tab `tab_id`; kept
    /// while its results are shown (also when they go `Stale`), dropped by a plain run.
    pub fn simulation_density_field(&self, tab_id: StudioTabId) -> Option<&SimDensityField> {
        self.sim_densities.get(&tab_id)
    }

    /// Applies the progress / results of running studies. Returns true when any run status
    /// changed (the caller broadcasts snapshots).
    pub fn poll_simulations(&mut self) -> bool {
        let mut changed = false;
        let tab_ids: Vec<StudioTabId> = self.sim_jobs.keys().copied().collect();
        for tab_id in tab_ids {
            let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id && t.simulation.is_some()) else {
                self.sim_jobs.remove(&tab_id);
                continue;
            };
            let mut finished = None;
            let mut progress = None;
            {
                let job = &self.sim_jobs[&tab_id];
                let rx = job.rx.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    match rx.try_recv() {
                        Ok(SimMsg::Progress(p, stage)) => progress = Some((p, stage)),
                        Ok(SimMsg::Done(r)) => {
                            finished = Some(r);
                            break;
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            finished = Some(Err("The solver stopped unexpectedly".into()));
                            break;
                        }
                    }
                }
            }
            let run = &mut self.tabs[idx].simulation_run;
            if let Some(r) = finished {
                let job = self.sim_jobs.remove(&tab_id).expect("job");
                match r {
                    Ok(SimOutcome::Solved(results)) => {
                        run.results = Some(results);
                        run.status = SimulationStatus::Done;
                        self.sim_result_stamps.insert(tab_id, job.stamp);
                        self.sim_densities.remove(&tab_id);
                    }
                    Ok(SimOutcome::Optimized(results, density)) => {
                        run.results = Some(results);
                        run.status = SimulationStatus::Done;
                        self.sim_result_stamps.insert(tab_id, job.stamp);
                        self.sim_densities.insert(tab_id, density);
                    }
                    Ok(SimOutcome::Meshed { meshes, preview }) => {
                        run.mesh = Some(preview);
                        run.status = SimulationStatus::Meshed;
                        self.sim_meshes.insert(tab_id, SimMeshCache { key: job.stamp, meshes: Arc::new(meshes) });
                    }
                    Err(message) => run.status = SimulationStatus::Error { message },
                }
                changed = true;
            } else if let Some((progress, stage)) = progress {
                run.status = SimulationStatus::Running { progress, stage };
                changed = true;
            }
        }
        if changed {
            self.epoch += 1;
            // Geometry may have changed while the study ran.
            self.refresh_simulation_staleness();
        }
        changed
    }

    /// `true` while a study of tab `tab_id` runs on its worker thread.
    pub fn simulation_running(&self, tab_id: StudioTabId) -> bool {
        self.sim_jobs.contains_key(&tab_id)
    }

    /// Simulation worker threads still alive, including cancelled ones that have not stopped
    /// yet.
    pub fn simulation_workers(&self) -> usize {
        self.sim_workers.load(Ordering::SeqCst)
    }
}

/// Counts a live worker thread in `ServerEngine::sim_workers` until dropped.
struct WorkerGuard(Arc<AtomicUsize>);

impl WorkerGuard {
    fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The mesher / solver message for `e`; a cancelled job says so (it is never reported).
fn fea_message(e: FeaError) -> String {
    match e {
        FeaError::Cancelled => "cancelled".into(),
        other => other.to_string(),
    }
}

/// The display preview of one body's volume mesh.
fn body_mesh_preview(body: SimBodyRef, mesh: &TetMesh) -> SimBodyMesh {
    let mut edges = std::collections::BTreeSet::new();
    for t in &mesh.tets {
        for [i, j] in TET_EDGES {
            let (a, b) = (t[i], t[j]);
            edges.insert([a.min(b), a.max(b)]);
        }
    }
    SimBodyMesh {
        body,
        node_positions_mm: mesh.nodes.iter().map(|v| [v[0] as f32, v[1] as f32, v[2] as f32]).collect(),
        display_triangles: mesh.display_triangles().iter().map(|t| t.nodes).collect(),
        element_edges: edges.into_iter().collect(),
        element_count: mesh.element_count() as u64,
        node_count: mesh.nodes.len() as u64,
    }
}

/// Meshes every study body (worker thread).
fn mesh_study(inputs: Vec<MeshInput>, stop: &AtomicBool, send: &dyn Fn(SimMsg)) -> Result<SimOutcome, String> {
    let started = Instant::now();
    let n = inputs.len();
    let mut meshes = Vec::with_capacity(n);
    let mut preview = SimMeshPreview::default();
    for (i, b) in inputs.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        send(SimMsg::Progress(0.05 + 0.9 * i as f32 / n as f32, format!("Meshing body {} of {n}", i + 1)));
        let mesh = mesh_body_cancellable(&b.surface, &b.settings, stop).map_err(|e| format!("Meshing {:?} failed: {}", b.body, fea_message(e)))?;
        preview.bodies.push(body_mesh_preview(b.body, &mesh));
        meshes.push(mesh);
    }
    preview.mesh_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(SimOutcome::Meshed { meshes, preview })
}

/// The solver model of a prepared study on its cached meshes.
fn study_model(study: &PreparedStudy, meshes: &[TetMesh]) -> StaticModel {
    StaticModel {
        bodies: study.bodies.iter().zip(meshes).map(|(b, m)| Body { mesh: m.clone(), material: b.material.clone() }).collect(),
        fixtures: study.fixtures.clone(),
        loads: study.loads.clone(),
        contacts: study.contacts.clone(),
        contact_tolerance_mm: study.contact_tolerance_mm,
    }
}

/// The solver error as shown to the user (bodies named instead of their index).
fn solver_message(study: &PreparedStudy, e: FeaError) -> String {
    match e {
        FeaError::UnderConstrained(m) => {
            let mut m = m;
            for (i, b) in study.bodies.iter().enumerate().rev() {
                m = m.replace(&format!("body {i}"), &format!("{:?}", b.body));
            }
            format!("The model is under-constrained: {m}")
        }
        other => fea_message(other),
    }
}

/// The wire results of a solved model.
fn study_results(study: &PreparedStudy, model: &StaticModel, result: &StaticResult, started: Instant) -> SimulationResults {
    let to_f32 = |v: &[f64; 3]| [v[0] as f32, v[1] as f32, v[2] as f32];
    let bodies = model
        .bodies
        .iter()
        .zip(&result.bodies)
        .zip(&study.bodies)
        .map(|((body, r), prep)| {
            let tris = body.mesh.display_triangles();
            let mut out = SimBodyResult {
                node_positions_mm: body.mesh.nodes.iter().map(to_f32).collect(),
                node_displacements_mm: r.displacements_mm.iter().map(to_f32).collect(),
                node_von_mises_mpa: r.node_von_mises_mpa.iter().map(|v| *v as f32).collect(),
                element_von_mises_mpa: r.element_von_mises_mpa.iter().map(|v| *v as f32).collect(),
                surface_triangles: tris.iter().map(|t| t.nodes).collect(),
                surface_triangle_elements: tris.iter().map(|t| t.element).collect(),
                surface_triangle_face_ids: tris.iter().map(|t| t.face_id as FaceId).collect(),
                ..SimBodyResult::empty(prep.body)
            };
            out.compute_extrema(prep.yield_strength_mpa);
            out
        })
        .collect();
    SimulationResults::from_bodies(bodies, started.elapsed().as_secs_f64() * 1000.0)
}

/// Solves a prepared study on its cached meshes (worker thread).
fn run_study(study: PreparedStudy, meshes: &[TetMesh], stop: &AtomicBool, send: &dyn Fn(SimMsg)) -> Result<SimOutcome, String> {
    let started = Instant::now();
    let model = study_model(&study, meshes);
    if stop.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    send(SimMsg::Progress(0.1, "Solving".into()));
    let result = solve_static_cancellable(&model, stop).map_err(|e| solver_message(&study, e))?;
    send(SimMsg::Progress(0.95, "Results".into()));
    Ok(SimOutcome::Solved(study_results(&study, &model, &result, started)))
}

/// Topology optimisation of a prepared study on its cached meshes (worker thread): one
/// progress message per analysed design.
fn run_topology(study: PreparedStudy, meshes: &[TetMesh], settings: TopologySettings, stop: &AtomicBool, send: &dyn Fn(SimMsg)) -> Result<SimOutcome, String> {
    let started = Instant::now();
    let model = study_model(&study, meshes);
    if stop.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    send(SimMsg::Progress(0.05, "Optimising".into()));
    let max = settings.max_iterations;
    let opt = optimize_topology_cancellable(&model, &settings, stop, &mut |it| {
        let progress = 0.05 + 0.9 * it.iteration as f32 / max as f32;
        send(SimMsg::Progress(progress, format!("Optimising: iteration {} of at most {max}, compliance {:.4} N mm", it.iteration, it.compliance_nmm)));
    })
    .map_err(|e| solver_message(&study, e))?;
    let results = study_results(&study, &model, &opt.analysis, started);
    let mesh = &model.bodies[settings.design_body].mesh;
    let density = SimDensityField {
        body: study.bodies[settings.design_body].body,
        node_positions_mm: mesh.nodes.iter().map(|v| [v[0] as f32, v[1] as f32, v[2] as f32]).collect(),
        surface_triangles: mesh.display_triangles().iter().map(|t| t.nodes).collect(),
        node_density: opt.node_density.iter().map(|d| *d as f32).collect(),
        element_density: opt.element_density.iter().map(|d| *d as f32).collect(),
        compliance_history_nmm: opt.history.iter().map(|h| h.compliance_nmm).collect(),
        volume_fraction: opt.history.last().map_or(0.0, |h| h.volume_fraction),
        converged: opt.converged,
    };
    Ok(SimOutcome::Optimized(results, density))
}
