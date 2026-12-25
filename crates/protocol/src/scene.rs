#![forbid(unsafe_code)]

use crate::features::{EdgeId, FaceId, FeatureId, FeatureNode, PartId};
use inventia_math::{Aabb3, DVec3, RebuildMetrics};
use serde::{Deserialize, Serialize};

pub type StudioTabId = u64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PartMassProps {
    pub volume_mm3: f64,
    pub surface_area_mm2: f64,
    pub center_of_mass_mm: [f64; 3],
    /// Geometric second-moment inertia tensor at CoM (in mm^5; multiply by density in kg/mm^3 for kg*mm^2).
    pub inertia_at_com_mm5: [[f64; 3]; 3],
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum FaceSurfaceKind {
    Plane { origin: DVec3, normal: DVec3 },
    Cylinder { axis_origin: DVec3, axis_dir: DVec3, radius_mm: f64 },
    Other,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FaceDescriptor {
    pub face_id: FaceId,
    pub kind: FaceSurfaceKind,
    pub area_mm2: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgePolyline {
    pub edge_id: EdgeId,
    #[serde(default)]
    pub part_id: PartId,
    #[serde(default)]
    pub local_edge_index: u32,
    pub points_mm: Vec<[f32; 3]>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BRepSceneMesh {
    pub positions_mm: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub vertex_face_ids: Vec<FaceId>,
    pub indices: Vec<u32>,
    pub faces: Vec<FaceDescriptor>,
    pub edges: Vec<EdgePolyline>,
    pub bounds: Option<Aabb3>,
    /// Which feature made a face: (face id without the part, feature id), sorted. Faces of
    /// scripts, imports and unnamed geometry are missing.
    #[serde(default)]
    pub face_makers: Vec<(u32, FeatureId)>,
    /// The features of the faces beside an edge, by `local_edge_index`.
    #[serde(default)]
    pub edge_makers: Vec<(u32, FeatureId)>,
    /// `local_edge_index` of the edges whose two faces go on into each other, sorted.
    #[serde(default)]
    pub smooth_edges: Vec<u32>,
}

impl BRepSceneMesh {
    /// Whether feature `feature_id` made face `face_id`.
    pub fn face_made_by(&self, face_id: FaceId, feature_id: FeatureId) -> bool {
        self.face_makers.binary_search(&(face_id % 10_000, feature_id)).is_ok()
    }

    /// Features of the faces beside an edge: the edge itself came with the later one.
    pub fn makers_of_edge(&self, local_edge_index: u32) -> impl Iterator<Item = FeatureId> + '_ {
        let from = self.edge_makers.partition_point(|(e, _)| *e < local_edge_index);
        self.edge_makers[from..].iter().take_while(move |(e, _)| *e == local_edge_index).map(|(_, f)| *f)
    }
}

/// A part-local mate reference. `frame` is the BASE frame: the picked frame, re-derived from
/// `anchor` on every rebuild. The local offsets (`offset_mm`, `rotation_deg`, `flip_z`) are
/// applied on top of it by [`MateReferenceDef::resolved_frame`], so they survive part edits.
/// Every consumer that mates, draws or picks the connector uses `resolved_frame()`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MateReferenceDef {
    pub id: u64,
    pub name: String,
    pub part_id: PartId,
    pub frame: inventia_math::MateFrame,
    /// Topology anchor: the frame is re-derived from this face/edge on every rebuild (see
    /// `mate_anchor`). None = fixed frame (only re-fitted heuristically on part edits).
    #[serde(default)]
    pub anchor: Option<inventia_math::assembly_solver::MateAnchor>,
    /// Drawn and pickable in the viewport. Hidden connectors stay in the tree and keep working
    /// for mates that already use them.
    pub visible: bool,
    /// Local translation along the base frame's `(x, y, z)` axes, mm.
    pub offset_mm: [f64; 3],
    /// Local rotation, degrees: intrinsic X, then Y, then Z about the translated (and flipped)
    /// frame's own axes.
    pub rotation_deg: [f64; 3],
    /// Flip the primary axis: 180 degrees about the base x axis (z and y reversed), applied
    /// before `rotation_deg`.
    pub flip_z: bool,
}

impl MateReferenceDef {
    /// Visible connector with no local offsets.
    pub fn new(id: u64, name: String, part_id: PartId, frame: inventia_math::MateFrame) -> Self {
        Self {
            id,
            name,
            part_id,
            frame,
            anchor: None,
            visible: true,
            offset_mm: [0.0; 3],
            rotation_deg: [0.0; 3],
            flip_z: false,
        }
    }

    /// True when any local offset, rotation or flip is set.
    pub fn has_local_offsets(&self) -> bool {
        self.flip_z || self.offset_mm.iter().chain(self.rotation_deg.iter()).any(|v| *v != 0.0)
    }

    /// The connector frame used for mates, drawing and picking: the base `frame` with the
    /// local offsets applied. Without offsets it is `frame` unchanged.
    pub fn resolved_frame(&self) -> inventia_math::MateFrame {
        if !self.has_local_offsets() {
            return self.frame;
        }
        use inventia_math::DMat4;
        let (bx, by, bz) = self.frame.orthonormal_basis();
        let base_o = DVec3::from_array(self.frame.origin_local_mm);
        let to_world = |v: DVec3| bx * v.x + by * v.y + bz * v.z;
        let [rx, ry, rz] = self.rotation_deg.map(f64::to_radians);
        let flip = if self.flip_z { DMat4::from_scale(DVec3::new(1.0, -1.0, -1.0)) } else { DMat4::IDENTITY };
        let local = flip * DMat4::from_rotation_x(rx) * DMat4::from_rotation_y(ry) * DMat4::from_rotation_z(rz);
        let x = to_world(local.transform_vector3(DVec3::X)).normalize_or_zero();
        let z = to_world(local.transform_vector3(DVec3::Z)).normalize_or_zero();
        let o = base_o + to_world(DVec3::from_array(self.offset_mm));
        inventia_math::MateFrame::new(o.to_array(), z.to_array(), x.to_array())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartBody {
    pub part_id: PartId,
    pub name: String,
    pub color_rgba: [f32; 4],
    pub visible: bool,
    /// Arc-shared, content-hashed mesh (O(1) clone). May be a wire stub on the client until it
    /// is rehydrated from the mesh store (see `shared_mesh`).
    pub mesh: crate::shared_mesh::SharedMesh,
    /// Material (name + constants); its density drives the mass properties. `None`
    /// (a new part) = no material: no mass, and a simulation needs one chosen first.
    #[serde(default)]
    pub material: Option<crate::material::PartMaterial>,
    #[serde(default)]
    pub mass_props: PartMassProps,
    #[serde(default)]
    pub transparent: bool,
    #[serde(default)]
    pub mate_references: Vec<MateReferenceDef>,
    #[serde(default)]
    pub info: crate::modelling::PartInfo,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TreeFolder {
    pub id: u64,
    pub name: String,
    /// `"feature"`, `"part"`, `"instance"`, `"comment"`, `"subassembly:<tab>"`, or `"replicate"` (assembly folder created by
    /// `ReplicateInstance`; deleting it deletes its instances)
    pub kind: String,
    pub item_ids: Vec<u64>,
    #[serde(default)]
    pub collapsed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StudioTabSummary {
    pub id: StudioTabId,
    pub name: String,
    pub kind: crate::drawing::StudioTabKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectedPeerInfo {
    pub client_id: u64,
    pub email: String,
    pub active_tab_id: StudioTabId,
    pub active_tab_name: String,
    /// An AI agent, not a person in front of a screen.
    pub agent: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssemblyInstance {
    pub instance_id: u64,
    pub name: String,
    pub source_tab_id: StudioTabId,
    pub source_part_id: PartId,
    pub translation_mm: [f64; 3],
    pub rotation_deg: [f64; 3],
    pub visible: bool,
    #[serde(default)]
    pub external_doc_path: Option<String>,
    #[serde(default)]
    pub config_overrides: Vec<(String, f64)>,
    #[serde(default)]
    pub grounded: bool,
    #[serde(default)]
    pub source_version_tag: Option<String>,
    /// Set for a part that came with a live subassembly.
    #[serde(default)]
    pub sub: Option<SubMember>,
}

/// Ties an instance to the assembly it was inserted with. All members of a group move as one body
/// and follow that assembly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SubMember {
    /// The `TreeFolder` (kind `subassembly:<tab>`) of this insertion.
    pub group: u64,
    /// The assembly tab it comes from, and the instance there.
    pub tab_id: StudioTabId,
    pub member: u64,
    /// Where that instance stands in its own assembly.
    pub translation_mm: [f64; 3],
    pub rotation_deg: [f64; 3],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: u64,
    pub branch_name: String,
    pub label: String,
    pub author_email: String,
    pub timestamp_str: String,
    #[serde(default)]
    pub version_tag: Option<String>,
    #[serde(default)]
    pub active_tab_id: StudioTabId,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub parent_branch: Option<String>,
    pub parent_entry_id: Option<u64>,
    pub head_entry_id: u64,
}

pub fn default_main_branch() -> String {
    "main".to_string()
}

pub fn default_user_email() -> String {
    "engineer@inventia.cad".to_string()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogPartEntry {
    pub tab_id: StudioTabId,
    pub tab_name: String,
    pub part: PartBody,
    /// Set for per-instance entries (linked document and/or configuration overrides): the
    /// part evaluated for exactly that assembly instance. Look these up by instance id first;
    /// `tab_id` then names a tab of the SOURCE document and may collide with local tabs.
    #[serde(default)]
    pub instance_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentSnapshot {
    pub epoch: u64,
    pub kernel_version: String,
    pub rebuild_ms: f64,
    #[serde(default)]
    pub metrics: RebuildMetrics,
    pub features: Vec<FeatureNode>,
    pub parts: Vec<PartBody>,
    pub scene: BRepSceneMesh,
    pub preview_mesh: Option<BRepSceneMesh>,
    pub preview_is_cut: bool,
    pub last_error: Option<String>,
    #[serde(default)]
    pub active_tab_id: StudioTabId,
    #[serde(default)]
    pub tabs: Vec<StudioTabSummary>,
    #[serde(default)]
    pub is_assembly: bool,
    #[serde(default)]
    pub assembly_instances: Vec<AssemblyInstance>,
    #[serde(default)]
    pub part_catalog: Vec<CatalogPartEntry>,
    #[serde(default)]
    pub rollback_before: Option<FeatureId>,
    #[serde(default)]
    pub can_undo: bool,
    /// Undo steps of the active tab (see `ClientRequest::JoinUndoSteps`).
    #[serde(default)]
    pub undo_depth: u32,
    #[serde(default)]
    pub can_redo: bool,
    #[serde(default)]
    pub connected_clients: u32,
    #[serde(default)]
    pub variables: Vec<inventia_math::StudioVariable>,
    #[serde(default)]
    pub assembly_mates: Vec<inventia_math::AssemblyMateSpec>,
    #[serde(default)]
    pub folders: Vec<TreeFolder>,
    #[serde(default)]
    pub mate_references: Vec<MateReferenceDef>,
    #[serde(default)]
    pub studio_variables_catalog: Vec<(StudioTabId, Vec<inventia_math::StudioVariable>)>,
    #[serde(default = "default_main_branch")]
    pub active_branch: String,
    #[serde(default)]
    pub branches: Vec<BranchInfo>,
    #[serde(default)]
    pub history_log: Vec<HistoryEntry>,
    #[serde(default)]
    pub active_history_id: Option<u64>,
    #[serde(default)]
    pub unsynced_changes_count: u32,
    #[serde(default)]
    pub custom_scripts: Vec<crate::features::CustomScriptManifest>,
    /// Custom Script features of the active tab whose script is not trusted on this computer:
    /// they are not run until the user sends `TrustScript`.
    #[serde(default)]
    pub untrusted_scripts: Vec<crate::features::FeatureId>,
    #[serde(default = "default_user_email")]
    pub active_user_email: String,
    /// Open vault document (None = legacy single-document mode).
    #[serde(default)]
    pub document: Option<crate::cloud::DocumentInfo>,
    /// Open target is a version/commit or the user lacks EDIT: UI must disable editing.
    #[serde(default)]
    pub read_only: bool,
    /// Sync state of the open document.
    #[serde(default)]
    pub sync_state: Option<crate::cloud::DocSyncState>,
    /// Active tab's datum display state (names / visibility / plane sizes).
    #[serde(default)]
    pub datum_display: crate::datum::DatumDisplayTable,
    /// Assembly tabs: every `FeatureNode::AssemblySketch` placement whose source sketch exists,
    /// resolved via `AssemblySketchData::place` (assembly-space plane frame, placement id /
    /// name / visibility). Empty for Part Studios.
    #[serde(default)]
    pub assembly_sketches: Vec<crate::features::SketchData>,
    /// Assembly tabs: connector ids hidden in this assembly (see
    /// `SavedStudioTab::hidden_connectors`). The connectors listed in `part_catalog` already
    /// carry `visible = false` for them.
    #[serde(default)]
    pub hidden_connector_ids: Vec<u64>,
    /// The active tab is a Drawing tab: its sheet and views (`features` / `parts` are empty).
    #[serde(default)]
    pub drawing: Option<crate::drawing::DrawingDef>,
    /// The active tab is a Drawing tab: the evaluated geometry of each view (`drawing.views`
    /// order): projected visible / hidden curves and the visible sketch dimensions with their
    /// tolerances. Runtime only, re-evaluated when a source tab rebuilds.
    #[serde(default)]
    pub drawing_views: Vec<crate::drawing::DrawingViewGeometry>,
    /// The active tab is a Drawing tab: its evaluated annotations (`drawing.annotations` order).
    #[serde(default)]
    pub drawing_annotations: Vec<crate::drawing::DrawingAnnotationGeometry>,
    /// The active tab is a Simulation tab: its study (`features` / `parts` are empty).
    #[serde(default)]
    pub simulation: Option<crate::simulation::SimulationDef>,
    /// The active tab is a Simulation tab: run status and the last results (runtime only).
    #[serde(default)]
    pub simulation_run: Option<crate::simulation::SimulationRun>,
    /// The document is being computed: this is an older (or, while it opens, still empty)
    /// state, and the current one follows.
    #[serde(default)]
    pub computing: bool,
}

impl Default for DocumentSnapshot {
    fn default() -> Self {
        Self {
            epoch: 0,
            kernel_version: String::new(),
            rebuild_ms: 0.0,
            metrics: RebuildMetrics::default(),
            features: Vec::new(),
            parts: Vec::new(),
            scene: BRepSceneMesh::default(),
            preview_mesh: None,
            preview_is_cut: false,
            last_error: None,
            active_tab_id: 0,
            tabs: Vec::new(),
            is_assembly: false,
            assembly_instances: Vec::new(),
            part_catalog: Vec::new(),
            rollback_before: None,
            can_undo: false,
            undo_depth: 0,
            can_redo: false,
            connected_clients: 0,
            variables: Vec::new(),
            assembly_mates: Vec::new(),
            folders: Vec::new(),
            mate_references: Vec::new(),
            studio_variables_catalog: Vec::new(),
            active_branch: default_main_branch(),
            branches: Vec::new(),
            history_log: Vec::new(),
            active_history_id: None,
            unsynced_changes_count: 0,
            custom_scripts: Vec::new(),
            untrusted_scripts: Vec::new(),
            active_user_email: default_user_email(),
            document: None,
            read_only: false,
            sync_state: None,
            datum_display: Vec::new(),
            assembly_sketches: Vec::new(),
            hidden_connector_ids: Vec::new(),
            drawing: None,
            drawing_views: Vec::new(),
            drawing_annotations: Vec::new(),
            simulation: None,
            computing: false,
            simulation_run: None,
        }
    }
}

/// The `index`-th part made by `feature_id` has the id `part_id`, for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartIdEntry {
    pub feature_id: crate::FeatureId,
    pub index: u32,
    pub part_id: PartId,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedStudioTab {
    pub id: StudioTabId,
    pub name: String,
    pub kind: crate::drawing::StudioTabKind,
    /// Drawing tabs only: sheet and views (`None` for every other kind).
    #[serde(default)]
    pub drawing: Option<crate::drawing::DrawingDef>,
    /// Simulation tabs only: the study definition (results are never saved).
    #[serde(default)]
    pub simulation: Option<crate::simulation::SimulationDef>,
    #[serde(default)]
    pub features: Vec<FeatureNode>,
    #[serde(default)]
    pub part_visibility: Vec<(PartId, bool)>,
    #[serde(default)]
    pub part_colors: Vec<(PartId, [f32; 4])>,
    /// Per-part material overrides (parts without an entry use the kernel's material).
    #[serde(default)]
    pub part_materials: Vec<(PartId, crate::material::PartMaterial)>,
    #[serde(default)]
    pub assembly_instances: Vec<AssemblyInstance>,
    #[serde(default)]
    pub variables: Vec<inventia_math::StudioVariable>,
    #[serde(default)]
    pub assembly_mates: Vec<inventia_math::AssemblyMateSpec>,
    #[serde(default)]
    pub folders: Vec<TreeFolder>,
    #[serde(default)]
    pub mate_references: Vec<MateReferenceDef>,
    #[serde(default)]
    pub part_transparencies: Vec<(PartId, bool)>,
    #[serde(default)]
    pub part_names: Vec<(PartId, String)>,
    /// Names / visibility / display sizes of the default planes, origin and axes.
    #[serde(default)]
    pub datum_display: crate::datum::DatumDisplayTable,
    /// Assembly tabs: ids of mate references (owned by referenced Part Studios) hidden in THIS
    /// assembly only. Display state of the assembly; the source `MateReferenceDef::visible` is
    /// not touched, so two assemblies can show different connectors.
    #[serde(default)]
    pub hidden_connectors: Vec<u64>,
    /// Part Studios: which part id each feature gave its parts, so that ids do not move when an
    /// earlier feature changes.
    #[serde(default)]
    pub part_ids: Vec<PartIdEntry>,
}

