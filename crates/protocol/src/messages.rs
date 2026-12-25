#![forbid(unsafe_code)]

use crate::features::{
    ExtrudeMode, FaceRef, FeatureId, FeatureNode, PartId, PlaneData, RegionRef, RevolveAxis, SketchData,
    default_true,
};
use crate::scene::{
    AssemblyInstance, BRepSceneMesh, ConnectedPeerInfo, DocumentSnapshot, StudioTabId,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::io::{Read, Write};

pub const DEFAULT_SERVER_ADDR: &str = "127.0.0.1:7878";
/// Version of the client <-> node wire contract (`ClientRequest` / `ServerResponse`). Sent in
/// `ServerResponse::Pong`; a client must refuse a node with a different value (bincode enums
/// are positional: a mismatched build silently mis-decodes). Bump on ANY wire change.
pub const WIRE_PROTOCOL_VERSION: u32 = 25;
/// Largest frame payload any reader accepts (1 GiB). Checked on write and on read.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024 * 1024;
/// Largest frame payload accepted from a peer that has not authenticated yet (hub connections
/// before sign-in, non-loopback node connections before registration). Use with
/// [`read_frame_limited`].
pub const PRE_AUTH_MAX_FRAME_BYTES: usize = 64 * 1024;
/// First allocation for a frame payload; the buffer grows as bytes actually arrive, so a
/// length header alone never makes the reader allocate the announced size.
const INITIAL_FRAME_BUFFER: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ClientRequest {
    Ping,
    GetSnapshot,
    UpsertPlane {
        plane: PlaneData,
    },
    UpsertSketch {
        sketch: SketchData,
    },
    AddExtrude {
        sketch_id: FeatureId,
        selected_regions: Vec<RegionRef>,
        #[serde(default)]
        selected_faces: Vec<FaceRef>,
        depth_mm: f64,
        symmetric: bool,
        mode: ExtrudeMode,
        #[serde(default)]
        target_parts: Vec<PartId>,
        #[serde(default = "default_true")]
        merge_all: bool,
        #[serde(default)]
        offset_mm: f64,
        /// Expression text for `depth_mm` (e.g. `"#len * 2"`); re-evaluated from the variable
        /// table on every rebuild. `None` = plain number.
        #[serde(default)]
        depth_expr: Option<String>,
        /// Expression text for `offset_mm`.
        #[serde(default)]
        offset_expr: Option<String>,
    },
    UpdateExtrude {
        feature_id: FeatureId,
        selected_regions: Vec<RegionRef>,
        #[serde(default)]
        selected_faces: Vec<FaceRef>,
        depth_mm: f64,
        symmetric: bool,
        mode: ExtrudeMode,
        #[serde(default)]
        target_parts: Vec<PartId>,
        #[serde(default = "default_true")]
        merge_all: bool,
        #[serde(default)]
        offset_mm: f64,
        /// Expression text for `depth_mm` (e.g. `"#len * 2"`); re-evaluated from the variable
        /// table on every rebuild. `None` = plain number.
        #[serde(default)]
        depth_expr: Option<String>,
        /// Expression text for `offset_mm`.
        #[serde(default)]
        offset_expr: Option<String>,
    },
    AddRevolve {
        sketch_id: FeatureId,
        selected_regions: Vec<RegionRef>,
        axis: RevolveAxis,
        angle_deg: f64,
        symmetric: bool,
        mode: ExtrudeMode,
        #[serde(default)]
        target_parts: Vec<PartId>,
        #[serde(default = "default_true")]
        merge_all: bool,
    },
    UpdateRevolve {
        feature_id: FeatureId,
        selected_regions: Vec<RegionRef>,
        axis: RevolveAxis,
        angle_deg: f64,
        symmetric: bool,
        mode: ExtrudeMode,
        #[serde(default)]
        target_parts: Vec<PartId>,
        #[serde(default = "default_true")]
        merge_all: bool,
    },
    UpsertFeature {
        feature: FeatureNode,
    },
    SetPreviewFeature {
        feature: Option<FeatureNode>,
    },
    /// Shows / hides planes and sketches of the active tab. Display only: nothing is rebuilt.
    SetFeatureVisibility {
        feature_ids: Vec<FeatureId>,
        visible: bool,
    },
    /// Shows / hides every part in `part_ids` of the active tab as ONE undo step / one
    /// commit. Answered with one `PartAppearanceUpdated` listing those parts.
    SetPartVisibility {
        part_ids: Vec<PartId>,
        visible: bool,
    },
    DeleteFeature {
        feature_id: FeatureId,
    },
    ClearDocument,
    ExportStep {
        path: String,
    },
    Undo,
    Redo,
    /// Joins every undo step of the active tab above `depth` (`DocumentSnapshot::undo_depth`
    /// before a group of edits) into one step.
    JoinUndoSteps {
        depth: u32,
    },
    /// Measures bodies of the active tab against each other: parts of a Part Studio, instances
    /// of an Assembly (empty = every visible one). Answered with `BodiesInspected`.
    InspectBodies {
        ids: Vec<u64>,
        /// Also list pairs that are apart, up to this distance. Negative = only overlaps.
        clearance_mm: f64,
    },
    ReorderFeature {
        feature_id: FeatureId,
        new_index: usize,
    },
    SetRollback {
        before_feature_id: Option<FeatureId>,
    },
    /// Colors every part in `part_ids` of the active tab, as one undo step / one commit.
    SetPartColor {
        part_ids: Vec<PartId>,
        color_rgba: [f32; 4],
    },
    /// Sets the material (name + constants) of every part in `part_ids` of the active tab, as
    /// one undo step / one commit. The material must be valid (`PartMaterial::problem`); `None` removes it.
    SetPartMaterial {
        part_ids: Vec<PartId>,
        material: Option<crate::material::PartMaterial>,
    },
    ImportStep {
        path: String,
    },
    SelectTab {
        tab_id: StudioTabId,
    },
    /// Creates an empty tab of `kind` and makes it active (a Drawing starts with an A3
    /// landscape sheet and no views).
    CreateTab {
        name: String,
        kind: crate::drawing::StudioTabKind,
    },
    /// Active Drawing tab: replaces the sheet (size / orientation).
    SetDrawingSheet {
        sheet: crate::drawing::DrawingSheet,
    },
    /// Active Drawing tab: creates (`view.id == 0`, id allocated) or replaces a view. The source
    /// must name an existing tab of the matching kind (Part Studio for `Part`, Assembly for
    /// `Assembly`); the scale must be positive and finite.
    UpsertDrawingView {
        view: crate::drawing::DrawingView,
    },
    /// Active Drawing tab: creates (`annotation.id == 0`, id allocated) or replaces an
    /// annotation. Its view and the model points it is attached to must exist.
    UpsertDrawingAnnotation {
        annotation: crate::drawing::DrawingAnnotation,
    },
    DeleteDrawingAnnotation {
        annotation_id: u64,
    },
    /// Active Drawing tab: removes a view and its annotations.
    DeleteDrawingView {
        view_id: u64,
    },
    /// Active Drawing tab: writes the sheet (frame, every view's visible / hidden curves, its
    /// dimensions and the annotations) to `path` as DXF or PDF. Answered with `StepExported` (path, bytes).
    ExportDrawing {
        path: String,
        format: crate::drawing::DrawingExportFormat,
    },
    /// Active Simulation tab: picks the analysed model (an existing Part Studio / Assembly
    /// tab of the matching kind). Switching to another tab clears bodies, fixtures, loads,
    /// contacts and mesh refinements (their ids belong to the old model).
    SetSimulationSource {
        source: crate::simulation::SimulationSource,
    },
    /// Active Simulation tab: adds or replaces (by `body.body`) a body and its material. The
    /// body must exist in the source tab (Part Studio part / assembly instance).
    UpsertSimulationBody {
        body: crate::simulation::SimBody,
    },
    /// Active Simulation tab: removes a body from the study.
    DeleteSimulationBody {
        body: crate::simulation::SimBodyRef,
    },
    /// Active Simulation tab: replaces the mesh settings (sizes must be positive).
    SetSimulationMesh {
        mesh: crate::simulation::SimMeshSettings,
    },
    /// Active Simulation tab: replaces the contact auto-detection settings.
    SetSimulationContactDetection {
        detection: crate::simulation::SimContactDetection,
    },
    /// Active Simulation tab: creates (`id == 0`, id allocated) or replaces a fixture.
    UpsertSimulationFixture {
        fixture: crate::simulation::SimFixture,
    },
    /// Active Simulation tab: creates (`id == 0`, id allocated) or replaces a load.
    UpsertSimulationLoad {
        load: crate::simulation::SimLoad,
    },
    /// Active Simulation tab: creates (`id == 0`, id allocated) or replaces a contact.
    UpsertSimulationContact {
        contact: crate::simulation::SimContact,
    },
    /// Active Simulation tab: removes the fixture, load or contact with this id.
    DeleteSimulationItem {
        id: u64,
    },
    /// Active Simulation tab: runs the study. Never committed (results are runtime state in
    /// `DocumentSnapshot::simulation_run`); an invalid study ends in `SimulationStatus::Error`
    /// naming every problem.
    RunSimulation,
    /// Simulation tab `tab_id`: stops its running mesh / solve job. The status becomes
    /// `SimulationStatus::Cancelled` and the results of the previous run (if any) are kept.
    /// Never committed (runtime state only).
    CancelSimulation {
        tab_id: StudioTabId,
    },
    /// Simulation tab `tab_id`: meshes every study body on a worker without solving. The
    /// mesh arrives as `SimulationRun::mesh` with status `SimulationStatus::Meshed`; a later
    /// `RunSimulation` may reuse it. Never committed (runtime state only).
    MeshSimulation {
        tab_id: StudioTabId,
    },
    /// Simulation tab `tab_id`: detects touching faces between the study bodies now (with the
    /// study's `SimContactDetection` tolerance and default kind) and stores them in
    /// `SimulationDef::contacts` as one undoable "Detect Contacts" edit (committed).
    DetectSimulationContacts {
        tab_id: StudioTabId,
    },
    RenameTab {
        tab_id: StudioTabId,
        name: String,
    },
    DeleteTab {
        tab_id: StudioTabId,
    },
    UpsertAssemblyInstance {
        instance: AssemblyInstance,
    },
    UpsertAssemblyInstances {
        instances: Vec<AssemblyInstance>,
        fixed_instance_id: Option<u64>,
    },
    DeleteAssemblyInstance {
        instance_id: u64,
    },
    /// Sets transparency of every part in `part_ids` of the active tab, as one undo step /
    /// one commit.
    SetPartTransparency {
        part_ids: Vec<PartId>,
        transparent: bool,
    },
    RenamePart {
        part_id: PartId,
        name: String,
    },
    RenameFeature {
        feature_id: FeatureId,
        name: String,
    },
    IsolatePart {
        part_id: Option<PartId>,
    },
    UpsertVariables {
        variables: Vec<inventia_math::StudioVariable>,
    },
    /// Creates / replaces a mate reference of the active tab. Sent from an Assembly tab for a
    /// connector the assembly does not own but shows from a referenced Part Studio (its part
    /// catalog), only `connector.visible` is used: it hides / shows that connector in this
    /// assembly (`SavedStudioTab::hidden_connectors`); the Part Studio is not changed.
    UpsertMateReference {
        connector: crate::scene::MateReferenceDef,
    },
    DeleteMateReference {
        connector_id: u64,
    },
    UpsertAssemblyMate {
        mate: inventia_math::AssemblyMateSpec,
    },
    DeleteAssemblyMate {
        mate_id: u64,
    },
    /// Puts assembly tab `tab_id` into the active one, as one body that follows its changes.
    InsertSubassembly { tab_id: StudioTabId, translation_mm: [f64; 3], rotation_deg: [f64; 3] },
    /// The parts of a subassembly stay, each on its own from now on.
    DetachSubassembly { folder_id: u64 },
    UpsertFolder {
        folder: crate::scene::TreeFolder,
    },
    DeleteFolder {
        folder_id: u64,
    },
    ExportSelectedStep {
        path: String,
        part_ids: Vec<PartId>,
    },
    ExportFaceDxf {
        path: String,
        face_ids: Vec<crate::features::FaceId>,
    },
    CreateVersion {
        name: String,
    },
    CreateBranch {
        branch_name: String,
        from_entry_id: Option<u64>,
    },
    SwitchBranch {
        branch_name: String,
    },
    CheckoutHistoryEntry {
        entry_id: u64,
    },
    RestoreHistoryEntry {
        entry_id: u64,
    },
    MergeBranch {
        source_branch: String,
        target_branch: String,
    },
    /// The user read this script and lets it run on this computer (exactly this source). Not a
    /// document edit: it also works in read-only documents.
    TrustScript {
        script_py: String,
    },
    /// Saves a script the user wrote or edited to the document, which also trusts it.
    RegisterCustomScript {
        manifest: crate::features::CustomScriptManifest,
    },
    RequestPeersList,
    /// The user's own materials, kept by the node for all documents. Answer: `Materials`.
    Materials(MaterialRequest),
    /// What kind of program this connection is, shown to the others in the document.
    Introduce {
        agent: bool,
    },
    SpectatePeer {
        target_client_id: Option<u64>,
    },
    SendViewportState {
        tab_id: StudioTabId,
        eye_mm: [f64; 3],
        target_mm: [f64; 3],
        up: [f64; 3],
        ortho_scale: f64,
        is_ortho: bool,
        cursor_world_mm: Option<[f64; 3]>,
    },
    /// Node <-> hub sync traffic (see `cloud.rs`). Only valid on hub connections.
    Sync(crate::cloud::SyncRequest),
    /// Client <-> node collaboration / document management.
    Cloud(crate::cloud::CloudRequest),
    /// Interactive drag of one or more assembly instances. `instances` carries the requested
    /// poses of the dragged instances (only translation / rotation of existing instances are
    /// applied); every id in `dragged_ids` is pinned to its pose when feasible (otherwise it is
    /// a soft target) and all other instances solve around them with minimal motion.
    /// `commit = false` while the mouse moves: the result is broadcast but creates no undo step
    /// and no history commit. `commit = true` on release: exactly one undo step (back to the
    /// pose before the first uncommitted drag message) and one commit.
    DragAssemblyInstances {
        instances: Vec<AssemblyInstance>,
        dragged_ids: Vec<u64>,
        commit: bool,
    },
    /// Full meshes for content hashes the client received as stubs but no longer holds
    /// (evicted from its mesh store / never received). Answered with `ServerResponse::Meshes`.
    RequestMeshes {
        hashes: Vec<crate::shared_mesh::MeshHash>,
    },
    /// Replicate an instance onto user-selected faces and circular edges: for every
    /// `(instance_id, face_id)` in `target_faces` and every `(instance_id, edge_id,
    /// local_edge_index)` in `target_edges` a new instance of `source_instance_id` is created
    /// and mated like `seed_mate_id` (same kind / offset / angle / flip), anchored on that face
    /// / edge (edges: `CircularEdgeCenter`). Face targets must match the seed's target-side face
    /// (surface type + radius / size); edge targets must be circles of the seed edge's radius
    /// (bare rims of holes without a cylinder face work), or, when the seed is on a face, rims
    /// of a hole face matching it (`mate_anchor::replicate_edge_target`). Others are skipped.
    /// One undo step, one commit. Answered with `ReplicateReport` + `Snapshot`.
    ReplicateInstance {
        source_instance_id: u64,
        seed_mate_id: u64,
        target_faces: Vec<(u64, crate::features::FaceId)>,
        target_edges: Vec<(u64, crate::features::EdgeId, u32)>,
    },
    /// Deletes a whole selection of the active tab as ONE undo step / one commit: mates and
    /// connectors first, then instances (with their mates / orphaned relations), features
    /// (with their dependents) and folders. Unknown ids are ignored.
    DeleteItems {
        instance_ids: Vec<u64>,
        mate_ids: Vec<u64>,
        feature_ids: Vec<u64>,
        folder_ids: Vec<u64>,
        connector_ids: Vec<u64>,
    },
    /// Renames a variable of the active tab and rewrites every whole `#old_name` token in the
    /// tab's variable and feature expressions, as ONE undo step / one commit.
    RenameVariable {
        old_name: String,
        new_name: String,
    },
    /// Display state of default datums (planes / origin / axes) of tab `tab_id`, applied to
    /// every datum in `datums` as ONE undo step / one commit. Only `Some` fields change; a
    /// blank `name` resets the default name; `bounds_mm` (`[u_min, v_min, u_max, v_max]`,
    /// plane-local mm) applies to planes only. Display only: never triggers a rebuild.
    SetDatumDisplay {
        tab_id: StudioTabId,
        datums: Vec<crate::datum::DatumKind>,
        name: Option<String>,
        visible: Option<bool>,
        bounds_mm: Option<[f64; 4]>,
    },
    /// Displayed card bounds (`[u_min, v_min, u_max, v_max]`, plane-local mm) of user plane
    /// `feature_id` of the active tab. One undo step / one commit; display only: never
    /// triggers a rebuild.
    SetPlaneDisplayBounds {
        feature_id: FeatureId,
        bounds_mm: [f64; 4],
    },
    /// Signs a web gateway connection in with a hub account (see `crate::gateway`). Refused
    /// by nodes; answered by `ServerResponse::GatewaySignedIn` or `Error`.
    GatewayAuth(crate::gateway::GatewayAuth),
    /// Stop what the open document is computing now. Taken at once, also while an earlier
    /// request of the same client is computed; a stopped edit changes nothing.
    CancelWork,
}

/// Display state of one part in `ServerResponse::PartAppearanceUpdated`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartAppearance {
    pub part_id: PartId,
    pub visible: bool,
    pub color_rgba: [f32; 4],
    pub transparent: bool,
    pub name: String,
}

