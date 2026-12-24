#![forbid(unsafe_code)]

pub mod assembly;
#[cfg(test)]
mod assembly_tests;
#[cfg(test)]
mod client_request_tests;
mod datum_display;
mod drawing;
mod inspect;
mod simulation;
pub use simulation::{SimDensityField, SimulationNotify, TopologyStudy};
pub mod gateway;
pub mod hub;
pub mod mesh_ledger;
#[cfg(test)]
mod wire_tests;
pub mod node;
pub mod remote_clients;
#[cfg(test)]
mod node_tests;
pub mod session;
pub mod sync;
pub mod util;
pub mod xref;
pub mod config;
#[doc(hidden)]
pub mod bench;
#[doc(hidden)]
pub mod scale_fixture;
#[cfg(test)]
mod scale_tests;
#[cfg(test)]
mod review_tests;

pub use node::{NodeHandle, start_node};

use std::collections::HashMap;
use std::net::ToSocketAddrs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::time::Instant;

use log::warn;
use serde::{Deserialize, Serialize};
use inventia_kernel::{CadKernel, OcctKernel, PartOverrides, refresh_sketch_loops};
use inventia_math::{DVec2, DVec3, DatumPlane, PlaneFrame3, RebuildMetrics};
use inventia_protocol::{
    AssemblyInstance, BRepSceneMesh, BranchInfo, CatalogPartEntry, ClientRequest,
    ConnectedPeerInfo, DocumentSnapshot, ExtrudeData, ExtrudeMode, FaceId, FaceSurfaceKind, FeatureId,
    FeatureNode, CustomScriptManifest, HistoryEntry,
    MateReferenceDef, MeshHash, PartAppearance, PartBody, PartId, PartMaterial, RevolveAxis, RevolveData, SavedStudioTab, ServerResponse, SharedMesh,
    SketchData, SketchPlaneRef, SketchSegment, StudioTabId, StudioTabKind, StudioTabSummary, TreeFolder,
};
use inventia_protocol::cloud::{DocSyncState, DocumentInfo, DocumentState};
use inventia_vault::IdAllocator;

/// The one display field a bulk part-appearance request changes.
#[derive(Clone, Copy, Debug)]
enum PartAppearanceChange {
    Visible(bool),
    Color([f32; 4]),
    Transparent(bool),
}

/// Process-unique geometry revision (see `StudioTab::geometry_rev`).
pub fn next_geometry_rev() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Bound of [`ServerEngine::eval_cache`] entries (cleared wholesale when exceeded).
const EVAL_CACHE_MAX: usize = 256;

#[derive(Clone, Debug)]
pub struct StudioUndoSnap {
    pub features: Vec<FeatureNode>,
    pub part_visibility: HashMap<PartId, bool>,
    pub part_colors: HashMap<PartId, [f32; 4]>,
    pub part_materials: HashMap<PartId, PartMaterial>,
    pub assembly_instances: Vec<AssemblyInstance>,
    pub variables: Vec<inventia_math::StudioVariable>,
    pub assembly_mates: Vec<inventia_math::AssemblyMateSpec>,
    pub folders: Vec<TreeFolder>,
    pub mate_references: Vec<MateReferenceDef>,
    pub part_transparencies: HashMap<PartId, bool>,
    pub part_names: HashMap<PartId, String>,
    pub isolated_part_id: Option<PartId>,
    pub datum_display: inventia_protocol::DatumDisplayTable,
    pub hidden_connectors: Vec<u64>,
    pub drawing: Option<inventia_protocol::DrawingDef>,
    pub simulation: Option<inventia_protocol::SimulationDef>,
}

pub struct StudioTab {
    pub id: StudioTabId,
    pub name: String,
    pub is_assembly: bool,
    pub features: Vec<FeatureNode>,
    pub parts: Vec<PartBody>,
    /// Bounds-only (the merged all-parts mesh is no longer built; clients draw per-part
    /// meshes). Sent in snapshots for fit-all / view cube.
    pub scene: BRepSceneMesh,
    /// Unique geometry revision, renewed on every rebuild (cache key for configured / derived
    /// evaluations that read this tab's parts).
    pub geometry_rev: u64,
    pub preview_feature: Option<FeatureNode>,
    pub preview_mesh: Option<BRepSceneMesh>,
    pub preview_is_cut: bool,
    pub rollback_before: Option<FeatureId>,
    pub part_visibility: HashMap<PartId, bool>,
    pub part_colors: HashMap<PartId, [f32; 4]>,
    pub part_materials: HashMap<PartId, PartMaterial>,
    pub rebuild_ms: f64,
    pub metrics: RebuildMetrics,
    pub last_error: Option<String>,
    /// Concrete OCCT kernel (drawing projection needs its cached B-Rep bodies).
    pub kernel: Box<OcctKernel>,
    pub assembly_instances: Vec<AssemblyInstance>,
    pub variables: Vec<inventia_math::StudioVariable>,
    pub assembly_mates: Vec<inventia_math::AssemblyMateSpec>,
    pub folders: Vec<TreeFolder>,
    pub mate_references: Vec<MateReferenceDef>,
    pub part_transparencies: HashMap<PartId, bool>,
    pub part_names: HashMap<PartId, String>,
    pub isolated_part_id: Option<PartId>,
    /// Names / visibility / display sizes of the default datums (display only).
    pub datum_display: inventia_protocol::DatumDisplayTable,
    /// Assembly tabs: referenced Part Studio connectors hidden in this assembly only (sorted
    /// ids; see `SavedStudioTab::hidden_connectors`).
    pub hidden_connectors: Vec<u64>,
    /// Drawing tabs only (`is_assembly` is false): sheet and views. A Drawing tab has no
    /// features and never rebuilds.
    pub drawing: Option<inventia_protocol::DrawingDef>,
    /// Simulation tabs only (`is_assembly` is false): the study. A Simulation tab has no
    /// features and never rebuilds.
    pub simulation: Option<inventia_protocol::SimulationDef>,
    /// Simulation tabs: run status + last results. Runtime only (not saved, not in undo).
    pub simulation_run: inventia_protocol::SimulationRun,
    pub undo_stack: Vec<StudioUndoSnap>,
    pub redo_stack: Vec<StudioUndoSnap>,
}