/// `(instance_id, translation_mm, rotation_deg)` of one assembly instance.
pub type InstancePose = (u64, [f64; 3], [f64; 3]);

/// How far a long computation on the open document is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkProgress {
    /// The request, or opening the document.
    pub what: String,
    /// Who asked for it (0 = nobody in particular).
    pub client_id: u64,
    pub by: Option<String>,
    /// The feature computed now.
    pub step: String,
    pub done: u32,
    /// 0 = not known.
    pub total: u32,
    pub seconds: f32,
    /// Somebody pressed Cancel.
    pub stopping: bool,
}

/// Two bodies of an [`ClientRequest::InspectBodies`] answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BodyPair {
    pub a: u64,
    pub b: u64,
    /// Smallest distance; 0 = touching or overlapping.
    pub distance_mm: f64,
    /// Closest point on each; the middle of the common volume when they overlap.
    pub at_mm: [[f64; 3]; 2],
    /// Common volume; 0 = they do not overlap.
    pub overlap_mm3: f64,
    /// How far they go into each other (the thickness of what they share).
    pub depth_mm: f64,
    /// The common body could not be computed; `depth_mm` comes from the display meshes, the exact
    /// shapes only confirm that the point is inside both.
    pub uncertain: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MaterialRequest {
    List,
    /// Adds the material, or replaces the one of the same name. Parts keep their own copy.
    Save(crate::material::PartMaterial),
    Delete { name: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ServerResponse {
    Pong {
        kernel_version: String,
        /// [`WIRE_PROTOCOL_VERSION`] of the node build.
        protocol_version: u32,
    },
    Snapshot(Box<DocumentSnapshot>),
    PreviewUpdated {
        epoch: u64,
        preview_mesh: Option<BRepSceneMesh>,
        preview_is_cut: bool,
        eval_ms: f64,
    },
    /// Answer to `ClientRequest::InspectBodies`: the pairs that overlap or are close enough.
    BodiesInspected {
        pairs: Vec<BodyPair>,
        /// Bodies that could not be measured (linked or configured instances), by name.
        skipped: Vec<String>,
    },
    StepExported {
        path: String,
        bytes_written: usize,
    },
    /// An export of a remote client (browser tab, LAN client): the file itself instead of
    /// `StepExported`, because the client cannot read the node's disk.
    FileExported {
        name: String,
        bytes: Vec<u8>,
    },
    /// Appearance delta (no geometry): the new state of every part a `SetPartVisibility` /
    /// `SetPartColor` / `SetPartTransparency` / `RenamePart` touched.
    PartAppearanceUpdated {
        epoch: u64,
        parts: Vec<PartAppearance>,
    },
    PeersListUpdated {
        peers: Vec<ConnectedPeerInfo>,
        /// The receiver's own entry in `peers`.
        your_client_id: u64,
        spectator_count_for_you: u32,
    },
    SpectateFrame {
        source_client_id: u64,
        source_email: String,
        tab_id: StudioTabId,
        eye_mm: [f64; 3],
        target_mm: [f64; 3],
        up: [f64; 3],
        ortho_scale: f64,
        is_ortho: bool,
        cursor_world_mm: Option<[f64; 3]>,
    },
    Error {
        message: String,
    },
    Sync(crate::cloud::SyncResponse),
    Cloud(crate::cloud::CloudResponse),
    /// Answer to `ClientRequest::RequestMeshes`: full (never stubbed) meshes. Hashes the node
    /// no longer has are simply missing (a newer snapshot will follow).
    Meshes {
        meshes: Vec<crate::shared_mesh::SharedMesh>,
    },
    /// Light-weight assembly drag frame: new poses of instances of `tab_id` (no geometry, no
    /// snapshot). Clients on another tab ignore it.
    InstancePosesUpdated {
        epoch: u64,
        tab_id: StudioTabId,
        poses: Vec<InstancePose>,
    },
    /// Outcome of `ClientRequest::ReplicateInstance` (sent before the snapshot).
    ReplicateReport {
        created_instance_ids: Vec<u64>,
        /// `(instance_id, face_id, reason)` of every face target that was not replicated onto.
        skipped: Vec<(u64, crate::features::FaceId, String)>,
        /// `(instance_id, edge_id, reason)` of every edge target that was not replicated onto.
        skipped_edges: Vec<(u64, crate::features::EdgeId, String)>,
    },
    /// Answer to `ClientRequest::GatewayAuth`: the hub verified the account; `token` resumes
    /// this hub session (`GatewayAuth::Token`) in another browser tab.
    GatewaySignedIn {
        token: String,
        user: crate::cloud::UserInfo,
    },
    /// Sent to every client of a document while a long computation runs on it, and `None` once
    /// it ended.
    Progress(Option<WorkProgress>),
    /// The user's own materials, by name. Sent with every opened document and to everybody
    /// after a change.
    Materials(Vec<crate::material::PartMaterial>),
}

pub type WireError = ProtocolError;

#[derive(thiserror::Error, Debug)]
pub enum ProtocolError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Bincode(#[from] bincode::Error),
    #[error("Frame too large: {0} bytes (max {MAX_FRAME_BYTES})")]
    FrameTooLarge(usize),
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<(), ProtocolError> {
    let bytes = bincode::serialize(msg)?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    let len = bytes.len() as u32;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()?;
    Ok(())
}

/// One message body without the length prefix (web gateway: one bincode value per binary
/// WebSocket message). Refuses bodies above [`MAX_FRAME_BYTES`] like [`write_frame`].
pub fn encode_message<T: Serialize>(msg: &T) -> Result<Vec<u8>, ProtocolError> {
    let bytes = bincode::serialize(msg)?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    Ok(bytes)
}

/// Decode one message body written by [`encode_message`]; a body above `max_len` (never more
/// than [`MAX_FRAME_BYTES`]) is refused with `FrameTooLarge` before decoding.
pub fn decode_message<T: DeserializeOwned>(bytes: &[u8], max_len: usize) -> Result<T, ProtocolError> {
    if bytes.len() > max_len.min(MAX_FRAME_BYTES) {
        return Err(ProtocolError::FrameTooLarge(bytes.len()));
    }
    Ok(bincode::deserialize(bytes)?)
}

/// Reads one frame of at most [`MAX_FRAME_BYTES`].
pub fn read_frame<R: Read, T: DeserializeOwned>(r: &mut R) -> Result<T, ProtocolError> {
    read_frame_limited(r, MAX_FRAME_BYTES)
}

/// Reads one frame whose payload is at most `max_len` bytes (never more than
/// [`MAX_FRAME_BYTES`]). A larger header is refused with `FrameTooLarge` before any payload
/// byte is read. The payload buffer starts small and grows while reading.
pub fn read_frame_limited<R: Read, T: DeserializeOwned>(r: &mut R, max_len: usize) -> Result<T, ProtocolError> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > max_len.min(MAX_FRAME_BYTES) {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    let mut buf = Vec::with_capacity(len.min(INITIAL_FRAME_BUFFER));
    r.take(len as u64).read_to_end(&mut buf)?;
    if buf.len() != len {
        return Err(ProtocolError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("frame ended after {} of {len} bytes", buf.len()),
        )));
    }
    let msg: T = bincode::deserialize(&buf)?;
    Ok(msg)
}