impl StudioTab {
    pub fn new_part_studio(id: StudioTabId, name: String, kernel: Box<OcctKernel>) -> Self {
        Self {
            id,
            name,
            is_assembly: false,
            features: Vec::new(),
            parts: Vec::new(),
            scene: BRepSceneMesh::default(),
            geometry_rev: next_geometry_rev(),
            preview_feature: None,
            preview_mesh: None,
            preview_is_cut: false,
            rollback_before: None,
            part_visibility: HashMap::new(),
            part_colors: HashMap::new(),
            part_materials: HashMap::new(),
            rebuild_ms: 0.0,
            metrics: RebuildMetrics::default(),
            last_error: None,
            kernel,
            assembly_instances: Vec::new(),
            variables: Vec::new(),
            assembly_mates: Vec::new(),
            folders: Vec::new(),
            mate_references: Vec::new(),
            part_transparencies: HashMap::new(),
            part_names: HashMap::new(),
            isolated_part_id: None,
            datum_display: Vec::new(),
            hidden_connectors: Vec::new(),
            drawing: None,
            simulation: None,
            simulation_run: inventia_protocol::SimulationRun::default(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    pub fn new_assembly(id: StudioTabId, name: String) -> Self {
        Self {
            id,
            name,
            is_assembly: true,
            features: Vec::new(),
            parts: Vec::new(),
            scene: BRepSceneMesh::default(),
            geometry_rev: next_geometry_rev(),
            preview_feature: None,
            preview_mesh: None,
            preview_is_cut: false,
            rollback_before: None,
            part_visibility: HashMap::new(),
            part_colors: HashMap::new(),
            part_materials: HashMap::new(),
            rebuild_ms: 0.0,
            metrics: RebuildMetrics::default(),
            last_error: None,
            kernel: Box::new(OcctKernel::default()),
            assembly_instances: Vec::new(),
            variables: Vec::new(),
            assembly_mates: Vec::new(),
            folders: Vec::new(),
            mate_references: Vec::new(),
            part_transparencies: HashMap::new(),
            part_names: HashMap::new(),
            isolated_part_id: None,
            datum_display: Vec::new(),
            hidden_connectors: Vec::new(),
            drawing: None,
            simulation: None,
            simulation_run: inventia_protocol::SimulationRun::default(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }

    /// An empty Drawing tab (A3 landscape sheet, no views).
    pub fn new_drawing(id: StudioTabId, name: String) -> Self {
        let mut tab = Self::new_part_studio(id, name, Box::new(OcctKernel::default()));
        tab.drawing = Some(inventia_protocol::DrawingDef::default());
        tab
    }

    /// An empty Simulation tab (no model selected yet).
    pub fn new_simulation(id: StudioTabId, name: String) -> Self {
        let mut tab = Self::new_part_studio(id, name, Box::new(OcctKernel::default()));
        tab.simulation = Some(inventia_protocol::SimulationDef::default());
        tab
    }

    /// An empty tab of `kind`.
    pub fn new_of_kind(id: StudioTabId, name: String, kind: StudioTabKind) -> Self {
        match kind {
            StudioTabKind::PartStudio => Self::new_part_studio(id, name, Box::new(OcctKernel::default())),
            StudioTabKind::Assembly => Self::new_assembly(id, name),
            StudioTabKind::Drawing => Self::new_drawing(id, name),
            StudioTabKind::Simulation => Self::new_simulation(id, name),
        }
    }

    pub fn kind(&self) -> StudioTabKind {
        if self.is_assembly {
            StudioTabKind::Assembly
        } else if self.drawing.is_some() {
            StudioTabKind::Drawing
        } else if self.simulation.is_some() {
            StudioTabKind::Simulation
        } else {
            StudioTabKind::PartStudio
        }
    }

    pub fn is_part_studio(&self) -> bool {
        self.kind() == StudioTabKind::PartStudio
    }

    pub fn push_undo(&mut self) {
        self.undo_stack.push(StudioUndoSnap {
            features: self.features.clone(),
            part_visibility: self.part_visibility.clone(),
            part_colors: self.part_colors.clone(),
            part_materials: self.part_materials.clone(),
            assembly_instances: self.assembly_instances.clone(),
            variables: self.variables.clone(),
            assembly_mates: self.assembly_mates.clone(),
            folders: self.folders.clone(),
            mate_references: self.mate_references.clone(),
            part_transparencies: self.part_transparencies.clone(),
            part_names: self.part_names.clone(),
            isolated_part_id: self.isolated_part_id,
            datum_display: self.datum_display.clone(),
            hidden_connectors: self.hidden_connectors.clone(),
            drawing: self.drawing.clone(),
            simulation: self.simulation.clone(),
        });
        self.redo_stack.clear();
    }

    pub fn undo(&mut self) -> bool {
        if let Some(snap) = self.undo_stack.pop() {
            self.redo_stack.push(StudioUndoSnap {
                features: self.features.clone(),
                part_visibility: self.part_visibility.clone(),
                part_colors: self.part_colors.clone(),
                part_materials: self.part_materials.clone(),
                assembly_instances: self.assembly_instances.clone(),
                variables: self.variables.clone(),
                assembly_mates: self.assembly_mates.clone(),
                folders: self.folders.clone(),
                mate_references: self.mate_references.clone(),
                part_transparencies: self.part_transparencies.clone(),
                part_names: self.part_names.clone(),
                isolated_part_id: self.isolated_part_id,
                datum_display: self.datum_display.clone(),
                hidden_connectors: self.hidden_connectors.clone(),
                drawing: self.drawing.clone(),
                simulation: self.simulation.clone(),
            });
            self.features = snap.features;
            self.part_visibility = snap.part_visibility;
            self.part_colors = snap.part_colors;
            self.part_materials = snap.part_materials;
            self.assembly_instances = snap.assembly_instances;
            self.variables = snap.variables;
            self.assembly_mates = snap.assembly_mates;
            self.folders = snap.folders;
            self.mate_references = snap.mate_references;
            self.part_transparencies = snap.part_transparencies;
            self.part_names = snap.part_names;
            self.isolated_part_id = snap.isolated_part_id;
            self.datum_display = snap.datum_display;
            self.hidden_connectors = snap.hidden_connectors;
            self.drawing = snap.drawing;
            if self.simulation.is_some() || snap.simulation.is_some() {
                self.simulation_run.mark_stale();
            }
            self.simulation = snap.simulation;
            self.rollback_before = None;
            self.preview_feature = None;
            if !self.is_assembly {
                self.rebuild();
            }
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self) -> bool {
        if let Some(snap) = self.redo_stack.pop() {
            self.undo_stack.push(StudioUndoSnap {
                features: self.features.clone(),
                part_visibility: self.part_visibility.clone(),
                part_colors: self.part_colors.clone(),
                part_materials: self.part_materials.clone(),
                assembly_instances: self.assembly_instances.clone(),
                variables: self.variables.clone(),
                assembly_mates: self.assembly_mates.clone(),
                folders: self.folders.clone(),
                mate_references: self.mate_references.clone(),
                part_transparencies: self.part_transparencies.clone(),
                part_names: self.part_names.clone(),
                isolated_part_id: self.isolated_part_id,
                datum_display: self.datum_display.clone(),
                hidden_connectors: self.hidden_connectors.clone(),
                drawing: self.drawing.clone(),
                simulation: self.simulation.clone(),
            });
            self.features = snap.features;
            self.part_visibility = snap.part_visibility;
            self.part_colors = snap.part_colors;
            self.part_materials = snap.part_materials;
            self.assembly_instances = snap.assembly_instances;
            self.variables = snap.variables;
            self.assembly_mates = snap.assembly_mates;
            self.folders = snap.folders;
            self.mate_references = snap.mate_references;
            self.part_transparencies = snap.part_transparencies;
            self.part_names = snap.part_names;
            self.isolated_part_id = snap.isolated_part_id;
            self.datum_display = snap.datum_display;
            self.hidden_connectors = snap.hidden_connectors;
            self.drawing = snap.drawing;
            if self.simulation.is_some() || snap.simulation.is_some() {
                self.simulation_run.mark_stale();
            }
            self.simulation = snap.simulation;
            self.rollback_before = None;
            self.preview_feature = None;
            if !self.is_assembly {
                self.rebuild();
            }
            true
        } else {
            false
        }
    }

    /// Copies the user's part names, colours and materials into the kernel's caches before a
    /// STEP export: they are server-side overrides (rename / colour / material requests do not
    /// rebuild), so the kernel would otherwise write the values of the last rebuild.
    fn sync_kernel_part_overrides(&mut self) {
        for body in &mut self.kernel.cached_bodies {
            if let Some(n) = self.part_names.get(&body.0) {
                body.1.clone_from(n);
            }
        }
        for part in &mut self.kernel.last_parts {
            if let Some(&c) = self.part_colors.get(&part.part_id) {
                part.color_rgba = c;
            }
            if let Some(m) = self.part_materials.get(&part.part_id) {
                part.material = Some(m.clone());
            }
        }
    }

    pub fn rebuild(&mut self) {
        if !self.is_part_studio() {
            return;
        }
        let t0 = Instant::now();
        let overrides = PartOverrides::new(
            &self.part_visibility,
            &self.part_colors,
            &self.part_materials,
        );
        match self.kernel.rebuild_with_vars(
            &mut self.features,
            self.preview_feature.as_ref(),
            self.rollback_before,
            &overrides,
            &self.variables,
        ) {
            Ok(out) => {
                // Failed features are skipped by the kernel (every other feature, before or
                // after, is still evaluated): report them, but keep the fresh geometry.
                self.last_error = out.error_summary();
                let mut parts = out.parts;
                for p in &mut parts {
                    if let Some(&tr) = self.part_transparencies.get(&p.part_id) {
                        p.transparent = tr;
                    }
                    if let Some(nm) = self.part_names.get(&p.part_id) {
                        p.name = nm.clone();
                    }
                    p.mate_references = self
                        .mate_references
                        .iter()
                        .filter(|mc| mc.part_id == p.part_id)
                        .cloned()
                        .collect();
                }
                self.parts = parts;
                self.scene = BRepSceneMesh { bounds: out.combined_scene.bounds, ..Default::default() };
                self.geometry_rev = next_geometry_rev();
                self.preview_mesh = out.preview_mesh;
                self.preview_is_cut = out.preview_is_cut;
                self.metrics = out.metrics;
            }
            Err(err) => {
                // Nothing at all was built: serve no stale geometry or preview.
                self.parts.clear();
                self.scene = BRepSceneMesh::default();
                self.geometry_rev = next_geometry_rev();
                self.preview_mesh = None;
                self.preview_is_cut = false;
                self.last_error = Some(err.to_string());
            }
        }
        self.rebuild_ms = t0.elapsed().as_secs_f64() * 1000.0;
    }

    pub fn upsert_instance(&mut self, mut instance: AssemblyInstance, ids: &mut IdAllocator) -> u64 {
        let is_existing = instance.instance_id != 0
            && self.assembly_instances.iter().any(|i| i.instance_id == instance.instance_id);

        let inst_id = if is_existing {
            // A rename onto another instance's name gets a unique `<n>` tag (no duplicates).
            let id = instance.instance_id;
            if self.assembly_instances.iter().any(|i| i.instance_id != id && i.name == instance.name) {
                let others: Vec<AssemblyInstance> =
                    self.assembly_instances.iter().filter(|i| i.instance_id != id).cloned().collect();
                ensure_unique_instance_tag(&mut instance.name, &others);
            }
            id
        } else {
            // Ids are replica-unique (salted) so concurrent branches / nodes never collide.
            let id = if instance.instance_id != 0 { instance.instance_id } else { ids.next_id() };
            instance.instance_id = id;
            ensure_unique_instance_tag(&mut instance.name, &self.assembly_instances);
            id
        };

        if let Some(pos) = self.assembly_instances.iter().position(|i| i.instance_id == inst_id) {
            self.assembly_instances[pos] = instance;
        } else {
            self.assembly_instances.push(instance);
        }
        inst_id
    }

    pub fn solve_assembly_mates(&mut self, fixed_instance_id: Option<u64>) {
        solve_tab_assembly_mates(self, fixed_instance_id);
    }
}

fn parse_instance_tag(name: &str) -> Option<(&str, u32)> {
    let trimmed = name.trim();
    if trimmed.ends_with('>')
        && let Some(open_idx) = trimmed.rfind('<') {
            let num_str = &trimmed[open_idx + 1..trimmed.len() - 1];
            if let Ok(num) = num_str.parse::<u32>()
                && num > 0 {
                    let base = trimmed[..open_idx].trim_end();
                    return Some((base, num));
                }
        }
    None
}

fn strip_instance_suffix(name: &str) -> String {
    let mut trimmed = name.trim();
    loop {
        let prev = trimmed;
        if trimmed.ends_with('>')
            && let Some(open_idx) = trimmed.rfind('<') {
                trimmed = trimmed[..open_idx].trim_end();
        } else if trimmed.ends_with(')')
            && let Some(open_idx) = trimmed.rfind('(') {
                trimmed = trimmed[..open_idx].trim_end();
        }
        if trimmed == prev {
            break;
        }
    }
    if trimmed.is_empty() {
        name.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn ensure_unique_instance_tag(name: &mut String, existing: &[AssemblyInstance]) {
    let trimmed = name.trim();
    if let Some((base, _num)) = parse_instance_tag(trimmed) {
        if !existing.iter().any(|i| i.name == trimmed) {
            *name = trimmed.to_string();
            return;
        }
        let base = base.to_string();
        for n in 1..=100_000 {
            let candidate = format!("{base} <{n}>");
            if !existing.iter().any(|i| i.name == candidate) {
                *name = candidate;
                return;
            }
        }
    } else {
        let base = strip_instance_suffix(trimmed);
        for n in 1..=100_000 {
            let candidate = format!("{base} <{n}>");
            if !existing.iter().any(|i| i.name == candidate) {
                *name = candidate;
                return;
            }
        }
    }
}

fn current_timestamp_str() -> String {
    util::format_timestamp_ms(util::now_ms())
}

#[derive(Clone, Debug)]
pub struct SavedProjectState {
    pub tabs: Vec<SavedStudioTab>,
    pub active_tab_id: StudioTabId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Default `127.0.0.1` (this machine only). A non-loopback address needs `allow_remote`.
    pub bind_addr: String,
    pub port: u16,          // default 7878
    pub node_name: String,  // default "Inventia-CAD-Server"
    pub location: String,   // default "LAN / Self-Hosted"
    pub max_clients: usize, // default 32
    /// Node data directory holding `node.sqlite3` (the vault). `None` = the per-user data dir
    /// (`%APPDATA%/inventia/node`).
    #[serde(default)]
    pub data_dir: Option<String>,
    /// TLS certificate + key for non-loopback clients (`[tls]` in the config). Unset = a
    /// self-signed pair generated once in the data directory (clients pin it on first use).
    #[serde(default)]
    pub tls: inventia_protocol::transport::TlsFiles,
    /// Serve clients on other machines (`--allow-remote`). Required for a
    /// non-loopback `bind_addr`. Such clients use TLS and must sign in with an account of
    /// `remote_hub` before anything else; they then run as that account (one account node per
    /// account, `remote_clients`), never as this node's user.
    #[serde(default)]
    pub allow_remote: bool,
    /// Hub (`host:port`) whose accounts remote clients sign in with (`--remote-hub`). Required
    /// with `allow_remote`.
    #[serde(default)]
    pub remote_hub: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1".to_string(),
            port: 7878,
            node_name: "Inventia-CAD-Server".to_string(),
            location: "LAN / Self-Hosted".to_string(),
            max_clients: 32,
            data_dir: None,
            tls: Default::default(),
            allow_remote: false,
            remote_hub: None,
        }
    }
}

impl ServerConfig {
    pub fn socket_addr_string(&self) -> String {
        format!("{}:{}", self.bind_addr, self.port)
    }

    /// Directory of the node vault (`node.sqlite3`).
    pub fn resolved_data_dir(&self) -> std::path::PathBuf {
        match &self.data_dir {
            Some(d) => std::path::PathBuf::from(d),
            None => util::default_node_data_dir(),
        }
    }
}

pub fn update_mate_frame_for_part_change(
    frame: &mut inventia_math::MateFrame,
    old_part: &PartBody,
    new_part: &PartBody,
) {
    let old_p = DVec3::from_array(frame.origin_local_mm);
    let z_dir = DVec3::from_array(frame.z_axis_local).normalize_or_zero();

    // 1. Check if connector matches an existing mate reference on old_part / new_part that was dynamically regenerated
    for old_mc in &old_part.mate_references {
        let mc_p = DVec3::from_array(old_mc.resolved_frame().origin_local_mm);
        if (mc_p - old_p).length() < 1e-3
            && let Some(new_mc) = new_part.mate_references.iter().find(|nmc| nmc.id == old_mc.id)
        {
            let new_frame = new_mc.resolved_frame();
            let new_mc_p = DVec3::from_array(new_frame.origin_local_mm);
            if (new_mc_p - mc_p).length() > 1e-3 {
                *frame = new_frame;
                return;
            }
        }
    }

    // 2. Identify primary standoff/cylinder axis if any
    let mut cylinder_axis = None;
    for face in &old_part.mesh.faces {
        if let FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. } = face.kind {
            let u = axis_dir.normalize_or_zero();
            if u.length() > 0.5 {
                cylinder_axis = Some((axis_origin, u));
                break;
            }
        }
    }

    let default_axis = cylinder_axis.map(|(_, u)| u).unwrap_or_else(|| {
        if z_dir.length() > 0.5 {
            z_dir
        } else {
            DVec3::new(0.0, 0.0, 1.0)
        }
    });

    // 3. Planar End Cap Matching:
    // Check if old_p lies on or close to a planar face in old_part
    let mut best_old_plane: Option<(FaceId, DVec3, DVec3)> = None;
    let mut min_plane_dist = 2.0; // mm tolerance

    for face in &old_part.mesh.faces {
        if let FaceSurfaceKind::Plane { origin, normal } = face.kind {
            let norm = normal.normalize_or_zero();
            let dist = (old_p - origin).dot(norm).abs();
            if dist < min_plane_dist {
                min_plane_dist = dist;
                best_old_plane = Some((face.face_id, origin, norm));
            }
        }
    }

    if let Some((_face_id, old_face_orig, old_norm)) = best_old_plane {
        let axis_align = old_norm.dot(default_axis);
        let is_end_cap = axis_align.abs() > 0.8;

        // Find candidate planar faces in new_part with matching outward normal: new_norm · old_norm > 0.90
        let mut matching_new_planes: Vec<(FaceId, DVec3, DVec3)> = Vec::new();
        for face in &new_part.mesh.faces {
            if let FaceSurfaceKind::Plane { origin, normal } = face.kind {
                let new_norm = normal.normalize_or_zero();
                if new_norm.dot(old_norm) > 0.90 {
                    matching_new_planes.push((face.face_id, origin, new_norm));
                }
            }
        }

        if !matching_new_planes.is_empty() {
            // Select target plane based on axial rank:
            // If top cap (axis_align > 0), choose the plane with maximum projection along default_axis
            // If bottom cap (axis_align < 0), choose the plane with minimum projection along default_axis
            let chosen_plane = if is_end_cap {
                if axis_align > 0.0 {
                    matching_new_planes.into_iter().max_by(|a, b| {
                        a.1.dot(default_axis).partial_cmp(&b.1.dot(default_axis)).unwrap_or(std::cmp::Ordering::Equal)
                    })
                } else {
                    matching_new_planes.into_iter().min_by(|a, b| {
                        a.1.dot(default_axis).partial_cmp(&b.1.dot(default_axis)).unwrap_or(std::cmp::Ordering::Equal)
                    })
                }
            } else {
                matching_new_planes.into_iter().min_by(|a, b| {
                    (a.1 - old_p).length().partial_cmp(&(b.1 - old_p).length()).unwrap_or(std::cmp::Ordering::Equal)
                })
            };

            if let Some((_, new_origin, new_norm)) = chosen_plane {
                let lateral_offset = (old_p - old_face_orig) - (old_p - old_face_orig).dot(old_norm) * old_norm;
                let new_p = new_origin + lateral_offset;
                frame.origin_local_mm = new_p.to_array();
                if z_dir.dot(old_norm).abs() > 0.8 {
                    let sign = if z_dir.dot(old_norm) > 0.0 { 1.0 } else { -1.0 };
                    frame.z_axis_local = (new_norm * sign).to_array();
                }
                return;
            }
        }
    }

    let mut matched_cylinder = false;
    for face in &old_part.mesh.faces {
        if let FaceSurfaceKind::Cylinder { axis_origin, axis_dir, .. } = face.kind {
            let u = axis_dir.normalize_or_zero();
            if u.dot(z_dir).abs() > 0.98 {
                let v = old_p - axis_origin;
                let perp = v - v.dot(u) * u;
                if perp.length() < 0.5 {
                    let new_face_opt = new_part.mesh.faces.iter().find(|nf| {
                        nf.face_id == face.face_id && matches!(nf.kind, FaceSurfaceKind::Cylinder { .. })
                    }).or_else(|| {
                        new_part.mesh.faces.iter().find(|nf| {
                            if let FaceSurfaceKind::Cylinder { axis_dir: new_dir, .. } = nf.kind {
                                new_dir.normalize_or_zero().dot(u).abs() > 0.98
                            } else {
                                false
                            }
                        })
                    });

                    if let Some(new_face) = new_face_opt
                        && let FaceSurfaceKind::Cylinder { axis_origin: new_axis_origin, axis_dir: new_axis_dir, .. } = new_face.kind
                    {
                            let new_u = new_axis_dir.normalize_or_zero();
                            let axis_shift = new_axis_origin - axis_origin;
                            let perp_shift = axis_shift - axis_shift.dot(u) * u;
                            let mut new_p = old_p + perp_shift;

                            if let (Some(old_b), Some(new_b)) = (old_part.mesh.bounds, new_part.mesh.bounds) {
                                let old_axial = old_p.dot(u);
                                let old_corners = [
                                    DVec3::new(old_b.min.x as f64, old_b.min.y as f64, old_b.min.z as f64),
                                    DVec3::new(old_b.max.x as f64, old_b.min.y as f64, old_b.min.z as f64),
                                    DVec3::new(old_b.min.x as f64, old_b.max.y as f64, old_b.min.z as f64),
                                    DVec3::new(old_b.max.x as f64, old_b.max.y as f64, old_b.min.z as f64),
                                    DVec3::new(old_b.min.x as f64, old_b.min.y as f64, old_b.max.z as f64),
                                    DVec3::new(old_b.max.x as f64, old_b.min.y as f64, old_b.max.z as f64),
                                    DVec3::new(old_b.min.x as f64, old_b.max.y as f64, old_b.max.z as f64),
                                    DVec3::new(old_b.max.x as f64, old_b.max.y as f64, old_b.max.z as f64),
                                ];
                                let new_corners = [
                                    DVec3::new(new_b.min.x as f64, new_b.min.y as f64, new_b.min.z as f64),
                                    DVec3::new(new_b.max.x as f64, new_b.min.y as f64, new_b.min.z as f64),
                                    DVec3::new(new_b.min.x as f64, new_b.max.y as f64, new_b.min.z as f64),
                                    DVec3::new(new_b.max.x as f64, new_b.max.y as f64, new_b.min.z as f64),
                                    DVec3::new(new_b.min.x as f64, new_b.min.y as f64, new_b.max.z as f64),
                                    DVec3::new(new_b.max.x as f64, new_b.min.y as f64, new_b.max.z as f64),
                                    DVec3::new(new_b.min.x as f64, new_b.max.y as f64, new_b.max.z as f64),
                                    DVec3::new(new_b.max.x as f64, new_b.max.y as f64, new_b.max.z as f64),
                                ];
                                let old_axial_min = old_corners.iter().map(|c| c.dot(u)).fold(f64::INFINITY, f64::min);
                                let old_axial_max = old_corners.iter().map(|c| c.dot(u)).fold(f64::NEG_INFINITY, f64::max);
                                let new_axial_min = new_corners.iter().map(|c| c.dot(new_u)).fold(f64::INFINITY, f64::min);
                                let new_axial_max = new_corners.iter().map(|c| c.dot(new_u)).fold(f64::NEG_INFINITY, f64::max);

                                let old_axial_span = old_axial_max - old_axial_min;
                                let new_axial_span = new_axial_max - new_axial_min;
                                if old_axial_span > 1e-4 {
                                    let t = (old_axial - old_axial_min) / old_axial_span;
                                    let new_axial = new_axial_min + t * new_axial_span;
                                    new_p += (new_axial - old_axial) * u;
                                }
                            }
                            frame.origin_local_mm = new_p.to_array();
                            matched_cylinder = true;
                            break;
                    }
                }
            }
        }
    }

    if !matched_cylinder
        && let (Some(old_b), Some(new_b)) = (old_part.mesh.bounds, new_part.mesh.bounds)
    {
            let old_min_arr = old_b.min.to_array();
            let old_max_arr = old_b.max.to_array();
            let new_min_arr = new_b.min.to_array();
            let new_max_arr = new_b.max.to_array();
            for k in 0..3 {
                let old_min = old_min_arr[k] as f64;
                let old_max = old_max_arr[k] as f64;
                let old_span = old_max - old_min;
                let new_min = new_min_arr[k] as f64;
                let new_max = new_max_arr[k] as f64;
                let new_span = new_max - new_min;
                if old_span > 1e-4 {
                    let t = (old_p[k] - old_min) / old_span;
                    frame.origin_local_mm[k] = new_min + t * new_span;
                }
            }
        }
}

fn solve_tab_assembly_mates(tab: &mut StudioTab, fixed_instance_id: Option<u64>) {
    // Minimal-motion 6-DOF solve (see `assembly.rs` / `inventia_math::assembly_solver`).
    let dragged: Vec<u64> = fixed_instance_id.into_iter().collect();
    assembly::solve_tab_mates_dragged(tab, &dragged);
}

pub struct ServerEngine {
    pub epoch: u64,
    pub tabs: Vec<StudioTab>,
    pub active_tab_default: StudioTabId,
    /// Replica-unique id allocator for every persisted u64 id (features, tabs, instances, mates,
    /// connectors, folders). See `inventia_vault::ids`.
    pub ids: IdAllocator,
    pub active_branch: String,
    pub branches: Vec<BranchInfo>,
    pub history_log: Vec<HistoryEntry>,
    pub active_history_id: Option<u64>,
    pub unsynced_changes_count: u32,
    pub custom_scripts: Vec<CustomScriptManifest>,
    pub active_user_email: String,
    pub next_history_id: u64,
    /// Legacy (standalone, non-vault) in-memory history. Unused when `vault_backed`.
    pub history_states: HashMap<u64, SavedProjectState>,
    /// Engine is owned by a vault document session: mutations are committed by the session
    /// (labels queued in `pending_mutations`), VC fields are filled from the vault.
    pub vault_backed: bool,
    pub pending_mutations: Vec<String>,
    /// Extra responses for the requesting client, sent BEFORE the main response (e.g.
    /// `ReplicateReport`). Drained by the node per request.
    pub pending_replies: Vec<ServerResponse>,
    pub document: Option<DocumentInfo>,
    pub read_only: bool,
    pub sync_state: Option<DocSyncState>,
    /// Cross-document reference resolver (vault documents). `None` = legacy file paths only.
    pub resolver: Option<Arc<xref::Resolver>>,
    /// Set when an external reference could not be resolved because objects are not cached yet
    /// (a background fetch was requested; the session rebuilds when they arrive).
    pub xref_pending: AtomicBool,
    /// Pre-drag undo snapshot per tab while a `DragAssemblyInstances { commit: false }` drag is
    /// in progress (see `assembly.rs`).
    pub drag_undo_bases: HashMap<StudioTabId, StudioUndoSnap>,
    /// [catalog] Linked / configured instance evaluations keyed by everything they depend on
    /// (see [`Self::evaluate_source_parts_cached`]): snapshots never re-run a Part Studio.
    pub eval_cache: std::sync::Mutex<HashMap<String, Arc<Vec<PartBody>>>>,
    /// [drawing] Evaluated drawing views by view id, with the key they were evaluated for
    /// (`drawing.rs`): snapshots re-project only views whose source geometry changed.
    drawing_cache: std::sync::Mutex<HashMap<u64, (u64, Arc<drawing::EvaluatedView>)>>,
    /// [simulation] Studies running on worker threads, by Simulation tab id.
    sim_jobs: HashMap<StudioTabId, simulation::SimJob>,
    /// [simulation] `simulation_result_stamp` (geometry + body materials) of each tab's last
    /// `Done` results (staleness check).
    sim_result_stamps: HashMap<StudioTabId, u64>,
    /// [simulation] `simulation_contact_stamp` of each tab's last contact detection (Run needs
    /// it to match). Runtime only: after reopening, contacts are detected again.
    sim_contact_stamps: HashMap<StudioTabId, u64>,
    /// [simulation] Meshes made by `MeshSimulation`, by Simulation tab id.
    sim_meshes: HashMap<StudioTabId, simulation::SimMeshCache>,
    /// [simulation] Density field of each tab's last topology optimisation,
    /// dropped when a plain run replaces its results. Runtime only.
    sim_densities: HashMap<StudioTabId, simulation::SimDensityField>,
    /// [simulation] Live worker threads (cancelled ones count until they stop).
    sim_workers: Arc<std::sync::atomic::AtomicUsize>,
    /// [simulation] Called by a study's worker thread after each progress / result message;
    /// the node posts an event that calls [`Self::poll_simulations`] and broadcasts. `None`
    /// (tests, standalone): poll yourself.
    pub sim_notify: Option<simulation::SimulationNotify>,
}

impl Default for ServerEngine {
    fn default() -> Self {
        Self::new(Box::new(OcctKernel::default()))
    }
}

/// Kernels by tab, see [`ServerEngine::take_kernels`].
pub type Kernels = HashMap<StudioTabId, Box<OcctKernel>>;

impl ServerEngine {
    pub fn new(kernel: Box<OcctKernel>) -> Self {
        let tab1 = StudioTab::new_part_studio(1, "Part Studio 1".into(), kernel);
        let tab2 = StudioTab::new_assembly(2, "Assembly 1".into());
        let timestamp = current_timestamp_str();
        let initial_entry = HistoryEntry {
            id: 1,
            branch_name: "main".to_string(),
            label: "Initial Document".to_string(),
            author_email: "engineer@inventia.cad".to_string(),
            timestamp_str: timestamp,
            version_tag: None,
            active_tab_id: 1,
        };
        let initial_branch = BranchInfo {
            name: "main".to_string(),
            parent_branch: None,
            parent_entry_id: None,
            head_entry_id: 1,
        };
        let mut engine = Self {
            epoch: 1,
            tabs: vec![tab1, tab2],
            active_tab_default: 1,
            ids: IdAllocator::new_random(),
            active_branch: "main".to_string(),
            branches: vec![initial_branch],
            history_log: vec![initial_entry],
            active_history_id: None,
            unsynced_changes_count: 0,
            custom_scripts: Vec::new(),
            active_user_email: "engineer@inventia.cad".to_string(),
            next_history_id: 2,
            history_states: HashMap::new(),
            vault_backed: false,
            pending_mutations: Vec::new(),
            pending_replies: Vec::new(),
            document: None,
            read_only: false,
            sync_state: None,
            resolver: None,
            xref_pending: AtomicBool::new(false),
            drag_undo_bases: HashMap::new(),
            eval_cache: std::sync::Mutex::new(HashMap::new()),
            drawing_cache: std::sync::Mutex::new(HashMap::new()),
            sim_jobs: HashMap::new(),
            sim_result_stamps: HashMap::new(),
            sim_contact_stamps: HashMap::new(),
            sim_meshes: HashMap::new(),
            sim_densities: HashMap::new(),
            sim_workers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            sim_notify: None,
        };
        let state = engine.save_state();
        engine.history_states.insert(1, state);
        engine
    }

    /// Engine for a vault document session (no in-memory history; state loaded from `state`).
    pub fn from_document_state(state: &DocumentState, resolver: Option<Arc<xref::Resolver>>) -> Self {
        let mut engine = Self::new(Box::new(OcctKernel::default()));
        engine.history_states.clear();
        engine.history_log.clear();
        engine.branches.clear();
        engine.vault_backed = true;
        engine.resolver = resolver;
        engine.load_document_state(state);
        engine
    }

    /// The kernels with everything they computed, by tab. The engine has no tabs afterwards.
    pub fn take_kernels(&mut self) -> Kernels {
        self.tabs.drain(..).map(|t| (t.id, t.kernel)).collect()
    }

    /// Like [`Self::from_document_state`], reusing what `kernels` (of the same document, opened
    /// earlier) computed: only what changed since is computed again.
    pub fn from_document_state_with(state: &DocumentState, resolver: Option<Arc<xref::Resolver>>, mut kernels: Kernels) -> Self {
        let mut engine = Self::from_document_state(&DocumentState { tabs: Vec::new(), ..state.clone() }, resolver);
        engine.tabs = state
            .tabs
            .iter()
            .filter_map(|t| {
                let mut tab = StudioTab::new_of_kind(t.id, t.name.clone(), t.kind);
                tab.kernel = kernels.remove(&t.id)?;
                Some(tab)
            })
            .collect();
        engine.load_document_state(state);
        engine
    }

    /// Initial state of a brand-new document (Part Studio 1 + Assembly 1).
    pub fn initial_document_state() -> DocumentState {
        let mk = |id: StudioTabId, name: &str, kind: StudioTabKind| SavedStudioTab {
            id,
            name: name.to_string(),
            kind,
            drawing: None,
            simulation: None,
            features: Vec::new(),
            part_visibility: Vec::new(),
            part_colors: Vec::new(),
            part_materials: Vec::new(),
            assembly_instances: Vec::new(),
            variables: Vec::new(),
            assembly_mates: Vec::new(),
            folders: Vec::new(),
            mate_references: Vec::new(),
            part_transparencies: Vec::new(),
            part_names: Vec::new(),
            datum_display: Vec::new(),
            hidden_connectors: Vec::new(),
            part_ids: Vec::new(),
        };
        DocumentState {
            tabs: vec![mk(1, "Part Studio 1", StudioTabKind::PartStudio), mk(2, "Assembly 1", StudioTabKind::Assembly)],
            active_tab_id: 1,
            custom_scripts: Vec::new(),
        }
    }

    pub fn to_document_state(&self) -> DocumentState {
        let saved = self.save_state();
        let mut st = DocumentState {
            tabs: saved.tabs,
            active_tab_id: saved.active_tab_id,
            custom_scripts: self.custom_scripts.clone(),
        };
        st.canonicalize();
        st
    }

    pub fn load_document_state(&mut self, state: &DocumentState) {
        self.epoch += 1;
        self.load_state(&SavedProjectState { tabs: state.tabs.clone(), active_tab_id: state.active_tab_id });
        // The document's scripts, exactly (no built-ins; de-duplicated by uuid, last wins).
        self.custom_scripts = dedupe_custom_scripts(&state.custom_scripts);
        if self.tabs.is_empty() {
            let fresh = Self::initial_document_state();
            self.load_state(&SavedProjectState { tabs: fresh.tabs, active_tab_id: 1 });
        }
        if !self.tabs.iter().any(|t| t.id == self.active_tab_default) {
            self.active_tab_default = self.tabs[0].id;
        }
    }

    /// Feed every persisted id into the allocator (protects against a salt collision).
    fn observe_ids(&mut self) {
        let mut seen = Vec::new();
        for t in &self.tabs {
            seen.push(t.id);
            seen.extend(t.features.iter().map(|f| f.id()));
            seen.extend(t.assembly_instances.iter().map(|i| i.instance_id));
            seen.extend(t.assembly_mates.iter().map(|m| m.id));
            seen.extend(t.mate_references.iter().map(|m| m.id));
            seen.extend(t.folders.iter().map(|f| f.id));
            seen.extend(t.drawing.iter().flat_map(|d| d.views.iter().map(|v| v.id)));
            seen.extend(t.simulation.iter().flat_map(|s| s.item_ids()));
        }
        for id in seen {
            self.ids.observe(id);
        }
    }

    pub fn save_state(&self) -> SavedProjectState {
        let tabs = self
            .tabs
            .iter()
            .map(|tab| SavedStudioTab {
                id: tab.id,
                name: tab.name.clone(),
                kind: tab.kind(),
                drawing: tab.drawing.clone(),
                simulation: tab.simulation.clone(),
                features: tab.features.clone(),
                part_visibility: tab.part_visibility.iter().map(|(&k, &v)| (k, v)).collect(),
                part_colors: tab.part_colors.iter().map(|(&k, &v)| (k, v)).collect(),
                part_materials: tab.part_materials.iter().map(|(&k, v)| (k, v.clone())).collect(),
                assembly_instances: tab.assembly_instances.clone(),
                variables: tab.variables.clone(),
                assembly_mates: tab.assembly_mates.clone(),
                folders: tab.folders.clone(),
                mate_references: tab.mate_references.clone(),
                part_transparencies: tab.part_transparencies.iter().map(|(&k, &v)| (k, v)).collect(),
                part_names: tab.part_names.iter().map(|(&k, v)| (k, v.clone())).collect(),
                datum_display: tab.datum_display.clone(),
                hidden_connectors: tab.hidden_connectors.clone(),
                part_ids: tab.kernel.part_ids.entries(),
            })
            .collect();

        SavedProjectState {
            tabs,
            active_tab_id: self.active_tab_default,
        }
    }

    pub fn load_state(&mut self, state: &SavedProjectState) {
        self.active_tab_default = state.active_tab_id;
        // A reload (sync pull, merge, restore) invalidates every in-progress drag base: the
        // poses it would restore belong to the replaced state.
        self.drag_undo_bases.clear();

        // Simulation results are runtime state: keep them across a reload of the same study
        // (sync pull, merge, restore), stale when the study changed.
        let mut runs: HashMap<StudioTabId, (Option<inventia_protocol::SimulationDef>, inventia_protocol::SimulationRun)> = self
            .tabs
            .iter_mut()
            .filter(|t| t.simulation.is_some())
            .map(|t| (t.id, (t.simulation.take(), std::mem::take(&mut t.simulation_run))))
            .collect();
        // The kernels remember their last results: a reload recomputes only what changed.
        let mut kernels: HashMap<StudioTabId, Box<OcctKernel>> = self.tabs.drain(..).map(|t| (t.id, t.kernel)).collect();
        for st in &state.tabs {
            let mut tab = StudioTab::new_of_kind(st.id, st.name.clone(), st.kind);
            if let Some(k) = kernels.remove(&st.id) {
                tab.kernel = k;
            }
            tab.kernel.part_ids = inventia_kernel::PartIds::from_entries(&st.part_ids);
            if st.kind == StudioTabKind::Drawing {
                tab.drawing = Some(st.drawing.clone().unwrap_or_default());
            }
            if st.kind == StudioTabKind::Simulation {
                tab.simulation = Some(st.simulation.clone().unwrap_or_default());
                if let Some((old_def, mut run)) = runs.remove(&st.id) {
                    if old_def != tab.simulation {
                        run.mark_stale();
                    }
                    tab.simulation_run = run;
                }
            }
            tab.features = st.features.clone();
            tab.part_visibility = st.part_visibility.iter().copied().collect();
            tab.part_colors = st.part_colors.iter().copied().collect();
            tab.part_materials = st.part_materials.iter().cloned().collect();
            tab.assembly_instances = st.assembly_instances.clone();
            tab.variables = st.variables.clone();
            tab.assembly_mates = st.assembly_mates.clone();
            tab.folders = st.folders.clone();
            tab.mate_references = st.mate_references.clone();
            tab.part_transparencies = st.part_transparencies.iter().copied().collect();
            tab.part_names = st.part_names.iter().cloned().collect();
            tab.datum_display = st.datum_display.clone();
            tab.hidden_connectors = st.hidden_connectors.clone();

            if !tab.is_assembly {
                tab.rebuild();
            }
            self.tabs.push(tab);
        }
        // Second pass: tabs with Derived features need the engine-level rebuild (other tabs and
        // external documents must be available first).
        let derived_tabs: Vec<StudioTabId> = self
            .tabs
            .iter()
            .filter(|t| !t.is_assembly && t.features.iter().any(|f| matches!(f, FeatureNode::Derived(_))))
            .map(|t| t.id)
            .collect();
        for id in derived_tabs {
            self.rebuild_tab(id);
        }
        // Re-resolve anchored mate references from the loaded geometry (legacy mates are upgraded
        // to anchors: their frames are consistent with the geometry they were saved with).
        for i in 0..self.tabs.len() {
            self.refresh_and_solve_assembly(i, true);
        }
        self.observe_ids();
    }

    pub fn record_mutation(&mut self, label: String) {
        let clean_label = label
            .split(" (done by ")
            .next()
            .unwrap_or(&label)
            .split(" (by ")
            .next()
            .unwrap_or(&label)
            .trim()
            .to_string();
        if self.vault_backed {
            // The owning document session commits the state to the vault (the vault is the
            // history and the autosave).
            self.pending_mutations.push(clean_label);
            return;
        }
        let entry_id = self.next_history_id;
        self.next_history_id += 1;
        let timestamp_str = current_timestamp_str();
        let entry = HistoryEntry {
            id: entry_id,
            branch_name: self.active_branch.clone(),
            label: clean_label,
            author_email: self.active_user_email.clone(),
            timestamp_str,
            version_tag: None,
            active_tab_id: self.active_tab_default,
        };
        self.history_log.push(entry);
        self.unsynced_changes_count += 1;
        self.active_history_id = None;
        let saved = self.save_state();
        self.history_states.insert(entry_id, saved);

        if let Some(br) = self.branches.iter_mut().find(|b| b.name == self.active_branch) {
            br.head_entry_id = entry_id;
        }
    }

    pub fn tab_index(&self, tab_id: StudioTabId) -> usize {
        self.tabs.iter().position(|t| t.id == tab_id).unwrap_or(0)
    }

    pub fn alloc_id(&mut self) -> FeatureId {
        self.ids.next_id()
    }

    pub fn solve_tab_assembly_mates(&mut self, fixed_instance_id: Option<u64>) {
        let idx = self.tab_index(self.active_tab_default);
        solve_tab_assembly_mates(&mut self.tabs[idx], fixed_instance_id);
    }

    /// Parts of a source tab, for Derived features and assembly instances. Never fails; errors
    /// are logged (use [`Self::evaluate_source_parts_checked`] to get them).
    pub fn evaluate_source_parts(
        &self,
        external_doc_path: Option<&str>,
        source_tab_id: StudioTabId,
        config_overrides: &[(String, f64)],
    ) -> Vec<PartBody> {
        match self.evaluate_source_parts_checked(external_doc_path, source_tab_id, config_overrides) {
            Ok(p) => p,
            Err(e) => {
                warn!("Reference resolution failed: {e}");
                Vec::new()
            }
        }
    }

    /// Resolver entry point:
    /// - `None` = same document (current tab parts, or re-evaluated with config overrides),
    /// - `inventia://doc/commit[?branch=b]` = vault document reference (see `xref.rs`),
    /// - anything else = legacy `.inventia`/`.inv` file path.
    pub fn evaluate_source_parts_checked(
        &self,
        external_doc_path: Option<&str>,
        source_tab_id: StudioTabId,
        config_overrides: &[(String, f64)],
    ) -> Result<Vec<PartBody>, String> {
        match external_doc_path {
            None => {
                let Some(tab) = self.tabs.iter().find(|t| t.id == source_tab_id) else {
                    return Ok(Vec::new());
                };
                if config_overrides.is_empty() {
                    return Ok(tab.parts.clone());
                }
                let resolver = self.resolver.clone();
                xref::evaluate_part_studio(&tab.features, &tab.kernel.part_ids.entries(), &tab.variables, config_overrides, |d| {
                    match (&d.external_doc_path, &resolver) {
                        (None, _) => Ok(self
                            .tabs
                            .iter()
                            .find(|t| t.id == d.source_tab_id && t.id != source_tab_id)
                            .map(|t| t.parts.clone())
                            .unwrap_or_default()),
                        (Some(p), Some(r)) => r.resolve_path(p, d.source_tab_id, &d.config_overrides, &self.xref_pending),
                        (Some(_), None) => Err("Document references need a node vault".into()),
                    }
                })
            }
            Some(path) => {
                if !inventia_protocol::cloud::ExternalDocRef::is_doc_uri(path) {
                    return Err(format!("Unsupported reference \"{path}\" (only inventia:// document references)"));
                }
                match &self.resolver {
                    Some(r) => r.resolve_path(path, source_tab_id, config_overrides, &self.xref_pending),
                    None => Err("Document references need a node vault (not available in standalone mode)".into()),
                }
            }
        }
    }

    pub fn build_part_catalog(&self) -> Vec<CatalogPartEntry> {
        let active_tab = self.tabs.iter().find(|t| t.id == self.active_tab_default).unwrap_or(&self.tabs[0]);
        self.build_part_catalog_for_tab(active_tab)
    }

    /// [`Self::evaluate_source_parts`] memoized in [`Self::eval_cache`]. The key covers every
    /// input: same-document evaluations depend on the geometry revisions of all Part Studios
    /// (sources and nested Derived features), legacy files on their modification time; vault
    /// documents are memoized by the resolver (keyed by the resolved commit). Errors are not
    /// cached.
    pub fn evaluate_source_parts_cached(
        &self,
        external_doc_path: Option<&str>,
        source_tab_id: StudioTabId,
        config_overrides: &[(String, f64)],
    ) -> Arc<Vec<PartBody>> {
        let mut ov: Vec<String> = config_overrides.iter().map(|(k, v)| format!("{k}={:016x}", v.to_bits())).collect();
        ov.sort();
        let key = match external_doc_path {
            None => {
                if config_overrides.is_empty() {
                    // Plain local parts: no evaluation at all.
                    return Arc::new(self.tabs.iter().find(|t| t.id == source_tab_id).map(|t| t.parts.clone()).unwrap_or_default());
                }
                let revs: Vec<String> =
                    self.tabs.iter().filter(|t| !t.is_assembly).map(|t| format!("{}:{}:{}", t.id, t.geometry_rev, t.features.len())).collect();
                Some(format!("local|{source_tab_id}|{}|{}", ov.join("&"), revs.join(",")))
            }
            Some(_) => None,
        };
        if let Some(k) = &key
            && let Some(hit) = self.eval_cache.lock().unwrap_or_else(|p| p.into_inner()).get(k)
        {
            return Arc::clone(hit);
        }
        match self.evaluate_source_parts_checked(external_doc_path, source_tab_id, config_overrides) {
            Ok(parts) => {
                let parts = Arc::new(parts);
                if let Some(k) = key {
                    let mut c = self.eval_cache.lock().unwrap_or_else(|p| p.into_inner());
                    if c.len() >= EVAL_CACHE_MAX {
                        c.clear();
                    }
                    c.insert(k, Arc::clone(&parts));
                }
                parts
            }
            Err(e) => {
                warn!("Reference resolution failed: {e}");
                Arc::new(Vec::new())
            }
        }
    }

    pub fn build_part_catalog_for_tab(&self, current_tab: &StudioTab) -> Vec<CatalogPartEntry> {
        // O(1) membership: (source tab, part) pairs referenced by plain local instances.
        let referenced: std::collections::HashSet<(StudioTabId, PartId)> = if current_tab.is_assembly {
            current_tab
                .assembly_instances
                .iter()
                .filter(|inst| inst.external_doc_path.is_none() && inst.config_overrides.is_empty())
                .map(|inst| (inst.source_tab_id, inst.source_part_id))
                .collect()
        } else {
            Default::default()
        };
        let mut catalog = Vec::new();
        for tab in &self.tabs {
            if !tab.is_assembly {
                for part in &tab.parts {
                    // Arc-shared mesh (O(1)); unreferenced parts carry no geometry.
                    let mesh = if referenced.contains(&(tab.id, part.part_id)) {
                        part.mesh.clone()
                    } else {
                        Default::default()
                    };

                    catalog.push(CatalogPartEntry {
                        tab_id: tab.id,
                        tab_name: tab.name.clone(),
                        part: PartBody {
                            part_id: part.part_id,
                            name: part.name.clone(),
                            color_rgba: part.color_rgba,
                            visible: part.visible,
                            mesh,
                            material: part.material.clone(),
                            mass_props: part.mass_props,
                            transparent: part.transparent,
                            mate_references: part.mate_references.clone(),
                        },
                        instance_id: None,
                    });
                }
            }
        }
        // Per-instance entries (linked documents / configuration overrides) go FIRST so that
        // lookups by (tab_id, part_id) prefer them over a same-numbered local tab; clients should
        // match `instance_id` first (several instances of one source may carry different
        // configurations).
        let mut per_instance = Vec::new();
        for tab in &self.tabs {
            if tab.is_assembly {
                for inst in &tab.assembly_instances {
                    if inst.external_doc_path.is_some() || !inst.config_overrides.is_empty() {
                        let parts = self.evaluate_source_parts_cached(
                            inst.external_doc_path.as_deref(),
                            inst.source_tab_id,
                            &inst.config_overrides,
                        );
                        if let Some(mut p) = parts.iter().find(|p| p.part_id == inst.source_part_id).cloned() {
                            if !current_tab.is_assembly {
                                p.mesh = Default::default();
                            }
                            let label = if inst.external_doc_path.is_some() { "Linked" } else { "Configured" };
                            per_instance.push(CatalogPartEntry {
                                tab_id: inst.source_tab_id,
                                tab_name: format!("{label} ({})", inst.name),
                                part: p,
                                instance_id: Some(inst.instance_id),
                            });
                        }
                    }
                }
            }
        }
        per_instance.extend(catalog);
        per_instance
    }

    /// Current meshes with the given content hashes (Part Studio parts and memoized linked /
    /// configured evaluations). Unknown hashes are skipped.
    pub fn find_meshes(&self, hashes: &[MeshHash]) -> Vec<SharedMesh> {
        let mut wanted: std::collections::HashSet<MeshHash> = hashes.iter().copied().filter(|h| *h != 0).collect();
        let mut out = Vec::new();
        let take = |m: &SharedMesh, wanted: &mut std::collections::HashSet<MeshHash>, out: &mut Vec<SharedMesh>| {
            if !wanted.is_empty() && !m.is_empty() && !m.is_stub() && wanted.remove(&m.content_hash()) {
                out.push(m.clone());
            }
        };
        for t in &self.tabs {
            for p in &t.parts {
                take(&p.mesh, &mut wanted, &mut out);
            }
        }
        let cached: Vec<Arc<Vec<PartBody>>> = self.eval_cache.lock().unwrap_or_else(|p| p.into_inner()).values().cloned().collect();
        for parts in &cached {
            for p in parts.iter() {
                take(&p.mesh, &mut wanted, &mut out);
            }
        }
        // Linked documents (memoized by the resolver): look through the assembly catalogs.
        for t in self.tabs.iter().filter(|t| t.is_assembly) {
            if wanted.is_empty() {
                break;
            }
            for e in self.build_part_catalog_for_tab(t) {
                take(&e.part.mesh, &mut wanted, &mut out);
            }
        }
        out
    }

    /// Copy version-control / document fields into a snapshot (used for snapshots built
    /// before the owning session committed).
    pub fn fill_vc_fields(&self, snap: &mut DocumentSnapshot) {
        snap.active_branch = self.active_branch.clone();
        snap.branches = self.branches.clone();
        snap.history_log = self.history_log.clone();
        snap.active_history_id = self.active_history_id;
        snap.unsynced_changes_count = self.unsynced_changes_count;
        snap.active_user_email = self.active_user_email.clone();
        snap.document = self.document.clone();
        snap.read_only = self.read_only;
        snap.sync_state = self.sync_state.clone();
    }

    pub fn snapshot_for_tab(&self, tab_id: StudioTabId, connected_clients: u32) -> DocumentSnapshot {
        let idx = self.tab_index(tab_id);
        let tab = &self.tabs[idx];
        let tabs_summary = self
            .tabs
            .iter()
            .map(|t| StudioTabSummary {
                id: t.id,
                name: t.name.clone(),
                kind: t.kind(),
            })
            .collect();
        // A Simulation tab shows its study's model: the source Part Studio's parts, or the
        // source Assembly's instances (+ their catalog meshes). `is_assembly` stays false.
        use inventia_protocol::SimulationSource;
        let (sim_parts, sim_assembly) = match tab.simulation.as_ref().and_then(|d| d.source) {
            Some(SimulationSource::PartStudio { tab_id }) => (self.tabs.iter().find(|t| t.id == tab_id && t.is_part_studio()), None),
            Some(SimulationSource::Assembly { tab_id }) => (None, self.tabs.iter().find(|t| t.id == tab_id && t.is_assembly)),
            None => (None, None),
        };
        let geometry_tab = sim_parts.unwrap_or(tab);
        let mut part_catalog = self.build_part_catalog_for_tab(sim_assembly.unwrap_or(tab));
        if tab.is_assembly {
            // Connector visibility in an assembly is the assembly's own display state.
            for e in &mut part_catalog {
                for mc in &mut e.part.mate_references {
                    mc.visible = tab.hidden_connectors.binary_search(&mc.id).is_err();
                }
            }
        }

        let studio_variables_catalog: Vec<(StudioTabId, Vec<inventia_math::StudioVariable>)> = self
            .tabs
            .iter()
            .filter(|t| t.is_part_studio())
            .map(|t| (t.id, t.variables.clone()))
            .collect();

        let mut snap = DocumentSnapshot {
            document: None,
            read_only: false,
            sync_state: None,
            epoch: self.epoch,
            kernel_version: tab.kernel.version(),
            rebuild_ms: tab.rebuild_ms,
            metrics: tab.metrics.clone(),
            features: if tab.is_assembly { Vec::new() } else { tab.features.clone() },
            parts: if tab.is_assembly { Vec::new() } else { geometry_tab.parts.clone() },
            // Bounds-only scene (fit-all / view cube); geometry travels per part. Assemblies:
            // the world bounds of their visible instances.
            scene: BRepSceneMesh {
                bounds: match (tab.is_assembly, sim_assembly) {
                    (true, _) => self.assembly_world_bounds(tab),
                    (false, Some(src)) => self.assembly_world_bounds(src),
                    (false, None) => geometry_tab.scene.bounds,
                },
                ..Default::default()
            },
            preview_mesh: tab.preview_mesh.clone(),
            preview_is_cut: tab.preview_is_cut,
            last_error: tab.last_error.clone(),
            active_tab_id: tab.id,
            tabs: tabs_summary,
            is_assembly: tab.is_assembly,
            assembly_instances: match sim_assembly {
                Some(src) => src.assembly_instances.clone(),
                None if tab.is_assembly => tab.assembly_instances.clone(),
                None => Vec::new(),
            },
            part_catalog,
            rollback_before: tab.rollback_before,
            can_undo: !tab.undo_stack.is_empty(),
            undo_depth: tab.undo_stack.len() as u32,
            can_redo: !tab.redo_stack.is_empty(),
            connected_clients,
            variables: tab.variables.clone(),
            assembly_mates: if tab.is_assembly { tab.assembly_mates.clone() } else { Vec::new() },
            folders: tab.folders.clone(),
            mate_references: tab.mate_references.clone(),
            studio_variables_catalog,
            active_branch: String::new(),
            branches: Vec::new(),
            history_log: Vec::new(),
            active_history_id: None,
            unsynced_changes_count: 0,
            custom_scripts: self.custom_scripts.clone(),
            untrusted_scripts: untrusted_scripts(&tab.features),
            active_user_email: String::new(),
            datum_display: tab.datum_display.clone(),
            assembly_sketches: if tab.is_assembly { self.assembly_sketch_views(tab) } else { Vec::new() },
            hidden_connector_ids: if tab.is_assembly { tab.hidden_connectors.clone() } else { Vec::new() },
            drawing: tab.drawing.clone(),
            drawing_views: self.drawing_views(tab).iter().map(|v| v.geometry.clone()).collect(),
            drawing_annotations: tab.drawing.as_ref().map(|d| self.drawing_annotations(d)).unwrap_or_default(),
            simulation: tab.simulation.clone(),
            simulation_run: tab.simulation.as_ref().map(|def| {
                let mut run = tab.simulation_run.clone();
                (run.mesh_up_to_date, run.contacts_up_to_date) = self.simulation_readiness(tab.id, def);
                run
            }),
        };
        self.fill_vc_fields(&mut snap);
        snap
    }

    /// Source sketch `sketch_id` of Part Studio tab `tab_id` (None for assemblies / missing ids).
    pub fn part_studio_sketch(&self, tab_id: StudioTabId, sketch_id: FeatureId) -> Option<&SketchData> {
        self.tabs.iter().find(|t| t.id == tab_id && !t.is_assembly)?.features.iter().find_map(|f| match f {
            FeatureNode::Sketch(s) if s.id == sketch_id => Some(s),
            _ => None,
        })
    }

    /// Every sketch placement of assembly `tab` resolved into assembly space (placements whose
    /// source sketch no longer exists are skipped).
    fn assembly_sketch_views(&self, tab: &StudioTab) -> Vec<SketchData> {
        tab.features
            .iter()
            .filter_map(|f| match f {
                FeatureNode::AssemblySketch(a) => {
                    self.part_studio_sketch(a.source_tab_id, a.source_sketch_id).map(|s| a.place(s))
                }
                _ => None,
            })
            .collect()
    }

    /// Which features tab `idx` accepts: Assembly tabs take only `AssemblySketch` placements of
    /// an existing Part Studio sketch (never planes or solid features); Part Studios never take
    /// placements.
    fn check_feature_for_tab(&self, idx: usize, feature: &FeatureNode) -> Result<(), String> {
        let tab = &self.tabs[idx];
        match (tab.is_assembly, feature) {
            (true, FeatureNode::AssemblySketch(a)) => {
                if self.part_studio_sketch(a.source_tab_id, a.source_sketch_id).is_some() {
                    return Ok(());
                }
                let source = self
                    .tabs
                    .iter()
                    .find(|t| t.id == a.source_tab_id && !t.is_assembly)
                    .and_then(|t| t.features.iter().find(|f| f.id() == a.source_sketch_id));
                Err(match source {
                    Some(FeatureNode::Plane(_)) => {
                        format!("Planes cannot be imported into an assembly (feature #{} is a plane)", a.source_sketch_id)
                    }
                    Some(other) => format!("Only sketches can be imported into an assembly (\"{}\" is not a sketch)", other.name()),
                    None => format!("Sketch #{} not found in Part Studio #{}", a.source_sketch_id, a.source_tab_id),
                })
            }
            (true, other) => Err(format!("Assembly tabs only accept imported sketches, not \"{}\"", other.name())),
            (false, FeatureNode::AssemblySketch(_)) => Err("Sketch placements belong in assembly tabs".to_string()),
            (false, _) => Ok(()),
        }
    }

    pub fn snapshot(&self) -> DocumentSnapshot {
        self.snapshot_for_tab(self.active_tab_default, 1)
    }

    pub fn snapshot_response(&self) -> ServerResponse {
        ServerResponse::Snapshot(Box::new(self.snapshot()))
    }

    /// Rebuild every Part Studio (and re-solve assemblies), e.g. after referenced documents
    /// became available.
    pub fn rebuild_all(&mut self) {
        self.epoch += 1;
        let ids: Vec<StudioTabId> = self.tabs.iter().filter(|t| !t.is_assembly).map(|t| t.id).collect();
        for id in ids {
            self.rebuild_tab(id);
        }
        for i in 0..self.tabs.len() {
            self.refresh_and_solve_assembly(i, false);
        }
    }

    /// Rebuild only what directly references vault document `doc_id` (Derived features of Part
    /// Studios, then every assembly - instances may reference it or a rebuilt tab). Cheaper
    /// than [`Self::rebuild_all`] when a followed branch of one document moved.
    pub fn rebuild_tabs_referencing(&mut self, doc_id: &str) {
        use inventia_protocol::cloud::ExternalDocRef;
        let refs_doc = |p: &Option<String>| p.as_deref().and_then(ExternalDocRef::parse).is_some_and(|r| r.doc_id == doc_id);
        self.epoch += 1;
        let ids: Vec<StudioTabId> = self
            .tabs
            .iter()
            .filter(|t| !t.is_assembly && t.features.iter().any(|f| matches!(f, FeatureNode::Derived(d) if refs_doc(&d.external_doc_path))))
            .map(|t| t.id)
            .collect();
        for id in ids {
            self.rebuild_tab(id);
        }
        for i in 0..self.tabs.len() {
            if self.tabs[i].is_assembly {
                self.refresh_and_solve_assembly(i, false);
            }
        }
    }

    /// After a STEP import: gives the parts the import created (ids not in `known_parts`, in
    /// id order) the names, colours and materials stored in the file, so a file written by
    /// STEP export round-trips. The file's products are matched to the new parts by position
    /// and only when their counts agree (otherwise the file does not map one product to one
    /// solid and nothing is applied). A material that is a library entry with the same
    /// density becomes that library material; any other keeps its name and density with the
    /// default constants. Applied as user overrides, like the part panel's edits.
    fn apply_step_part_metadata(&mut self, tab_id: StudioTabId, path: &str, known_parts: &std::collections::HashSet<PartId>) {
        let Ok(metas) = inventia_kernel::occt_ffi::read_step_part_metadata(Path::new(path)) else { return };
        let idx = self.tab_index(tab_id);
        let tab = &mut self.tabs[idx];
        let mut new_ids: Vec<PartId> = tab.parts.iter().map(|p| p.part_id).filter(|id| !known_parts.contains(id)).collect();
        new_ids.sort_unstable();
        if new_ids.len() != metas.len() {
            return;
        }
        for (part_id, meta) in new_ids.into_iter().zip(metas) {
            let name = meta.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string);
            let material = meta.material.map(|(mat_name, density)| {
                match PartMaterial::library_material(&mat_name) {
                    Some(lib) if (lib.density_g_cm3 - density).abs() < 1e-6 => lib,
                    _ => PartMaterial { name: mat_name, density_g_cm3: density, ..PartMaterial::aluminum_6061() },
                }
            });
            let material = material.filter(|m| m.problem().is_none());
            if let Some(n) = &name {
                tab.part_names.insert(part_id, n.clone());
            }
            if let Some(c) = meta.color_rgba {
                tab.part_colors.insert(part_id, c);
                tab.part_transparencies.insert(part_id, c[3] < 1.0);
            }
            if let Some(m) = &material {
                tab.part_materials.insert(part_id, m.clone());
            }
            if let Some(part) = tab.parts.iter_mut().find(|p| p.part_id == part_id) {
                if let Some(n) = name {
                    part.name = n;
                }
                if let Some(c) = meta.color_rgba {
                    part.color_rgba = c;
                    part.transparent = c[3] < 1.0;
                }
                if let Some(m) = material {
                    part.material = Some(m);
                }
            }
        }
    }

    pub fn rebuild_tab(&mut self, tab_id: StudioTabId) {
        let idx = self.tab_index(tab_id);
        let old_parts = self.tabs[idx].parts.clone();
        self.tabs[idx].rebuild();

        if !self.tabs[idx].is_assembly {
            let features = self.tabs[idx].features.clone();
            let rollback_pos = self.tabs[idx]
                .rollback_before
                .and_then(|rb| features.iter().position(|f| f.id() == rb));
            let mut derived_errors = Vec::new();

            for (pos, feat) in features.into_iter().enumerate() {
                if let FeatureNode::Derived(d) = feat {
                    if let Some(rp) = rollback_pos
                        && pos >= rp
                    {
                        continue;
                    }
                    let src_parts = match self.evaluate_source_parts_checked(
                        d.external_doc_path.as_deref(),
                        d.source_tab_id,
                        &d.config_overrides,
                    ) {
                        Ok(p) => p,
                        Err(e) => {
                            derived_errors.push(format!("{}: {e}", d.name));
                            Vec::new()
                        }
                    };
                    for p in src_parts {
                        if !d.selected_part_ids.is_empty() && !d.selected_part_ids.contains(&p.part_id) {
                            continue;
                        }
                        // Feature ids are u64 (salted) - hash instead of `5000 + id * 100`.
                        let new_part_id = inventia_vault::ids::derived_part_id(d.id, p.part_id);
                        let mut derived_part = p;
                        derived_part.part_id = new_part_id;
                        for mc in &mut derived_part.mate_references {
                            mc.part_id = new_part_id;
                        }
                        let tab = &mut self.tabs[idx];
                        if let Some(&vis) = tab.part_visibility.get(&new_part_id) {
                            derived_part.visible = vis;
                        }
                        if let Some(&col) = tab.part_colors.get(&new_part_id) {
                            derived_part.color_rgba = col;
                        }
                        if let Some(m) = tab.part_materials.get(&new_part_id) {
                            derived_part.material = Some(m.clone());
                        }
                        if let Some(&tr) = tab.part_transparencies.get(&new_part_id) {
                            derived_part.transparent = tr;
                        }
                        if let Some(nm) = tab.part_names.get(&new_part_id) {
                            derived_part.name = nm.clone();
                        }
                        tab.parts.retain(|q| q.part_id != new_part_id);
                        tab.parts.push(derived_part);
                    }
                }
            }
            if !derived_errors.is_empty() {
                let derived = format!("Derived: {}", derived_errors.join("; "));
                let tab = &mut self.tabs[idx];
                tab.last_error = Some(match tab.last_error.take() {
                    Some(e) => format!("{e}; {derived}"),
                    None => derived,
                });
            }

            let part_pairs: HashMap<PartId, (PartBody, PartBody)> = self.tabs[idx]
                .parts
                .iter()
                .filter_map(|new_p| {
                    old_parts
                        .iter()
                        .find(|old_p| old_p.part_id == new_p.part_id)
                        .map(|old_p| (new_p.part_id, (old_p.clone(), new_p.clone())))
                })
                .collect();

            self.update_mates_after_part_rebuild(idx, &part_pairs);
        } else {
            // Assembly tab (undo / redo / explicit rebuild): re-resolve anchors against the
            // current source geometry and re-solve.
            self.refresh_and_solve_assembly(idx, false);
        }
        self.refresh_drawing_anchors(tab_id, &old_parts);
        self.refresh_simulation_staleness();
    }

    pub fn rebuild(&mut self) {
        self.epoch += 1;
        self.rebuild_tab(self.active_tab_default);
    }

    /// `SetPartVisibility` / `SetPartColor` / `SetPartTransparency` on every part in `part_ids`
    /// of tab `tab_id`: ONE undo step and one recorded mutation however many parts, answered
    /// with one `PartAppearanceUpdated` listing them all.
    fn handle_part_appearance(
        &mut self,
        tab_id: StudioTabId,
        part_ids: &[PartId],
        change: PartAppearanceChange,
    ) -> (ServerResponse, bool) {
        let mut ids: Vec<PartId> = Vec::with_capacity(part_ids.len());
        for &id in part_ids {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return (ServerResponse::Error { message: "no parts given".into() }, false);
        }
        self.epoch += 1;
        let idx = self.tab_index(tab_id);
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        let tab_name = tab.name.clone();
        let mut out = Vec::with_capacity(ids.len());
        for &part_id in &ids {
            match change {
                PartAppearanceChange::Visible(v) => {
                    tab.part_visibility.insert(part_id, v);
                }
                PartAppearanceChange::Color(c) => {
                    tab.part_colors.insert(part_id, c);
                }
                PartAppearanceChange::Transparent(t) => {
                    tab.part_transparencies.insert(part_id, t);
                }
            }
            let mut state = PartAppearance {
                part_id,
                visible: tab.part_visibility.get(&part_id).copied().unwrap_or(true),
                color_rgba: tab.part_colors.get(&part_id).copied().unwrap_or([0.8, 0.8, 0.8, 1.0]),
                transparent: tab.part_transparencies.get(&part_id).copied().unwrap_or(false),
                name: tab.part_names.get(&part_id).cloned().unwrap_or_else(|| format!("Part {part_id}")),
            };
            if let Some(part) = tab.parts.iter_mut().find(|p| p.part_id == part_id) {
                match change {
                    PartAppearanceChange::Visible(v) => part.visible = v,
                    PartAppearanceChange::Color(c) => part.color_rgba = c,
                    PartAppearanceChange::Transparent(t) => part.transparent = t,
                }
                state = PartAppearance {
                    part_id,
                    visible: part.visible,
                    color_rgba: part.color_rgba,
                    transparent: part.transparent,
                    name: part.name.clone(),
                };
            }
            out.push(state);
        }
        let what = match out.as_slice() {
            [one] => one.name.clone(),
            many => format!("{} parts", many.len()),
        };
        let action = match change {
            PartAppearanceChange::Visible(_) => "Set Visibility",
            PartAppearanceChange::Color(_) => "Set Color",
            PartAppearanceChange::Transparent(_) => "Set Transparency",
        };
        self.record_mutation(format!("{tab_name} : {action} for {what}"));
        (ServerResponse::PartAppearanceUpdated { epoch: self.epoch, parts: out }, true)
    }

    pub fn handle_request(&mut self, req: ClientRequest) -> ServerResponse {
        let mut tab_id = self.active_tab_default;
        let (resp, _) = self.handle_client_request(0, &mut tab_id, req, 1);
        self.active_tab_default = tab_id;
        match resp {
            ServerResponse::Error { message } => {
                let idx = self.tab_index(self.active_tab_default);
                self.tabs[idx].last_error = Some(message);
                ServerResponse::Snapshot(Box::new(self.snapshot()))
            }
            other => other,
        }
    }

    pub fn handle_client_request(
        &mut self,
        client_id: u64,
        active_tab_id: &mut StudioTabId,
        req: ClientRequest,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        // Decoded bytes are untrusted: NaN / infinity or a zero extrude depth never reach a
        // handler.
        if let Err(message) = req.validate() {
            return (ServerResponse::Error { message }, false);
        }
        let mut out = self.dispatch_client_request(client_id, active_tab_id, req, connected_clients);
        // Instance drags, undo / redo and other edits outside `rebuild_tab` can outdate results
        // and meshes: the answer shows the refreshed state.
        if self.refresh_simulation_staleness()
            && let ServerResponse::Snapshot(s) = &out.0
        {
            out.0 = ServerResponse::Snapshot(Box::new(self.snapshot_for_tab(s.active_tab_id, connected_clients)));
        }
        out
    }

    fn dispatch_client_request(
        &mut self,
        _client_id: u64,
        active_tab_id: &mut StudioTabId,
        req: ClientRequest,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        match req {
            ClientRequest::Ping => {
                let idx = self.tab_index(*active_tab_id);
                (ServerResponse::Pong { kernel_version: self.tabs[idx].kernel.version(), protocol_version: inventia_protocol::WIRE_PROTOCOL_VERSION }, false)
            }
            ClientRequest::GetSnapshot => {
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), false)
            }
            ClientRequest::RequestMeshes { hashes } => (ServerResponse::Meshes { meshes: self.find_meshes(&hashes) }, false),
            ClientRequest::ReplicateInstance { source_instance_id, seed_mate_id, target_faces, target_edges } => self
                .handle_replicate_instance(*active_tab_id, source_instance_id, seed_mate_id, target_faces, target_edges, connected_clients),
            ClientRequest::DeleteItems { instance_ids, mate_ids, feature_ids, folder_ids, connector_ids } => {
                let items = DeleteItemsSet { instance_ids, mate_ids, feature_ids, folder_ids, connector_ids };
                self.handle_delete_items(*active_tab_id, items, connected_clients)
            }
            ClientRequest::RenameVariable { old_name, new_name } => {
                self.handle_rename_variable(*active_tab_id, &old_name, &new_name, connected_clients)
            }
            ClientRequest::SetDatumDisplay { tab_id, datums, name, visible, bounds_mm } => {
                self.handle_set_datum_display(tab_id, &datums, name.as_deref(), visible, bounds_mm, connected_clients)
            }
            ClientRequest::SetDrawingSheet { sheet } => self.handle_set_drawing_sheet(*active_tab_id, sheet, connected_clients),
            ClientRequest::UpsertDrawingView { view } => self.handle_upsert_drawing_view(*active_tab_id, view, connected_clients),
            ClientRequest::UpsertDrawingAnnotation { annotation } => {
                self.handle_upsert_drawing_annotation(*active_tab_id, annotation, connected_clients)
            }
            ClientRequest::DeleteDrawingAnnotation { annotation_id } => {
                self.handle_delete_drawing_annotation(*active_tab_id, annotation_id, connected_clients)
            }
            ClientRequest::DeleteDrawingView { view_id } => {
                self.handle_delete_drawing_view(*active_tab_id, view_id, connected_clients)
            }
            ClientRequest::ExportDrawing { path, format } => self.handle_export_drawing(*active_tab_id, path, format),
            ClientRequest::SetSimulationSource { source } => self.handle_set_simulation_source(*active_tab_id, source, connected_clients),
            ClientRequest::UpsertSimulationBody { body } => self.handle_upsert_simulation_body(*active_tab_id, body, connected_clients),
            ClientRequest::DeleteSimulationBody { body } => self.handle_delete_simulation_body(*active_tab_id, body, connected_clients),
            ClientRequest::SetSimulationMesh { mesh } => self.handle_set_simulation_mesh(*active_tab_id, mesh, connected_clients),
            ClientRequest::SetSimulationContactDetection { detection } => {
                self.handle_set_simulation_contact_detection(*active_tab_id, detection, connected_clients)
            }
            ClientRequest::UpsertSimulationFixture { fixture } => {
                self.handle_upsert_simulation_item(*active_tab_id, simulation::SimItem::Fixture(fixture), connected_clients)
            }
            ClientRequest::UpsertSimulationLoad { load } => {
                self.handle_upsert_simulation_item(*active_tab_id, simulation::SimItem::Load(load), connected_clients)
            }
            ClientRequest::UpsertSimulationContact { contact } => {
                self.handle_upsert_simulation_item(*active_tab_id, simulation::SimItem::Contact(contact), connected_clients)
            }
            ClientRequest::DeleteSimulationItem { id } => self.handle_delete_simulation_item(*active_tab_id, id, connected_clients),
            ClientRequest::RunSimulation => self.handle_run_simulation(*active_tab_id, connected_clients),
            ClientRequest::CancelSimulation { tab_id } => self.handle_cancel_simulation(tab_id, connected_clients),
            ClientRequest::MeshSimulation { tab_id } => self.handle_mesh_simulation(tab_id, connected_clients),
            ClientRequest::DetectSimulationContacts { tab_id } => self.handle_detect_simulation_contacts(tab_id, connected_clients),
            ClientRequest::SetPlaneDisplayBounds { feature_id, bounds_mm } => {
                self.handle_set_plane_display_bounds(*active_tab_id, feature_id, bounds_mm, connected_clients)
            }

            ClientRequest::SelectTab { tab_id } => {
                if self.tabs.iter().any(|t| t.id == tab_id) {
                    *active_tab_id = tab_id;
                    self.active_tab_default = tab_id;
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), false)
                } else {
                    (ServerResponse::Error { message: format!("Tab #{tab_id} not found") }, false)
                }
            }
            ClientRequest::CreateTab { name, kind } => {
                self.epoch += 1;
                let tab_id = self.ids.next_id();
                self.tabs.push(StudioTab::new_of_kind(tab_id, name.clone(), kind));
                *active_tab_id = tab_id;
                self.active_tab_default = tab_id;
                self.record_mutation(format!("{name} : Create Tab"));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::RenameTab { tab_id, name } => {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    self.epoch += 1;
                    let old_name = tab.name.clone();
                    tab.name = name.clone();
                    self.record_mutation(format!("{old_name} : Rename \"{old_name}\" -> \"{name}\""));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("Tab #{tab_id} not found") }, false)
                }
            }
            ClientRequest::DeleteTab { tab_id } => {
                let part_studios_count = self.tabs.iter().filter(|t| t.is_part_studio()).count();
                let is_part_studio = self.tabs.iter().find(|t| t.id == tab_id).is_some_and(|t| t.is_part_studio());
                if is_part_studio && part_studios_count <= 1 {
                    (ServerResponse::Error { message: "Cannot delete the only Part Studio tab".into() }, false)
                } else if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
                    self.epoch += 1;
                    let del_name = self.tabs[idx].name.clone();
                    self.tabs.remove(idx);
                    if *active_tab_id == tab_id {
                        *active_tab_id = self.tabs[0].id;
                        self.active_tab_default = self.tabs[0].id;
                    }
                    self.record_mutation(format!("Document : Delete Tab \"{del_name}\""));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("Tab #{tab_id} not found") }, false)
                }
            }
            ClientRequest::UpsertAssemblyInstance { instance } => {
                self.handle_upsert_assembly_instance(*active_tab_id, vec![instance], None, true, connected_clients)
            }
            ClientRequest::UpsertAssemblyInstances { instances, fixed_instance_id } => {
                self.handle_upsert_assembly_instance(*active_tab_id, instances, fixed_instance_id, false, connected_clients)
            }
            ClientRequest::DeleteAssemblyInstance { instance_id } => {
                self.handle_delete_assembly_instance(*active_tab_id, instance_id, connected_clients)
            }
            ClientRequest::DragAssemblyInstances { instances, dragged_ids, commit } => {
                self.handle_drag_assembly_instances(*active_tab_id, instances, dragged_ids, commit, connected_clients)
            }
            ClientRequest::JoinUndoSteps { depth } => {
                let idx = self.tab_index(*active_tab_id);
                self.tabs[idx].undo_stack.truncate(depth as usize + 1);
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::InspectBodies { ids, clearance_mm } => (self.inspect_bodies(*active_tab_id, &ids, clearance_mm), false),
            ClientRequest::Undo => {
                let idx = self.tab_index(*active_tab_id);
                if self.tabs[idx].undo() {
                    self.epoch += 1;
                    if self.vault_backed {
                        let tab_name = self.tabs[idx].name.clone();
                        self.rebuild_tab(*active_tab_id);
                        self.record_mutation(format!("{tab_name} : Undo: 1 step"));
                        let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                        return (ServerResponse::Snapshot(Box::new(snap)), true);
                    }
                    self.unsynced_changes_count = self.unsynced_changes_count.saturating_sub(1);
                    if self.history_log.len() > 1 {
                        let remove_idx = self
                            .history_log
                            .iter()
                            .rposition(|e| {
                                e.branch_name == self.active_branch
                                    && e.author_email == self.active_user_email
                            })
                            .or_else(|| {
                                if self.history_log.len() > 1 {
                                    Some(self.history_log.len() - 1)
                                } else {
                                    None
                                }
                            });
                        if let Some(pos) = remove_idx
                            && pos > 0
                        {
                            let popped = self.history_log.remove(pos);
                            self.history_states.remove(&popped.id);
                        }
                        if let Some(br) = self.branches.iter_mut().find(|b| b.name == self.active_branch)
                            && let Some(last_on_branch) = self
                                .history_log
                                .iter()
                                .rfind(|e| e.branch_name == self.active_branch)
                        {
                            br.head_entry_id = last_on_branch.id;
                        }
                    }
                    self.rebuild_tab(*active_tab_id);
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), false)
                }
            }
            ClientRequest::Redo => {
                let idx = self.tab_index(*active_tab_id);
                if self.tabs[idx].redo() {
                    self.epoch += 1;
                    let tab_name = self.tabs[idx].name.clone();
                    self.rebuild_tab(*active_tab_id);
                    self.record_mutation(format!("{tab_name} : Redo: 1 step"));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), false)
                }
            }
            ClientRequest::ReorderFeature { feature_id, new_index } => {
                let idx = self.tab_index(*active_tab_id);
                let pos_opt = self.tabs[idx].features.iter().position(|f| f.id() == feature_id);
                if let Some(pos) = pos_opt {
                    self.epoch += 1;
                    let tab = &mut self.tabs[idx];
                    tab.push_undo();
                    let tab_name = tab.name.clone();
                    let feat = tab.features.remove(pos);
                    let ins = new_index.min(tab.features.len());
                    tab.features.insert(ins, feat);
                    tab.preview_feature = None;
                    self.rebuild_tab(*active_tab_id);
                    self.record_mutation(format!("{tab_name} : Reorder Feature #{feature_id}"));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("Feature #{feature_id} not found") }, false)
                }
            }
            ClientRequest::SetRollback { before_feature_id } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.rollback_before = before_feature_id;
                // Moving the rollback bar ends any feature edit: its preview goes with it (the
                // rebuild below then clears `preview_mesh`).
                tab.preview_feature = None;
                let tab_name = tab.name.clone();
                self.rebuild_tab(*active_tab_id);
                let desc = if let Some(bid) = before_feature_id {
                    format!("{tab_name} : Rollback before #{bid}")
                } else {
                    format!("{tab_name} : Rollback to end")
                };
                self.record_mutation(desc);
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::SetPartColor { part_ids, color_rgba } => {
                self.handle_part_appearance(*active_tab_id, &part_ids, PartAppearanceChange::Color(color_rgba))
            }
            ClientRequest::SetPartVisibility { part_ids, visible } => {
                self.handle_part_appearance(*active_tab_id, &part_ids, PartAppearanceChange::Visible(visible))
            }
            ClientRequest::SetPartTransparency { part_ids, transparent } => {
                self.handle_part_appearance(*active_tab_id, &part_ids, PartAppearanceChange::Transparent(transparent))
            }
            ClientRequest::RenamePart { part_id, name } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let sanitized_name = if !tab.is_assembly {
                    strip_instance_suffix(&name)
                } else {
                    name
                };
                tab.part_names.insert(part_id, sanitized_name.clone());
                let mut color_rgba = [0.8, 0.8, 0.8, 1.0];
                let mut visible = true;
                let mut transparent = false;
                if let Some(part) = tab.parts.iter_mut().find(|p| p.part_id == part_id) {
                    part.name = sanitized_name.clone();
                    visible = part.visible;
                    color_rgba = part.color_rgba;
                    transparent = part.transparent;
                }
                self.record_mutation(format!("{tab_name} : Rename \"{sanitized_name}\""));
                let part = PartAppearance { part_id, visible, color_rgba, transparent, name: sanitized_name };
                (ServerResponse::PartAppearanceUpdated { epoch: self.epoch, parts: vec![part] }, true)
            }
            ClientRequest::RenameFeature { feature_id, name } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                if let Some(f) = tab.features.iter_mut().find(|f| f.id() == feature_id) {
                    *f.name_mut() = name.clone();
                }
                self.record_mutation(format!("{tab_name} : Rename \"{name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::IsolatePart { part_id } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                tab.isolated_part_id = part_id;
                for p in &mut tab.parts {
                    if let Some(pid) = part_id {
                        p.visible = p.part_id == pid;
                    } else {
                        p.visible = true;
                    }
                    tab.part_visibility.insert(p.part_id, p.visible);
                }
                self.record_mutation(format!("{tab_name} : Isolate Part"));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::SetPartMaterial { part_ids, material } => {
                if let Some(problem) = material.as_ref().and_then(PartMaterial::problem) {
                    return (ServerResponse::Error { message: problem }, false);
                }
                if part_ids.is_empty() {
                    return (ServerResponse::Error { message: "Set material: no parts given".into() }, false);
                }
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                for &part_id in &part_ids {
                    match &material {
                        Some(m) => tab.part_materials.insert(part_id, m.clone()),
                        None => tab.part_materials.remove(&part_id),
                    };
                    if let Some(part) = tab.parts.iter_mut().find(|p| p.part_id == part_id) {
                        part.material = material.clone();
                    }
                }
                let what = match part_ids.as_slice() {
                    [one] => format!("Part #{one}"),
                    many => format!("{} parts", many.len()),
                };
                self.record_mutation(format!("{tab_name} : Set Material {} for {what}", material.as_ref().map_or("None", |m| m.name.as_str())));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::ImportStep { path } => {
                let id = self.alloc_id();
                let file_name = Path::new(&path)
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "Model".to_string());
                let name = format!("Import {file_name}");
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                tab.features.push(FeatureNode::ImportStep(inventia_protocol::ImportStepData {
                    id,
                    name,
                    path,
                }));
                tab.preview_feature = None;
                let known_parts: std::collections::HashSet<PartId> = tab.parts.iter().map(|p| p.part_id).collect();
                let step_path = match tab.features.last() {
                    Some(FeatureNode::ImportStep(imp)) => imp.path.clone(),
                    _ => String::new(),
                };
                self.rebuild_tab(*active_tab_id);
                self.apply_step_part_metadata(*active_tab_id, &step_path, &known_parts);
                self.record_mutation(format!("{tab_name} : Import STEP \"{file_name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::AddExtrude { sketch_id, selected_regions, selected_faces, depth_mm, symmetric, mode, target_parts, merge_all, offset_mm, depth_expr, offset_expr } => {
                let id = self.alloc_id();
                let name = FeatureNode::new_name(&self.tabs[self.tab_index(*active_tab_id)].features, "Extrude");
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let mut used_sketches = vec![sketch_id];
                used_sketches.extend(selected_regions.iter().map(|r| r.sketch_id));
                for sk_id in used_sketches {
                    if let Some(FeatureNode::Sketch(sk)) = tab.features.iter_mut().find(|f| f.id() == sk_id)
                        && !sk.auto_hidden_once
                    {
                        sk.visible = false;
                        sk.auto_hidden_once = true;
                    }
                }
                tab.features.push(FeatureNode::Extrude(ExtrudeData {
                    id, name: name.clone(), sketch_id, selected_regions, selected_faces, depth_mm, symmetric, mode, target_parts, merge_all, offset_mm,
                    depth_expr: xref::normalize_expr(depth_expr), offset_expr: xref::normalize_expr(offset_expr),
                }));
                tab.preview_feature = None;
                self.rebuild_tab(*active_tab_id);
                self.record_mutation(format!("{tab_name} : Create Extrude \"{name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::UpdateExtrude { feature_id, selected_regions, selected_faces, depth_mm, symmetric, mode, target_parts, merge_all, offset_mm, depth_expr, offset_expr } => {
                let idx = self.tab_index(*active_tab_id);
                let pos_opt = self.tabs[idx].features.iter().position(|f| f.id() == feature_id && matches!(f, FeatureNode::Extrude(_)));
                if let Some(pos) = pos_opt {
                    self.epoch += 1;
                    let tab = &mut self.tabs[idx];
                    tab.push_undo();
                    let tab_name = tab.name.clone();
                    let ext_name;
                    if let FeatureNode::Extrude(ext) = &mut tab.features[pos] {
                        ext.selected_regions = selected_regions;
                        ext.selected_faces = selected_faces;
                        ext.depth_mm = depth_mm;
                        ext.symmetric = symmetric;
                        ext.mode = mode;
                        ext.target_parts = target_parts;
                        ext.merge_all = merge_all;
                        ext.offset_mm = offset_mm;
                        ext.depth_expr = xref::normalize_expr(depth_expr);
                        ext.offset_expr = xref::normalize_expr(offset_expr);
                        ext_name = ext.name.clone();
                    } else {
                        ext_name = String::new();
                    }
                    tab.preview_feature = None;
                    self.rebuild_tab(*active_tab_id);
                    self.record_mutation(format!("{tab_name} : Modify Extrude: \"{ext_name}\""));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("Extrude feature #{feature_id} not found") }, false)
                }
            }
            ClientRequest::AddRevolve { sketch_id, selected_regions, axis, angle_deg, symmetric, mode, target_parts, merge_all } => {
                let id = self.alloc_id();
                let name = FeatureNode::new_name(&self.tabs[self.tab_index(*active_tab_id)].features, "Revolve");
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let mut used_sketches = vec![sketch_id];
                used_sketches.extend(selected_regions.iter().map(|r| r.sketch_id));
                for sk_id in used_sketches {
                    if let Some(FeatureNode::Sketch(sk)) = tab.features.iter_mut().find(|f| f.id() == sk_id)
                        && !sk.auto_hidden_once
                    {
                        sk.visible = false;
                        sk.auto_hidden_once = true;
                    }
                }
                tab.features.push(FeatureNode::Revolve(RevolveData {
                    id, name: name.clone(), sketch_id, selected_regions, axis, angle_deg, symmetric, mode, target_parts, merge_all,
                }));
                tab.preview_feature = None;
                self.rebuild_tab(*active_tab_id);
                self.record_mutation(format!("{tab_name} : Create Revolve \"{name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::UpdateRevolve { feature_id, selected_regions, axis, angle_deg, symmetric, mode, target_parts, merge_all } => {
                let idx = self.tab_index(*active_tab_id);
                let pos_opt = self.tabs[idx].features.iter().position(|f| f.id() == feature_id && matches!(f, FeatureNode::Revolve(_)));
                if let Some(pos) = pos_opt {
                    self.epoch += 1;
                    let tab = &mut self.tabs[idx];
                    tab.push_undo();
                    let tab_name = tab.name.clone();
                    let rev_name;
                    if let FeatureNode::Revolve(rev) = &mut tab.features[pos] {
                        rev.selected_regions = selected_regions;
                        rev.axis = axis;
                        rev.angle_deg = angle_deg;
                        rev.symmetric = symmetric;
                        rev.mode = mode;
                        rev.target_parts = target_parts;
                        rev.merge_all = merge_all;
                        rev_name = rev.name.clone();
                    } else {
                        rev_name = String::new();
                    }
                    tab.preview_feature = None;
                    self.rebuild_tab(*active_tab_id);
                    self.record_mutation(format!("{tab_name} : Modify Revolve: \"{rev_name}\""));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("Revolve feature #{feature_id} not found") }, false)
                }
            }
            ClientRequest::UpsertPlane { mut plane } => {
                if self.tabs[self.tab_index(*active_tab_id)].is_assembly {
                    return (ServerResponse::Error { message: "Planes cannot be created or imported in an assembly".into() }, false);
                }
                let alloc_id = if plane.id == 0 {
                    Some(self.alloc_id())
                } else {
                    self.ids.observe(plane.id);
                    None
                };
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                plane.recompute_frame();
                if let Some(id) = alloc_id {
                    plane.id = id;
                }
                let pl_name = plane.name.clone();
                if let Some(e) = tab.features.iter_mut().find(|f| matches!(f, FeatureNode::Plane(p) if p.id == plane.id)) {
                    *e = FeatureNode::Plane(plane);
                } else {
                    tab.features.push(FeatureNode::Plane(plane));
                }
                tab.preview_feature = None;
                self.rebuild_tab(*active_tab_id);
                self.record_mutation(format!("{tab_name} : Create Plane \"{pl_name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::UpsertSketch { mut sketch } => {
                if self.tabs[self.tab_index(*active_tab_id)].is_assembly {
                    return (
                        ServerResponse::Error { message: "Sketches are drawn in Part Studios; import them into an assembly as a placement".into() },
                        false,
                    );
                }
                let alloc_id = if sketch.id == 0 {
                    Some(self.alloc_id())
                } else {
                    self.ids.observe(sketch.id);
                    None
                };
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let is_new = alloc_id.is_some() || !tab.features.iter().any(|f| matches!(f, FeatureNode::Sketch(s) if s.id == sketch.id));
                refresh_sketch_loops(&mut sketch);
                if let Some(id) = alloc_id {
                    sketch.id = id;
                }
                // Malformed / self-referencing reference bindings are dropped; references to
                // downstream geometry are flagged dangling by the kernel during rebuild_tab.
                sketch.sanitize_references();
                let sk_name = sketch.name.clone();
                if let Some(e) = tab.features.iter_mut().find(|f| matches!(f, FeatureNode::Sketch(s) if s.id == sketch.id)) {
                    *e = FeatureNode::Sketch(sketch);
                } else {
                    tab.features.push(FeatureNode::Sketch(sketch));
                }
                tab.preview_feature = None;
                self.rebuild_tab(*active_tab_id);
                if is_new {
                    self.record_mutation(format!("{tab_name} : Create Sketch \"{sk_name}\""));
                } else {
                    self.record_mutation(format!("{tab_name} : Modify Sketch: \"{sk_name}\""));
                }
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::UpsertFeature { mut feature } => {
                if let Err(message) = self.check_feature_for_tab(self.tab_index(*active_tab_id), &feature) {
                    return (ServerResponse::Error { message }, false);
                }
                let alloc_id = if feature.id() == 0 {
                    Some(self.alloc_id())
                } else {
                    self.ids.observe(feature.id());
                    None
                };
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                if let Some(id) = alloc_id {
                    feature.set_id(id);
                }
                let is_new = !tab.features.iter().any(|f| f.id() == feature.id());
                let feat_name = feature.name().to_string();
                if let Some(pos) = tab.features.iter().position(|f| f.id() == feature.id()) {
                    tab.features[pos] = feature;
                } else {
                    tab.features.push(feature);
                }
                tab.preview_feature = None;
                self.rebuild_tab(*active_tab_id);
                let action = if is_new { "Create" } else { "Modify" };
                self.record_mutation(format!("{tab_name} : {action} \"{feat_name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::SetPreviewFeature { feature } => {
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                let t0 = Instant::now();
                tab.preview_feature = feature.clone();
                let (mesh, is_cut) = tab.kernel.update_preview(feature.as_ref());
                tab.preview_mesh = mesh.clone();
                tab.preview_is_cut = is_cut;
                let eval_ms = t0.elapsed().as_secs_f64() * 1000.0;
                (
                    ServerResponse::PreviewUpdated {
                        epoch: self.epoch,
                        preview_mesh: mesh,
                        preview_is_cut: is_cut,
                        eval_ms,
                    },
                    false,
                )
            }
            ClientRequest::SetFeatureVisibility { feature_ids, visible } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                for f in &mut tab.features {
                    match f {
                        FeatureNode::Plane(p) if feature_ids.contains(&p.id) => p.visible = visible,
                        FeatureNode::Sketch(s) if feature_ids.contains(&s.id) => s.visible = visible,
                        FeatureNode::AssemblySketch(a) if feature_ids.contains(&a.id) => a.visible = visible,
                        _ => {}
                    }
                }
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::DeleteFeature { feature_id } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let deleted = feature_deletion_closure(&tab.features, &[feature_id]);
                tab.features.retain(|f| !deleted.contains(&f.id()));
                tab.preview_feature = None;
                self.rebuild_tab(*active_tab_id);
                self.record_mutation(format!("{tab_name} : Delete Feature #{feature_id}"));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::ClearDocument => {
                self.epoch += 1;
                let tab1 = StudioTab::new_part_studio(1, "Part Studio 1".into(), Box::new(OcctKernel::default()));
                let tab2 = StudioTab::new_assembly(2, "Assembly 1".into());
                self.tabs = vec![tab1, tab2];
                self.active_tab_default = 1;
                *active_tab_id = 1;
                if self.vault_backed {
                    self.rebuild_tab(1);
                    self.record_mutation("Document : Clear Document".to_string());
                    let snap = self.snapshot_for_tab(1, connected_clients);
                    return (ServerResponse::Snapshot(Box::new(snap)), true);
                }
                self.active_branch = "main".to_string();
                self.branches = vec![BranchInfo {
                    name: "main".to_string(),
                    parent_branch: None,
                    parent_entry_id: None,
                    head_entry_id: 1,
                }];
                self.history_log.clear();
                let timestamp = current_timestamp_str();
                let initial_entry = HistoryEntry {
                    id: 1,
                    branch_name: "main".to_string(),
                    label: "Initial Document".to_string(),
                    author_email: self.active_user_email.clone(),
                    timestamp_str: timestamp,
                    version_tag: None,
                    active_tab_id: 1,
                };
                self.history_log.push(initial_entry);
                self.history_states.clear();
                self.history_states.insert(1, self.save_state());
                self.next_history_id = 2;
                self.active_history_id = None;
                self.unsynced_changes_count = 0;

                self.rebuild_tab(1);
                let snap = self.snapshot_for_tab(1, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::UpsertVariables { variables } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let mut vars = variables;
                xref::evaluate_variables(&mut vars);
                tab.variables = vars;
                self.rebuild_tab(*active_tab_id);
                self.record_mutation(format!("{tab_name} : Update Variables"));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::UpsertMateReference { mut connector } => {
                // From an Assembly, a connector of a referenced Part Studio is display state of
                // the assembly only (hide / show); the Part Studio keeps its definition.
                if let Some(idx) = self.referenced_connector_assembly_idx(*active_tab_id, connector.id) {
                    return self.set_assembly_connector_visibility(idx, connector.id, connector.visible, connected_clients);
                }
                if connector.id == 0 {
                    connector.id = self.ids.next_id();
                } else {
                    self.ids.observe(connector.id);
                }
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                // Attach the connector to the picked topology so it follows part edits.
                self.infer_connector_anchor(idx, &mut connector);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let mc_name = connector.name.clone();
                if let Some(pos) = tab.mate_references.iter().position(|m| m.id == connector.id) {
                    tab.mate_references[pos] = connector;
                } else {
                    tab.mate_references.push(connector);
                }
                for p in &mut tab.parts {
                    p.mate_references = tab.mate_references.iter().filter(|mc| mc.part_id == p.part_id).cloned().collect();
                }
                self.record_mutation(format!("{tab_name} : Upsert Mate Reference \"{mc_name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::DeleteMateReference { connector_id } => {
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                tab.mate_references.retain(|m| m.id != connector_id);
                for p in &mut tab.parts {
                    p.mate_references = tab.mate_references.iter().filter(|mc| mc.part_id == p.part_id).cloned().collect();
                }
                self.record_mutation(format!("{tab_name} : Delete Mate Reference #{connector_id}"));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::UpsertAssemblyMate { mate } => {
                self.handle_upsert_assembly_mate(*active_tab_id, mate, connected_clients)
            }
            ClientRequest::DeleteAssemblyMate { mate_id } => {
                self.handle_delete_assembly_mate(*active_tab_id, mate_id, connected_clients)
            }
            ClientRequest::UpsertFolder { mut folder } => {
                if folder.id == 0 {
                    folder.id = self.ids.next_id();
                } else {
                    self.ids.observe(folder.id);
                }
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                let folder_name = folder.name.clone();
                if let Some(pos) = tab.folders.iter().position(|f| f.id == folder.id) {
                    tab.folders[pos] = folder;
                } else {
                    tab.folders.push(folder);
                }
                self.record_mutation(format!("{tab_name} : Upsert Folder \"{folder_name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::DeleteFolder { folder_id } => {
                let idx = self.tab_index(*active_tab_id);
                if self.tabs[idx].folders.iter().any(|f| f.id == folder_id && f.kind == assembly::REPLICATE_FOLDER_KIND) {
                    let items = DeleteItemsSet {
                        instance_ids: Vec::new(),
                        mate_ids: Vec::new(),
                        feature_ids: Vec::new(),
                        folder_ids: vec![folder_id],
                        connector_ids: Vec::new(),
                    };
                    return self.handle_delete_items(*active_tab_id, items, connected_clients);
                }
                self.epoch += 1;
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.push_undo();
                let tab_name = tab.name.clone();
                tab.folders.retain(|f| f.id != folder_id);
                self.record_mutation(format!("{tab_name} : Delete Folder #{folder_id}"));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::ExportSelectedStep { path, part_ids } => {
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.sync_kernel_part_overrides();
                match tab.kernel.export_selected_step_file(&path, &part_ids) {
                    Ok(bytes_written) => (
                        ServerResponse::StepExported { path, bytes_written },
                        false,
                    ),
                    Err(e) => (ServerResponse::Error { message: e }, false),
                }
            }
            ClientRequest::ExportFaceDxf { path, face_ids } => {
                let idx = self.tab_index(*active_tab_id);
                let tab = &self.tabs[idx];
                let res = if tab.is_assembly {
                    let mut exported = None;
                    for t in &self.tabs {
                        if !t.is_assembly {
                            let has_face = t.parts.iter().any(|p| p.mesh.faces.iter().any(|f| face_ids.contains(&f.face_id)));
                            if has_face {
                                exported = Some(t.kernel.export_faces_dxf_file(&path, &face_ids));
                                break;
                            }
                        }
                    }
                    exported.unwrap_or_else(|| {
                        for t in &self.tabs {
                            if !t.is_assembly && !t.parts.is_empty()
                                && let Ok(res) = t.kernel.export_faces_dxf_file(&path, &face_ids) {
                                    return Ok(res);
                                }
                        }
                        tab.kernel.export_faces_dxf_file(&path, &face_ids)
                    })
                } else {
                    tab.kernel.export_faces_dxf_file(&path, &face_ids)
                };

                match res {
                    Ok(bytes_written) => (
                        ServerResponse::StepExported { path, bytes_written },
                        false,
                    ),
                    Err(e) => (ServerResponse::Error { message: e }, false),
                }
            }
            ClientRequest::ExportStep { path } => {
                let idx = self.tab_index(*active_tab_id);
                let tab = &mut self.tabs[idx];
                tab.sync_kernel_part_overrides();
                match tab.kernel.export_selected_step_file(&path, &[]) {
                    Ok(bytes_written) => (
                        ServerResponse::StepExported { path, bytes_written },
                        false,
                    ),
                    Err(e) => (ServerResponse::Error { message: e }, false),
                }
            }
            ClientRequest::CreateVersion { .. }
            | ClientRequest::CreateBranch { .. }
            | ClientRequest::SwitchBranch { .. }
            | ClientRequest::CheckoutHistoryEntry { .. }
            | ClientRequest::RestoreHistoryEntry { .. }
            | ClientRequest::MergeBranch { .. }
                if self.vault_backed =>
            {
                (ServerResponse::Error { message: "Version control requests are handled by the document session".into() }, false)
            }
            ClientRequest::Sync(_) => {
                (ServerResponse::Error { message: "Sync requests are only accepted by hubs".into() }, false)
            }
            ClientRequest::GatewayAuth(_) => {
                (ServerResponse::Error { message: "GatewayAuth is only accepted by the web gateway".into() }, false)
            }
            ClientRequest::Cloud(_) => {
                (ServerResponse::Error { message: "Cloud requests are handled by the node".into() }, false)
            }
            ClientRequest::CreateVersion { name } => {
                self.epoch += 1;
                let target_id = self.active_history_id.or_else(|| self.history_log.last().map(|e| e.id));
                if let Some(tid) = target_id
                    && let Some(entry) = self.history_log.iter_mut().find(|e| e.id == tid)
                {
                    entry.version_tag = Some(name.clone());
                }
                self.record_mutation(format!("Version : Create \"{name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::CreateBranch { branch_name, from_entry_id } => {
                self.epoch += 1;
                let parent_id = from_entry_id.or(self.active_history_id).or_else(|| self.history_log.last().map(|e| e.id)).unwrap_or(1);
                let new_entry_id = self.next_history_id;
                self.next_history_id += 1;
                let timestamp_str = current_timestamp_str();
                let entry = HistoryEntry {
                    id: new_entry_id,
                    branch_name: branch_name.clone(),
                    label: format!("Branch : Create \"{branch_name}\" from entry #{parent_id}"),
                    author_email: self.active_user_email.clone(),
                    timestamp_str,
                    version_tag: None,
                    active_tab_id: *active_tab_id,
                };
                self.history_log.push(entry);
                self.history_states.insert(new_entry_id, self.save_state());
                self.branches.push(BranchInfo {
                    name: branch_name.clone(),
                    parent_branch: Some(self.active_branch.clone()),
                    parent_entry_id: Some(parent_id),
                    head_entry_id: new_entry_id,
                });
                self.active_branch = branch_name;
                self.unsynced_changes_count += 1;
                self.active_history_id = None;
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::SwitchBranch { branch_name } => {
                if let Some(br) = self.branches.iter().find(|b| b.name == branch_name).cloned() {
                    self.epoch += 1;
                    self.active_branch = branch_name;
                    if let Some(state) = self.history_states.get(&br.head_entry_id).cloned() {
                        self.load_state(&state);
                        if !self.tabs.iter().any(|t| t.id == *active_tab_id) && !self.tabs.is_empty() {
                            *active_tab_id = self.active_tab_default;
                        }
                    }
                    self.active_history_id = None;
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("Branch \"{branch_name}\" not found") }, false)
                }
            }
            ClientRequest::CheckoutHistoryEntry { entry_id } => {
                if let Some(state) = self.history_states.get(&entry_id).cloned() {
                    self.epoch += 1;
                    self.load_state(&state);
                    self.active_history_id = Some(entry_id);
                    if let Some(entry) = self.history_log.iter().find(|e| e.id == entry_id)
                        && entry.active_tab_id != 0 && self.tabs.iter().any(|t| t.id == entry.active_tab_id)
                    {
                        *active_tab_id = entry.active_tab_id;
                        self.active_tab_default = entry.active_tab_id;
                    }
                    if !self.tabs.iter().any(|t| t.id == *active_tab_id) && !self.tabs.is_empty() {
                        *active_tab_id = self.active_tab_default;
                    }
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("History entry #{entry_id} not found") }, false)
                }
            }
            ClientRequest::RestoreHistoryEntry { entry_id } => {
                if let Some(state) = self.history_states.get(&entry_id).cloned() {
                    self.epoch += 1;
                    self.load_state(&state);
                    if let Some(entry) = self.history_log.iter().find(|e| e.id == entry_id)
                        && entry.active_tab_id != 0 && self.tabs.iter().any(|t| t.id == entry.active_tab_id)
                    {
                        *active_tab_id = entry.active_tab_id;
                        self.active_tab_default = entry.active_tab_id;
                    }
                    if !self.tabs.iter().any(|t| t.id == *active_tab_id) && !self.tabs.is_empty() {
                        *active_tab_id = self.active_tab_default;
                    }
                    let tab_name = self.tabs[self.tab_index(*active_tab_id)].name.clone();
                    self.record_mutation(format!("{tab_name} : Restore to entry #{entry_id}"));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("History entry #{entry_id} not found") }, false)
                }
            }
            ClientRequest::MergeBranch { source_branch, target_branch } => {
                let src_head = self.branches.iter().find(|b| b.name == source_branch).map(|b| b.head_entry_id);
                let tgt_head = self.branches.iter().find(|b| b.name == target_branch).map(|b| b.head_entry_id);
                if let (Some(src_id), Some(_tgt_id)) = (src_head, tgt_head) {
                    self.epoch += 1;
                    self.active_branch = target_branch.clone();
                    if let Some(src_state) = self.history_states.get(&src_id).cloned() {
                        for src_tab in src_state.tabs {
                            if let Some(dst_tab) = self.tabs.iter_mut().find(|t| t.id == src_tab.id) {
                                for feat in src_tab.features {
                                    if !dst_tab.features.iter().any(|f| f.id() == feat.id()) {
                                        dst_tab.features.push(feat);
                                    }
                                }
                                for v in src_tab.variables {
                                    if !dst_tab.variables.iter().any(|v2| v2.name == v.name) {
                                        dst_tab.variables.push(v);
                                    }
                                }
                                if !dst_tab.is_assembly {
                                    dst_tab.rebuild();
                                }
                            } else {
                                let mut new_tab = StudioTab::new_of_kind(src_tab.id, src_tab.name.clone(), src_tab.kind);
                                if src_tab.drawing.is_some() {
                                    new_tab.drawing = src_tab.drawing;
                                }
                                if src_tab.simulation.is_some() {
                                    new_tab.simulation = src_tab.simulation;
                                }
                                new_tab.features = src_tab.features;
                                new_tab.variables = src_tab.variables;
                                if !new_tab.is_assembly {
                                    new_tab.rebuild();
                                }
                                self.tabs.push(new_tab);
                            }
                        }
                    }
                    self.record_mutation(format!("{target_branch} : Merge branch \"{source_branch}\" into \"{target_branch}\""));
                    let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                    (ServerResponse::Snapshot(Box::new(snap)), true)
                } else {
                    (ServerResponse::Error { message: format!("Could not find branches {source_branch} or {target_branch}") }, false)
                }
            }
            ClientRequest::TrustScript { script_py } => {
                inventia_script::runner::trust_script(&script_py);
                self.rebuild_all();
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::RegisterCustomScript { manifest } => {
                inventia_script::runner::trust_script(&manifest.script_py);
                self.epoch += 1;
                let name = manifest.name.clone();
                if let Some(pos) = self.custom_scripts.iter().position(|m| m.uuid == manifest.uuid) {
                    self.custom_scripts[pos] = manifest;
                } else {
                    self.custom_scripts.push(manifest);
                }
                self.record_mutation(format!("Custom Script : Register \"{name}\""));
                let snap = self.snapshot_for_tab(*active_tab_id, connected_clients);
                (ServerResponse::Snapshot(Box::new(snap)), true)
            }
            ClientRequest::RequestPeersList => {
                let tab_name = self.tabs.iter().find(|t| t.id == *active_tab_id).map(|t| t.name.clone()).unwrap_or_default();
                (
                    ServerResponse::PeersListUpdated {
                        peers: vec![ConnectedPeerInfo {
                            client_id: _client_id,
                            email: self.active_user_email.clone(),
                            active_tab_id: *active_tab_id,
                            active_tab_name: tab_name,
                        }],
                        spectator_count_for_you: 0,
                    },
                    false,
                )
            }
            ClientRequest::SpectatePeer { target_client_id: _ } => {
                let tab_name = self.tabs.iter().find(|t| t.id == *active_tab_id).map(|t| t.name.clone()).unwrap_or_default();
                (
                    ServerResponse::PeersListUpdated {
                        peers: vec![ConnectedPeerInfo {
                            client_id: _client_id,
                            email: self.active_user_email.clone(),
                            active_tab_id: *active_tab_id,
                            active_tab_name: tab_name,
                        }],
                        spectator_count_for_you: 0,
                    },
                    false,
                )
            }
            ClientRequest::SendViewportState {
                tab_id,
                eye_mm,
                target_mm,
                up,
                ortho_scale,
                is_ortho,
                cursor_world_mm,
            } => {
                (
                    ServerResponse::SpectateFrame {
                        source_client_id: _client_id,
                        source_email: self.active_user_email.clone(),
                        tab_id,
                        eye_mm,
                        target_mm,
                        up,
                        ortho_scale,
                        is_ortho,
                        cursor_world_mm,
                    },
                    false,
                )
            }
        }
    }

    pub fn load_demo_bracket(&mut self) {
        let active = self.active_tab_default;
        self.load_demo_bracket_in_tab(active);
    }

    /// Test / benchmark fixture: replace the features of `tab_id` with the demo L-bracket.
    pub fn load_demo_bracket_in_tab(&mut self, tab_id: StudioTabId) {
        let features = demo_bracket_features(&mut self.ids);

        let idx = self.tab_index(tab_id);
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        tab.features.clear();
        tab.part_visibility.clear();
        tab.part_colors.clear();
        tab.part_materials.clear();
        tab.part_transparencies.clear();
        tab.part_names.clear();
        tab.variables.clear();
        tab.assembly_mates.clear();
        tab.folders.clear();
        tab.mate_references.clear();
        tab.isolated_part_id = None;
        tab.rollback_before = None;
        tab.preview_feature = None;
        tab.features = features;
        self.rebuild_tab(tab_id);
    }
}

/// The demo L-bracket (2 sketches + 2 extrudes) with fresh ids from `ids` (tests, benchmarks).
pub fn demo_bracket_features(ids: &mut IdAllocator) -> Vec<FeatureNode> {
        let s1_id = ids.next_id();
        let e1_id = ids.next_id();
        let s2_id = ids.next_id();
        let e2_id = ids.next_id();
        let mut s1 = SketchData::new(s1_id, "Sketch 1 (Base L-Plate)".into(), SketchPlaneRef::Datum(DatumPlane::Top));
        s1.points = vec![
            DVec2::new(-40.0, -30.0), DVec2::new(40.0, -30.0), DVec2::new(40.0, -5.0),
            DVec2::new(-5.0, -5.0), DVec2::new(-5.0, 35.0), DVec2::new(-40.0, 35.0),
            DVec2::new(12.0, -23.0), DVec2::new(28.0, -23.0), DVec2::new(28.0, -11.0), DVec2::new(12.0, -11.0),
            DVec2::new(-22.5, 15.0),
        ];
        s1.segments = vec![
            SketchSegment { start_idx: 0, end_idx: 1 }, SketchSegment { start_idx: 1, end_idx: 2 },
            SketchSegment { start_idx: 2, end_idx: 3 }, SketchSegment { start_idx: 3, end_idx: 4 },
            SketchSegment { start_idx: 4, end_idx: 5 }, SketchSegment { start_idx: 5, end_idx: 0 },
            SketchSegment { start_idx: 6, end_idx: 7 }, SketchSegment { start_idx: 7, end_idx: 8 },
            SketchSegment { start_idx: 8, end_idx: 9 }, SketchSegment { start_idx: 9, end_idx: 6 },
        ];
        s1.curves = s1.segments.iter().enumerate().map(|(idx, s)| inventia_math::SketchCurve::Line {
            id: (idx + 1) as u32, start_idx: s.start_idx, end_idx: s.end_idx,
        }).collect();
        s1.curves.push(inventia_math::SketchCurve::Circle {
            id: (s1.segments.len() + 1) as u32, center_idx: 10, radius_mm: 6.0,
        });
        refresh_sketch_loops(&mut s1);

        let top_frame = PlaneFrame3::from_origin_normal(DVec3::new(0.0, 0.0, 12.0), DVec3::Z);
        let mut s2 = SketchData::new(s2_id, "Sketch 2 (Vertical Boss)".into(), SketchPlaneRef::PlanarFace {
            source_face_id: 1, frame: top_frame,
        });
        s2.points = vec![
            DVec2::new(-40.0, -30.0), DVec2::new(-26.0, -30.0),
            DVec2::new(-26.0, 35.0), DVec2::new(-40.0, 35.0),
        ];
        s2.segments = vec![
            SketchSegment { start_idx: 0, end_idx: 1 }, SketchSegment { start_idx: 1, end_idx: 2 },
            SketchSegment { start_idx: 2, end_idx: 3 }, SketchSegment { start_idx: 3, end_idx: 0 },
        ];
        refresh_sketch_loops(&mut s2);

        vec![
        FeatureNode::Sketch(s1),
        FeatureNode::Extrude(ExtrudeData {
            id: e1_id, name: "Extrude 1".into(), sketch_id: s1_id, selected_regions: Vec::new(), selected_faces: Vec::new(),
            depth_mm: 12.0, symmetric: false, mode: ExtrudeMode::New, target_parts: Vec::new(), merge_all: true, offset_mm: 0.0, depth_expr: None, offset_expr: None,
        }),
        FeatureNode::Sketch(s2),
        FeatureNode::Extrude(ExtrudeData {
            id: e2_id, name: "Extrude 2".into(), sketch_id: s2_id, selected_regions: Vec::new(), selected_faces: Vec::new(),
            depth_mm: 28.0, symmetric: false, mode: ExtrudeMode::Add, target_parts: Vec::new(), merge_all: true, offset_mm: 0.0, depth_expr: None, offset_expr: None,
        }),
        ]
}

/// Custom Script features that do not run because their script is not trusted here.
pub(crate) fn untrusted_scripts(features: &[FeatureNode]) -> Vec<FeatureId> {
    use inventia_script::runner;
    // Where Python never runs there is nothing to trust.
    if runner::python_disabled() {
        return Vec::new();
    }
    let blocked = |f: &&FeatureNode| matches!(f, FeatureNode::CustomScript(fs) if !runner::is_trusted(&fs.script_py));
    features.iter().filter(blocked).map(|f| f.id()).collect()
}

/// Custom script manifests de-duplicated by uuid (the last registration wins, first position
/// kept).
pub fn dedupe_custom_scripts(list: &[CustomScriptManifest]) -> Vec<CustomScriptManifest> {
    let mut out: Vec<CustomScriptManifest> = Vec::with_capacity(list.len());
    for m in list {
        match out.iter_mut().find(|x| x.uuid == m.uuid) {
            Some(x) => *x = m.clone(),
            None => out.push(m.clone()),
        }
    }
    out
}

struct ClientHandle {
    id: u64,
    active_tab_id: StudioTabId,
    sender: mpsc::Sender<ServerResponse>,
    pub email: String,
    pub spectating_target: Option<u64>,
}

/// `seeds` plus every feature that (transitively) depends on them (planes / sketches on a
/// deleted plane, extrudes / revolves / sweeps of a deleted sketch, ...). Only ids present
/// in `features` are returned.
pub(crate) fn feature_deletion_closure(features: &[FeatureNode], seeds: &[u64]) -> Vec<u64> {
    let mut deleted: Vec<u64> = seeds.iter().copied().filter(|id| features.iter().any(|f| f.id() == *id)).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for f in features {
            if deleted.contains(&f.id()) { continue; }
            let is_dep = match f {
                FeatureNode::Plane(p) => match &p.base {
                    SketchPlaneRef::CustomPlane { plane_id, .. } => deleted.contains(plane_id),
                    _ => false,
                },
                FeatureNode::Sketch(s) => match &s.plane {
                    SketchPlaneRef::CustomPlane { plane_id, .. } => deleted.contains(plane_id),
                    _ => false,
                },
                FeatureNode::Extrude(e) => {
                    deleted.contains(&e.sketch_id)
                        || e.selected_regions.iter().any(|r| deleted.contains(&r.sketch_id))
                }
                FeatureNode::Revolve(r) => {
                    deleted.contains(&r.sketch_id)
                        || r.selected_regions.iter().any(|r| deleted.contains(&r.sketch_id))
                        || match &r.axis {
                            RevolveAxis::SketchLine { sketch_id, .. } => deleted.contains(sketch_id),
                            _ => false,
                        }
                }
                FeatureNode::Sweep(s) => {
                    deleted.contains(&s.profile_sketch_id)
                        || deleted.contains(&s.path_sketch_id)
                        || s.selected_regions.iter().any(|r| deleted.contains(&r.sketch_id))
                }
                FeatureNode::Fillet(_) | FeatureNode::Chamfer(_) => false,
                FeatureNode::Mirror(m) => match &m.mirror_plane {
                    SketchPlaneRef::CustomPlane { plane_id, .. } => deleted.contains(plane_id),
                    _ => false,
                },
                FeatureNode::Boolean(_) => false,
                FeatureNode::ImportStep(_) => false,
                FeatureNode::Derived(_) => false,
                FeatureNode::CustomScript(fs) => match &fs.plane {
                    SketchPlaneRef::CustomPlane { plane_id, .. } => deleted.contains(plane_id),
                    _ => false,
                },
                // Placements reference sketches of OTHER tabs; they never depend on a feature of
                // their own tab.
                FeatureNode::AssemblySketch(_) => false,
            };
            if is_dep {
                deleted.push(f.id());
                changed = true;
            }
        }
    }
    deleted
}

/// Ids removed together by `ClientRequest::DeleteItems`.
pub(crate) struct DeleteItemsSet {
    pub instance_ids: Vec<u64>,
    pub mate_ids: Vec<u64>,
    pub feature_ids: Vec<u64>,
    pub folder_ids: Vec<u64>,
    pub connector_ids: Vec<u64>,
}

impl ServerEngine {
    /// [client] `ClientRequest::DeleteItems`: the whole selection in ONE undo step and ONE
    /// recorded mutation (mates + orphaned relations, instances with their mates, mate
    /// connectors, features with their dependents, folders).
    pub(crate) fn handle_delete_items(
        &mut self,
        tab_id: StudioTabId,
        items: DeleteItemsSet,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        let idx = self.tab_index(tab_id);
        let tab = &self.tabs[idx];
        // Replicate folders own their instances: deleting the folder deletes them (and so their
        // mates). Plain folders only group, their contents stay.
        let mut items = items;
        for f in tab.folders.iter().filter(|f| f.kind == assembly::REPLICATE_FOLDER_KIND && items.folder_ids.contains(&f.id)) {
            for id in &f.item_ids {
                if !items.instance_ids.contains(id) {
                    items.instance_ids.push(*id);
                }
            }
        }
        let features = feature_deletion_closure(&tab.features, &items.feature_ids);
        let n_inst = tab.assembly_instances.iter().filter(|i| items.instance_ids.contains(&i.instance_id)).count();
        let n_mates = tab.assembly_mates.iter().filter(|m| items.mate_ids.contains(&m.id)).count();
        let n_folders = tab.folders.iter().filter(|f| items.folder_ids.contains(&f.id)).count();
        let n_conn = tab.mate_references.iter().filter(|c| items.connector_ids.contains(&c.id)).count();
        let total = features.len() + n_inst + n_mates + n_folders + n_conn;
        if total == 0 {
            let snap = self.snapshot_for_tab(tab_id, connected_clients);
            return (ServerResponse::Snapshot(Box::new(snap)), false);
        }
        self.epoch += 1;
        self.drag_undo_bases.remove(&tab_id);
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        let tab_name = tab.name.clone();
        let assembly_changed = n_inst + n_mates > 0;
        tab.assembly_mates.retain(|m| !items.mate_ids.contains(&m.id));
        tab.assembly_instances.retain(|i| !items.instance_ids.contains(&i.instance_id));
        tab.assembly_mates.retain(|m| {
            m.is_movement_relation()
                || (!items.instance_ids.contains(&m.instance_a) && !items.instance_ids.contains(&m.instance_b))
        });
        assembly::remove_orphan_relations(&mut tab.assembly_mates);
        if n_conn > 0 {
            tab.mate_references.retain(|m| !items.connector_ids.contains(&m.id));
            for p in &mut tab.parts {
                p.mate_references = tab.mate_references.iter().filter(|mc| mc.part_id == p.part_id).cloned().collect();
            }
        }
        tab.folders.retain(|f| !items.folder_ids.contains(&f.id));
        if !features.is_empty() {
            tab.features.retain(|f| !features.contains(&f.id()));
            tab.preview_feature = None;
        }
        if assembly_changed {
            assembly::solve_tab_mates_dragged(tab, &[]);
        }
        if !features.is_empty() {
            self.rebuild_tab(tab_id);
        }
        self.record_mutation(format!("{tab_name} : Delete {total} item{}", if total == 1 { "" } else { "s" }));
        let snap = self.snapshot_for_tab(tab_id, connected_clients);
        (ServerResponse::Snapshot(Box::new(snap)), true)
    }

    /// [client] `ClientRequest::RenameVariable`: renames the variable and rewrites every
    /// whole `#old` token in the tab's variables and features, in ONE undo step, then rebuilds.
    pub(crate) fn handle_rename_variable(
        &mut self,
        tab_id: StudioTabId,
        old_name: &str,
        new_name: &str,
        connected_clients: u32,
    ) -> (ServerResponse, bool) {
        use inventia_protocol::var_refs::{clean_name, names_equal, rename_variable_everywhere};
        let idx = self.tab_index(tab_id);
        let new_clean = clean_name(new_name);
        let valid = new_clean.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && new_clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return (ServerResponse::Error { message: format!("Invalid variable name \"{new_name}\"") }, false);
        }
        let tab = &self.tabs[idx];
        if !names_equal(old_name, &new_clean) && tab.variables.iter().any(|v| names_equal(&v.name, &new_clean)) {
            return (ServerResponse::Error { message: format!("A variable named #{new_clean} already exists") }, false);
        }
        let Some((mut vars, features)) = rename_variable_everywhere(&tab.variables, &tab.features, old_name, &new_clean) else {
            return (ServerResponse::Error { message: format!("No variable named #{}", clean_name(old_name)) }, false);
        };
        self.epoch += 1;
        let tab = &mut self.tabs[idx];
        tab.push_undo();
        let tab_name = tab.name.clone();
        xref::evaluate_variables(&mut vars);
        tab.variables = vars;
        tab.features = features;
        self.rebuild_tab(tab_id);
        self.record_mutation(format!("{tab_name} : Rename Variable #{} to #{new_clean}", clean_name(old_name)));
        let snap = self.snapshot_for_tab(tab_id, connected_clients);
        (ServerResponse::Snapshot(Box::new(snap)), true)
    }
}

pub struct CollabHub {
    clients: HashMap<u64, ClientHandle>,
    next_client_id: u64,
}

impl Default for CollabHub {
    fn default() -> Self {
        Self::new()
    }
}

impl CollabHub {
    pub fn new() -> Self {
        Self {
            clients: HashMap::new(),
            next_client_id: 1,
        }
    }

    pub fn register(&mut self, active_tab_id: StudioTabId, sender: mpsc::Sender<ServerResponse>) -> u64 {
        let id = self.next_client_id;
        self.register_with_id(id, active_tab_id, sender, "engineer@inventia.cad".to_string());
        id
    }

    /// Register with a node-global client id (connections move between sessions).
    pub fn register_with_id(&mut self, id: u64, active_tab_id: StudioTabId, sender: mpsc::Sender<ServerResponse>, email: String) {
        self.next_client_id = self.next_client_id.max(id + 1);
        self.clients.insert(
            id,
            ClientHandle {
                id,
                active_tab_id,
                sender,
                email,
                spectating_target: None,
            },
        );
    }

    pub fn contains(&self, client_id: u64) -> bool {
        self.clients.contains_key(&client_id)
    }

    pub fn client_ids(&self) -> Vec<u64> {
        self.clients.keys().copied().collect()
    }

    pub fn email_of(&self, client_id: u64) -> Option<String> {
        self.clients.get(&client_id).map(|c| c.email.clone())
    }

    /// Send to every client of this session.
    pub fn send_to_all(&self, resp: &ServerResponse) {
        for c in self.clients.values() {
            let _ = c.sender.send(resp.clone());
        }
    }

    pub fn send_to(&self, client_id: u64, resp: ServerResponse) {
        if let Some(c) = self.clients.get(&client_id) {
            let _ = c.sender.send(resp);
        }
    }

    pub fn unregister(&mut self, client_id: u64) {
        self.clients.remove(&client_id);
        for c in self.clients.values_mut() {
            if c.spectating_target == Some(client_id) {
                c.spectating_target = None;
            }
        }
    }

    pub fn set_active_tab(&mut self, client_id: u64, tab_id: StudioTabId) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.active_tab_id = tab_id;
        }
    }

    pub fn set_email(&mut self, client_id: u64, email: String) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.email = email;
        }
    }

    pub fn set_spectating(&mut self, client_id: u64, target: Option<u64>) {
        if let Some(c) = self.clients.get_mut(&client_id) {
            c.spectating_target = target;
        }
    }

    pub fn build_peers_list(&self, engine: &ServerEngine) -> Vec<ConnectedPeerInfo> {
        let mut list: Vec<ConnectedPeerInfo> = self
            .clients
            .values()
            .map(|c| {
                let active_tab_name = engine
                    .tabs
                    .iter()
                    .find(|t| t.id == c.active_tab_id)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| "Unknown Tab".to_string());
                ConnectedPeerInfo {
                    client_id: c.id,
                    email: c.email.clone(),
                    active_tab_id: c.active_tab_id,
                    active_tab_name,
                }
            })
            .collect();
        list.sort_by_key(|p| p.client_id);
        list
    }

    pub fn broadcast_peers_list(&self, engine: &ServerEngine) {
        let peers = self.build_peers_list(engine);
        for client in self.clients.values() {
            let spectator_count_for_you = self
                .clients
                .values()
                .filter(|other| other.spectating_target == Some(client.id))
                .count() as u32;
            let _ = client.sender.send(ServerResponse::PeersListUpdated {
                peers: peers.clone(),
                spectator_count_for_you,
            });
        }
    }

    pub fn forward_spectate_frame(&self, source_client_id: u64, frame: ServerResponse) {
        for client in self.clients.values() {
            if client.spectating_target == Some(source_client_id) {
                let _ = client.sender.send(frame.clone());
            }
        }
    }

    pub fn client_count(&self) -> u32 {
        self.clients.len() as u32
    }

    pub fn broadcast_snapshot_to_all(&self, engine: &ServerEngine) {
        self.broadcast_snapshots(None, engine);
    }

    pub fn broadcast_snapshot_to_others(&self, exclude_client_id: u64, engine: &ServerEngine) {
        self.broadcast_snapshots(Some(exclude_client_id), engine);
    }

    /// One snapshot build per distinct active tab; clients share it (meshes are `Arc`s, so the
    /// per-client copy is shallow; each connection writer stubs meshes its client holds).
    fn broadcast_snapshots(&self, exclude_client_id: Option<u64>, engine: &ServerEngine) {
        let count = self.client_count();
        let mut built: HashMap<StudioTabId, DocumentSnapshot> = HashMap::new();
        for client in self.clients.values() {
            if Some(client.id) == exclude_client_id {
                continue;
            }
            let snap = built.entry(client.active_tab_id).or_insert_with(|| engine.snapshot_for_tab(client.active_tab_id, count));
            let _ = client.sender.send(ServerResponse::Snapshot(Box::new(snap.clone())));
        }
    }

    pub fn broadcast_response_to_others(&self, exclude_client_id: u64, resp: ServerResponse) {
        for client in self.clients.values() {
            if client.id != exclude_client_id {
                let _ = client.sender.send(resp.clone());
            }
        }
    }
}

/// Run a node (blocking): vault-backed document sessions + sync with configured hubs.
pub fn serve_with_config(config: ServerConfig) -> std::io::Result<()> {
    let handle = start_node(config)?;
    handle.join();
    Ok(())
}

pub fn serve_forever<A: ToSocketAddrs>(addr: A) -> std::io::Result<()> {
    let addrs: Vec<_> = addr.to_socket_addrs()?.collect();
    let first = addrs.first().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "No socket address found"))?;
    let config = ServerConfig {
        bind_addr: first.ip().to_string(),
        port: first.port(),
        ..Default::default()
    };
    serve_with_config(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clear_document_full_reset() {
        let mut engine = ServerEngine::default();
        let mut tab_id = 1;

        engine.handle_client_request(1, &mut tab_id, ClientRequest::CreateTab { name: "Part Studio 2".into(), kind: StudioTabKind::PartStudio }, 1);
        assert_eq!(engine.tabs.len(), 3);
        assert!(engine.history_log.len() >= 2);

        engine.handle_client_request(1, &mut tab_id, ClientRequest::ClearDocument, 1);
        assert_eq!(tab_id, 1);
        assert_eq!(engine.active_tab_default, 1);
        assert_eq!(engine.tabs.len(), 2);
        assert_eq!(engine.tabs[0].name, "Part Studio 1");
        assert_eq!(engine.tabs[1].name, "Assembly 1");
        assert_eq!(engine.history_log.len(), 1);
        assert_eq!(engine.history_log[0].label, "Initial Document");
        assert_eq!(engine.history_log[0].active_tab_id, 1);
        assert_eq!(engine.branches.len(), 1);
        assert_eq!(engine.active_branch, "main");
        assert_eq!(engine.unsynced_changes_count, 0);
    }

    #[test]
    fn test_part_catalog_empty_mesh_for_part_studio() {
        let engine = ServerEngine::default();
        let snap = engine.snapshot_for_tab(1, 1);
        for entry in &snap.part_catalog {
            assert!(entry.part.mesh.positions_mm.is_empty(), "Part Studio catalog mesh should be empty!");
        }
    }

    #[test]
    fn test_checkout_restores_active_tab_id() {
        let mut engine = ServerEngine::default();
        let mut tab_id = 1;

        engine.handle_client_request(1, &mut tab_id, ClientRequest::CreateTab { name: "Studio 2".into(), kind: StudioTabKind::PartStudio }, 1);
        let tab2_id = engine.tabs.iter().find(|t| t.name == "Studio 2").unwrap().id;
        let last_entry_id = engine.history_log.last().unwrap().id;

        tab_id = 1;
        engine.active_tab_default = 1;

        engine.handle_client_request(1, &mut tab_id, ClientRequest::CheckoutHistoryEntry { entry_id: last_entry_id }, 1);
        assert_eq!(tab_id, tab2_id);
    }

    #[test]
    fn test_record_mutation_sanitizes_author_and_timestamp_labels() {
        let mut engine = ServerEngine::default();
        engine.record_mutation("Assembly 1 : Drag Part 2 <1003> (done by engineer@inventia.cad at 2026-11-08 23:49:40) (by engineer@inventia.cad at 2026-11-08 23:49:40)".into());
        let last = engine.history_log.last().unwrap();
        assert_eq!(last.label, "Assembly 1 : Drag Part 2 <1003>");

        engine.record_mutation("Part Studio 1 : Create Sketch \"Sketch 1\" (done by test@cad.com at 2026-01-01 12:00:00)".into());
        let last2 = engine.history_log.last().unwrap();
        assert_eq!(last2.label, "Part Studio 1 : Create Sketch \"Sketch 1\"");

        engine.record_mutation("Part Studio 1 : Create Extrude \"Extrude 1\" (by test@cad.com at 2026-01-01 12:00:00)".into());
        let last3 = engine.history_log.last().unwrap();
        assert_eq!(last3.label, "Part Studio 1 : Create Extrude \"Extrude 1\"");

        engine.record_mutation("Part Studio 1 : Clean Feature".into());
        let last4 = engine.history_log.last().unwrap();
        assert_eq!(last4.label, "Part Studio 1 : Clean Feature");
    }

    #[test]
    fn test_undo_decrements_unsynced_changes_count() {
        let mut engine = ServerEngine::default();
        let mut tab_id = 1;

        engine.load_demo_bracket_in_tab(tab_id);
        engine.unsynced_changes_count = 0;
        let initial_history_len = engine.history_log.len();

        engine.handle_client_request(
            1,
            &mut tab_id,
            ClientRequest::RenamePart {
                part_id: 1,
                name: "Renamed Part".into(),
            },
            1,
        );
        assert_eq!(engine.unsynced_changes_count, 1);
        assert_eq!(engine.history_log.len(), initial_history_len + 1);

        let (resp, should_broadcast) = engine.handle_client_request(1, &mut tab_id, ClientRequest::Undo, 1);
        assert!(should_broadcast);
        if let ServerResponse::Snapshot(snap) = resp {
            assert_eq!(snap.unsynced_changes_count, 0);
        } else {
            panic!("Expected snapshot on undo");
        }

        assert_eq!(engine.unsynced_changes_count, 0);
        assert_eq!(engine.history_log.len(), initial_history_len);
    }

    #[test]
    fn test_part_dimension_change_updates_mate_references_and_assembly_solve() {
        let mut engine = ServerEngine::default();
        let part_tab_id = 1;
        let _assy_tab_id = 2;

        engine.load_demo_bracket_in_tab(part_tab_id);

        let part1 = engine.tabs[0].parts[0].clone();
        let bounds = part1.mesh.bounds.expect("part 1 has bounds");
        let old_z_span = (bounds.max.z - bounds.min.z) as f64;
        assert!(old_z_span > 0.0);

        let mc_origin = [0.0, 0.0, bounds.max.z as f64];
        let mc = MateReferenceDef {
            id: 1,
            name: "Top Mount".to_string(),
            part_id: part1.part_id,
            frame: inventia_math::MateFrame {
                origin_local_mm: mc_origin,
                x_axis_local: [1.0, 0.0, 0.0],
                z_axis_local: [0.0, 0.0, 1.0],
            },
            anchor: None,
            visible: true,
            offset_mm: [0.0; 3],
            rotation_deg: [0.0; 3],
            flip_z: false,
        };
        engine.tabs[0].mate_references.push(mc.clone());
        engine.tabs[0].parts[0].mate_references.push(mc.clone());

        let inst1 = AssemblyInstance {
            instance_id: 1001,
            name: "Part 1 <1>".to_string(),
            source_tab_id: part_tab_id,
            source_part_id: part1.part_id,
            translation_mm: [0.0, 0.0, 0.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            external_doc_path: None,
            config_overrides: vec![],
            grounded: true,
            source_version_tag: None,
        };
        let inst2 = AssemblyInstance {
            instance_id: 1002,
            name: "Part 1 <2>".to_string(),
            source_tab_id: part_tab_id,
            source_part_id: part1.part_id,
            translation_mm: [0.0, 0.0, 50.0],
            rotation_deg: [0.0, 0.0, 0.0],
            visible: true,
            external_doc_path: None,
            config_overrides: vec![],
            grounded: false,
            source_version_tag: None,
        };
        engine.tabs[1].assembly_instances = vec![inst1, inst2];

        let mate = inventia_math::AssemblyMateSpec {
            id: 10,
            name: "Fastened 1".to_string(),
            kind: inventia_math::AssemblyMateKind::Fastened,
            instance_a: 1001,
            connector_a: mc.frame,
            instance_b: 1002,
            connector_b: inventia_math::MateFrame {
                origin_local_mm: [0.0, 0.0, 0.0],
                x_axis_local: [1.0, 0.0, 0.0],
                z_axis_local: [0.0, 0.0, 1.0],
            },
            offset_mm: 0.0,
            angle_deg: 0.0,
            flipped: false,
            anchor_a: None,
            anchor_b: None,
            status: None,
        };
        engine.tabs[1].assembly_mates = vec![mate];
        solve_tab_assembly_mates(&mut engine.tabs[1], None);

        let t0 = engine.tabs[1].assembly_instances[1].translation_mm;
        assert!((t0[2] - mc_origin[2]).abs() < 1e-6);

        for feat in &mut engine.tabs[0].features {
            if let FeatureNode::Extrude(ext) = feat
                && ext.name == "Extrude 2"
            {
                ext.depth_mm += 20.0;
                break;
            }
        }

        engine.rebuild_tab(part_tab_id);

        let new_bounds = engine.tabs[0].parts[0].mesh.bounds.expect("new bounds");
        assert!(new_bounds.max.z > bounds.max.z);

        let updated_mc = &engine.tabs[0].mate_references[0];
        assert_eq!(updated_mc.frame.origin_local_mm[2], new_bounds.max.z as f64);

        let updated_mate = &engine.tabs[1].assembly_mates[0];
        assert_eq!(updated_mate.connector_a.origin_local_mm[2], new_bounds.max.z as f64);

        let t1 = engine.tabs[1].assembly_instances[1].translation_mm;
        assert!((t1[2] - new_bounds.max.z as f64).abs() < 1e-6);
        assert!(t1[2] > t0[2]);
    }

    #[test]
    fn test_standoff_mate_reference_axial_normal_tracking() {
        use inventia_protocol::{FaceDescriptor, FaceSurfaceKind};
        use inventia_math::{DVec3, MateFrame};

        let old_bottom_face = FaceDescriptor {
            face_id: 1,
            kind: FaceSurfaceKind::Plane {
                origin: DVec3::new(0.0, 0.0, 0.0),
                normal: DVec3::new(0.0, 0.0, -1.0),
            },
            area_mm2: 50.0,
        };
        let old_top_face = FaceDescriptor {
            face_id: 2,
            kind: FaceSurfaceKind::Plane {
                origin: DVec3::new(0.0, 0.0, 10.0),
                normal: DVec3::new(0.0, 0.0, 1.0),
            },
            area_mm2: 50.0,
        };
        let old_cyl = FaceDescriptor {
            face_id: 3,
            kind: FaceSurfaceKind::Cylinder {
                axis_origin: DVec3::new(0.0, 0.0, 0.0),
                axis_dir: DVec3::new(0.0, 0.0, 1.0),
                radius_mm: 5.0,
            },
            area_mm2: 314.0,
        };

        let old_part = PartBody {
            part_id: 101,
            name: "Standoff 10mm".into(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            mesh: BRepSceneMesh {
                faces: vec![old_bottom_face, old_top_face, old_cyl],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: Default::default(),
            transparent: false,
            mate_references: vec![],
        };

        // 50mm Standoff
        let new_bottom_face = FaceDescriptor {
            face_id: 1,
            kind: FaceSurfaceKind::Plane {
                origin: DVec3::new(0.0, 0.0, 0.0),
                normal: DVec3::new(0.0, 0.0, -1.0),
            },
            area_mm2: 50.0,
        };
        let new_top_face = FaceDescriptor {
            face_id: 2,
            kind: FaceSurfaceKind::Plane {
                origin: DVec3::new(0.0, 0.0, 50.0),
                normal: DVec3::new(0.0, 0.0, 1.0),
            },
            area_mm2: 50.0,
        };
        let new_cyl = FaceDescriptor {
            face_id: 3,
            kind: FaceSurfaceKind::Cylinder {
                axis_origin: DVec3::new(0.0, 0.0, 0.0),
                axis_dir: DVec3::new(0.0, 0.0, 1.0),
                radius_mm: 5.0,
            },
            area_mm2: 1570.0,
        };

        let new_part_50mm = PartBody {
            part_id: 101,
            name: "Standoff 50mm".into(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            mesh: BRepSceneMesh {
                faces: vec![new_bottom_face.clone(), new_top_face, new_cyl.clone()],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: Default::default(),
            transparent: false,
            mate_references: vec![],
        };

        let mut top_mate = MateFrame {
            origin_local_mm: [0.0, 0.0, 10.0],
            x_axis_local: [1.0, 0.0, 0.0],
            z_axis_local: [0.0, 0.0, 1.0],
        };
        let mut bottom_mate = MateFrame {
            origin_local_mm: [0.0, 0.0, 0.0],
            x_axis_local: [1.0, 0.0, 0.0],
            z_axis_local: [0.0, 0.0, -1.0],
        };

        // Grow standoff: 10mm -> 50mm
        update_mate_frame_for_part_change(&mut top_mate, &old_part, &new_part_50mm);
        update_mate_frame_for_part_change(&mut bottom_mate, &old_part, &new_part_50mm);

        assert_eq!(top_mate.origin_local_mm[2], 50.0, "Top mate must follow top planar cap to 50mm");
        assert_eq!(bottom_mate.origin_local_mm[2], 0.0, "Bottom mate must remain glued to 0mm bottom cap");

        // Shrink standoff: 50mm -> 5mm
        let shrink_top_face = FaceDescriptor {
            face_id: 2,
            kind: FaceSurfaceKind::Plane {
                origin: DVec3::new(0.0, 0.0, 5.0),
                normal: DVec3::new(0.0, 0.0, 1.0),
            },
            area_mm2: 50.0,
        };
        let shrink_part_5mm = PartBody {
            part_id: 101,
            name: "Standoff 5mm".into(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            mesh: BRepSceneMesh {
                faces: vec![new_bottom_face, shrink_top_face, new_cyl],
                ..Default::default()
            }.into(),
            material: None,
            mass_props: Default::default(),
            transparent: false,
            mate_references: vec![],
        };

        update_mate_frame_for_part_change(&mut top_mate, &new_part_50mm, &shrink_part_5mm);
        update_mate_frame_for_part_change(&mut bottom_mate, &new_part_50mm, &shrink_part_5mm);

        assert_eq!(top_mate.origin_local_mm[2], 5.0, "Top mate must follow top planar cap to 5mm");
        assert_eq!(bottom_mate.origin_local_mm[2], 0.0, "Bottom mate must remain at 0mm bottom cap");
    }
}
