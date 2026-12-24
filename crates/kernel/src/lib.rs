#![deny(unsafe_code)]

pub mod drawing;
mod memo;
pub mod occt_ffi;
pub mod preview;
pub mod script_ops;
pub mod sketch_loops;
pub mod solid_ops;

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use occt_ffi::OcctShape;
use inventia_math::{
    Aabb3, DVec2, DVec3, DimensionKind, PlaneFrame3, RebuildMetrics, SketchConstraint,
    SketchCurve, StageMetric,
};
use inventia_protocol::{
    BRepSceneMesh, DocumentSnapshot, ExtrudeMode, FaceDescriptor, FaceId,
    FaceSurfaceKind, FeatureId, FeatureNode, MateReferenceDef, PartBody, PartId, PartMassProps, PartMaterial, SharedMesh, SketchData, SketchPlaneRef,
};
pub use sketch_loops::{
    ClassifiedLoops, ExactClassifiedWire, build_classified_loops_for_regions,
    build_exact_classified_wire, build_exact_wire_for_regions, refresh_sketch_loops,
    triangulate_ccw_polygon,
};
pub use memo::PartIds;
pub use solid_ops::PART_COLORS;

struct CachedStepSolid {
    name: String,
    color_rgba: [f32; 4],
    shape: OcctShape,
    /// Tessellation stamped for the part id it was last used with: rebuilds that keep the same
    /// part id reuse this exact allocation (no re-stamp, no re-hash). Stamping is idempotent
    /// (`face_id % 10_000` is the local id), so a new part id re-stamps this copy; no second
    /// unstamped copy is kept (halves the cache memory of large imports).
    stamped: (PartId, SharedMesh),
    mass_props: PartMassProps,
}

/// Set by [`disable_file_imports`]: `ImportStep` features fail instead of reading their path.
static FILE_IMPORTS_DISABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Make every `ImportStep` feature of this process fail instead of reading its file path
/// (web gateway servers rebuild documents of other accounts: their paths must never read the
/// server's files). Process-wide and permanent.
pub fn disable_file_imports() {
    FILE_IMPORTS_DISABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

static GLOBAL_STEP_CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Vec<CachedStepSolid>>>> =
    std::sync::OnceLock::new();

/// Distinct STEP files kept tessellated in memory.
const STEP_CACHE_MAX_FILES: usize = 16;

fn step_cache_key(path: &str) -> String {
    let meta = std::fs::metadata(path).ok();
    let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta.and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{path}|{len}|{mtime}")
}

fn global_step_cache() -> &'static std::sync::Mutex<HashMap<String, Vec<CachedStepSolid>>> {
    GLOBAL_STEP_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[derive(Debug, thiserror::Error)]
pub enum KernelError {
    #[error("its sketch (#{0}) does not exist (any more)")]
    MissingSketch(FeatureId),
    #[error("Sketch '{0}' has no closed shape: its lines must join up end to end")]
    NoClosedLoops(String),
    #[error("Cannot apply Add/Remove boolean when no prior 3D body exists")]
    NoBaseBodyForBoolean,
    #[error("No 3D solid geometry exists in the document")]
    EmptyScene,
    #[error("{0}")]
    Occt(String),
}

/// User edits of part metadata that win over the kernel's / script's values.
#[derive(Clone, Copy)]
pub struct PartOverrides<'a> {
    pub visibility: &'a HashMap<PartId, bool>,
    pub colors: &'a HashMap<PartId, [f32; 4]>,
    pub materials: &'a HashMap<PartId, PartMaterial>,
}

impl<'a> PartOverrides<'a> {
    pub fn new(
        visibility: &'a HashMap<PartId, bool>,
        colors: &'a HashMap<PartId, [f32; 4]>,
        materials: &'a HashMap<PartId, PartMaterial>,
    ) -> Self {
        Self { visibility, colors, materials }
    }
}

impl Default for PartOverrides<'static> {
    fn default() -> Self {
        static EMPTY_VIS: std::sync::LazyLock<HashMap<PartId, bool>> = std::sync::LazyLock::new(HashMap::new);
        static EMPTY_COL: std::sync::LazyLock<HashMap<PartId, [f32; 4]>> = std::sync::LazyLock::new(HashMap::new);
        static EMPTY_MAT: std::sync::LazyLock<HashMap<PartId, PartMaterial>> = std::sync::LazyLock::new(HashMap::new);
        Self {
            visibility: &EMPTY_VIS,
            colors: &EMPTY_COL,
            materials: &EMPTY_MAT,
        }
    }
}

pub struct KernelRebuildOutput {
    pub parts: Vec<PartBody>,
    /// Bounds of the visible parts only (arrays empty): the merged mesh is no longer built on
    /// every rebuild. Use [`KernelRebuildOutput::merged_scene`] when a merged mesh is needed.
    pub combined_scene: BRepSceneMesh,
    pub preview_mesh: Option<BRepSceneMesh>,
    pub preview_is_cut: bool,
    pub metrics: RebuildMetrics,
    /// Features that failed during this rebuild, in feature order. A failed feature is skipped
    /// (its input bodies pass through unchanged); every other feature, before or after it, is
    /// still evaluated, so `parts` always reflects the current upstream edits.
    pub feature_errors: Vec<FeatureError>,
}

/// One failed feature of an otherwise successful rebuild.
#[derive(Clone, Debug, PartialEq)]
pub struct FeatureError {
    pub feature_id: FeatureId,
    /// `"<feature name>: <kernel error>"`.
    pub message: String,
}

impl KernelRebuildOutput {
    /// All feature failures joined into one user-facing message (`None` when every feature built).
    pub fn error_summary(&self) -> Option<String> {
        (!self.feature_errors.is_empty())
            .then(|| self.feature_errors.iter().map(|e| e.message.as_str()).collect::<Vec<_>>().join("; "))
    }

    /// All visible part meshes merged into one (built on demand: tools / tests).
    pub fn merged_scene(&self) -> BRepSceneMesh {
        let mut s = BRepSceneMesh { bounds: self.combined_scene.bounds, ..Default::default() };
        for p in self.parts.iter().filter(|p| p.visible) {
            let base_v = s.positions_mm.len() as u32;
            s.positions_mm.extend_from_slice(&p.mesh.positions_mm);
            s.normals.extend_from_slice(&p.mesh.normals);
            s.vertex_face_ids.extend_from_slice(&p.mesh.vertex_face_ids);
            s.indices.extend(p.mesh.indices.iter().map(|&i| i + base_v));
            s.faces.extend_from_slice(&p.mesh.faces);
            s.edges.extend_from_slice(&p.mesh.edges);
        }
        s
    }
}

/// Abstract CAD B-Rep kernel boundary (`§3.1` in `docs/PROJECT.md`).
pub trait CadKernel: Send {
    fn version(&self) -> String;
    fn rebuild(
        &mut self,
        features: &mut [FeatureNode],
        preview_feature: Option<&FeatureNode>,
        rollback_before: Option<FeatureId>,
        overrides: &PartOverrides,
    ) -> Result<KernelRebuildOutput, KernelError>;
    fn update_preview(&mut self, preview_feature: Option<&FeatureNode>) -> (Option<BRepSceneMesh>, bool);
    fn eval_preview(&mut self, preview_feature: Option<&FeatureNode>) -> (Option<BRepSceneMesh>, bool) {
        self.update_preview(preview_feature)
    }
    fn export_step(&self, path: &Path) -> Result<(), KernelError>;
    fn export_selected_step_file(&self, path: &str, part_ids: &[PartId]) -> Result<usize, String>;
    fn export_faces_dxf_file(&self, path: &str, face_ids: &[FaceId]) -> Result<usize, String>;
    fn rebuild_with_vars(
        &mut self,
        features: &mut [FeatureNode],
        preview_feature: Option<&FeatureNode>,
        rollback_before: Option<FeatureId>,
        overrides: &PartOverrides,
        variables: &[inventia_math::StudioVariable],
    ) -> Result<KernelRebuildOutput, KernelError> {
        let _ = variables;
        self.rebuild(features, preview_feature, rollback_before, overrides)
    }
}

/// Prebuilt OpenCASCADE (`OCCT`) implementation of [`CadKernel`].
pub struct OcctKernel {
    pub linear_deflection_mm: f64,
    pub angular_deflection_rad: f64,
    pub cached_bodies: Vec<(PartId, String, [f32; 4], OcctShape, SharedMesh)>,
    pub cached_sketches: HashMap<FeatureId, SketchData>,
    pub cached_plane_frames: HashMap<FeatureId, PlaneFrame3>,
    pub imported_step_cache: HashMap<String, OcctShape>,
    pub last_parts: Vec<PartBody>,
    /// Part ids given so far (saved with the tab).
    pub part_ids: PartIds,
    memo: memo::Memo,
    /// Finished meshes by shape: `(shape tag, part id, many parts)`.
    part_meshes: HashMap<(u64, PartId, u8), (SharedMesh, PartMassProps)>,
    /// Bodies of the last run of each script feature, with the inputs of that run.
    script_runs: HashMap<FeatureId, (inventia_protocol::CustomScriptData, PlaneFrame3, Vec<script_ops::ScriptBody>)>,
    /// Each sketch as the last rebuild left it.
    solved_sketches: HashMap<FeatureId, SketchData>,
}

impl Default for OcctKernel {
    fn default() -> Self {
        Self::new(0.15, 0.25)
    }
}


impl OcctKernel {
    pub fn new(linear_deflection_mm: f64, angular_deflection_rad: f64) -> Self {
        Self {
            linear_deflection_mm,
            angular_deflection_rad,
            cached_bodies: Vec::new(),
            cached_sketches: HashMap::new(),
            cached_plane_frames: HashMap::new(),
            imported_step_cache: HashMap::new(),
            last_parts: Vec::new(),
            part_ids: PartIds::default(),
            memo: memo::Memo::default(),
            part_meshes: HashMap::new(),
            script_runs: HashMap::new(),
            solved_sketches: HashMap::new(),
        }
    }

    pub fn rebuild_with_variables(
        &mut self,
        features: &mut [FeatureNode],
        rollback_before: Option<FeatureId>,
        variables: &[inventia_math::StudioVariable],
    ) -> DocumentSnapshot {
        let t0 = Instant::now();
        let res = self.rebuild_with_vars(
            features,
            None,
            rollback_before,
            &PartOverrides::default(),
            variables,
        );

        let rebuild_ms = t0.elapsed().as_secs_f64() * 1000.0;
        match res {
            Ok(out) => {
                let last_error = out.error_summary();
                let all_connectors: Vec<MateReferenceDef> = out.parts.iter().flat_map(|p| p.mate_references.clone()).collect();
                DocumentSnapshot {
                    document: None,
                    read_only: false,
                    sync_state: None,
                    epoch: 1,
                    kernel_version: self.version(),
                    rebuild_ms,
                    metrics: out.metrics,
                    features: features.to_vec(),
                    parts: out.parts,
                    scene: out.combined_scene,
                    preview_mesh: out.preview_mesh,
                    preview_is_cut: out.preview_is_cut,
                    last_error,
                    active_tab_id: 1,
                    tabs: Vec::new(),
                    is_assembly: false,
                    assembly_instances: Vec::new(),
                    part_catalog: Vec::new(),
                    rollback_before,
                    can_undo: false,
                    can_redo: false,
                    connected_clients: 1,
                    variables: variables.to_vec(),
                    assembly_mates: Vec::new(),
                    folders: Vec::new(),
                    mate_references: all_connectors,
                    studio_variables_catalog: Vec::new(),
                    active_branch: "main".into(),
                    branches: Vec::new(),
                    history_log: Vec::new(),
                    active_history_id: None,
                    unsynced_changes_count: 0,
                    custom_scripts: Vec::new(),
                    active_user_email: "engineer@inventia.cad".into(),
                    datum_display: Vec::new(),
                    assembly_sketches: Vec::new(),
                    ..DocumentSnapshot::default()
                }
            }
            Err(e) => {
                let parts = self.last_parts.clone();
                let all_connectors: Vec<MateReferenceDef> = parts.iter().flat_map(|p| p.mate_references.clone()).collect();
                let scene = if !parts.is_empty() {
                    let mut s = BRepSceneMesh::default();
                    let mut bounds = Aabb3::EMPTY;
                    for p in &parts {
                        if p.visible {
                            let base_v = s.positions_mm.len() as u32;
                            s.positions_mm.extend_from_slice(&p.mesh.positions_mm);
                            s.normals.extend_from_slice(&p.mesh.normals);
                            s.vertex_face_ids.extend_from_slice(&p.mesh.vertex_face_ids);
                            s.indices.extend(p.mesh.indices.iter().map(|&i| i + base_v));
                            s.faces.extend_from_slice(&p.mesh.faces);
                            s.edges.extend_from_slice(&p.mesh.edges);
                            if let Some(b) = p.mesh.bounds {
                                bounds.include(b.min);
                                bounds.include(b.max);
                            }
                        }
                    }
                    if bounds.is_valid() {
                        s.bounds = Some(bounds);
                    }
                    s
                } else {
                    BRepSceneMesh::default()
                };
                DocumentSnapshot {
                    document: None,
                    read_only: false,
                    sync_state: None,
                    epoch: 1,
                    kernel_version: self.version(),
                    rebuild_ms,
                    metrics: RebuildMetrics::default(),
                    features: features.to_vec(),
                    parts,
                    scene,
                    preview_mesh: None,
                    preview_is_cut: false,
                    last_error: Some(e.to_string()),
                    active_tab_id: 1,
                    tabs: Vec::new(),
                    is_assembly: false,
                    assembly_instances: Vec::new(),
                    part_catalog: Vec::new(),
                    rollback_before,
                    can_undo: false,
                    can_redo: false,
                    connected_clients: 1,
                    variables: variables.to_vec(),
                    assembly_mates: Vec::new(),
                    folders: Vec::new(),
                    mate_references: all_connectors,
                    studio_variables_catalog: Vec::new(),
                    active_branch: "main".into(),
                    branches: Vec::new(),
                    history_log: Vec::new(),
                    active_history_id: None,
                    unsynced_changes_count: 0,
                    custom_scripts: Vec::new(),
                    active_user_email: "engineer@inventia.cad".into(),
                    datum_display: Vec::new(),
                    assembly_sketches: Vec::new(),
                    ..DocumentSnapshot::default()
                }
            }
        }
    }

    /// The last rebuild's parts as STEP products: name, colour and material (name +
    /// density) from the rebuilt `PartBody` metadata.
    fn step_parts(&self, keep: impl Fn(PartId, Option<&PartBody>) -> bool) -> Vec<occt_ffi::StepPart<'_>> {
        self.cached_bodies
            .iter()
            .filter_map(|(part_id, name, color, shape, _)| {
                let part = self.last_parts.iter().find(|p| p.part_id == *part_id);
                if !keep(*part_id, part) {
                    return None;
                }
                Some(occt_ffi::StepPart {
                    shape,
                    name: Some(name.as_str()),
                    color_rgba: Some(part.map_or(*color, |p| p.color_rgba)),
                    material: part.and_then(|p| p.material.as_ref()).map(|m| (m.name.as_str(), m.density_g_cm3)),
                })
            })
            .collect()
    }

    /// Writes the given parts (all visible parts when `part_ids` is empty) to one STEP file, each
    /// part one product with its name, colour and material. Returns the file size in bytes.
    pub fn export_selected_step_file(&self, path: &str, part_ids: &[PartId]) -> Result<usize, String> {
        let parts = if part_ids.is_empty() {
            self.step_parts(|_, p| p.is_none_or(|p| p.visible))
        } else {
            self.step_parts(|id, _| part_ids.contains(&id))
        };
        if parts.is_empty() {
            return Err("No matching parts to export to STEP".to_string());
        }
        occt_ffi::export_parts_to_step(&parts, Path::new(path)).map_err(|e| e.to_string())?;
        std::fs::metadata(path).map(|m| m.len() as usize).map_err(|e| e.to_string())
    }

    pub fn export_faces_dxf_file(&self, path: &str, face_ids: &[FaceId]) -> Result<usize, String> {
        let mut target_faces: Vec<(&PartBody, FaceDescriptor)> = Vec::new();
        if !face_ids.is_empty() {
            for part in &self.last_parts {
                for f in &part.mesh.faces {
                    if face_ids.contains(&f.face_id) {
                        target_faces.push((part, f.clone()));
                    }
                }
            }
        } else {
            let mut best: Option<(&PartBody, FaceDescriptor)> = None;
            let mut max_area = -1.0;
            for part in &self.last_parts {
                if !part.visible {
                    continue;
                }
                for f in &part.mesh.faces {
                    if matches!(f.kind, FaceSurfaceKind::Plane { .. }) && f.area_mm2 > max_area {
                        max_area = f.area_mm2;
                        best = Some((part, f.clone()));
                    }
                }
            }
            if let Some(b) = best {
                target_faces.push(b);
            }
        }

        if target_faces.is_empty() {
            return Err("No planar face found for DXF export".to_string());
        }

        let primary_plane = target_faces.iter().find_map(|(_, f)| match f.kind {
            FaceSurfaceKind::Plane { origin, normal } => Some((origin, normal)),
            _ => None,
        });

        let (frame_origin, frame_normal) = primary_plane
            .ok_or_else(|| "Selected faces contain no planar reference face".to_string())?;
        let frame = PlaneFrame3::from_origin_normal(frame_origin, frame_normal);

        let mut dxf_lines = Vec::new();
        for (part, _face) in &target_faces {
            for edge in &part.mesh.edges {
                for pair in edge.points_mm.windows(2) {
                    let p0 = DVec3::new(pair[0][0] as f64, pair[0][1] as f64, pair[0][2] as f64);
                    let p1 = DVec3::new(pair[1][0] as f64, pair[1][1] as f64, pair[1][2] as f64);

                    let d0 = (p0 - frame.origin).dot(frame.normal).abs();
                    let d1 = (p1 - frame.origin).dot(frame.normal).abs();
                    if d0 <= 0.15 && d1 <= 0.15 {
                        let uv0 = frame.to_uv(p0);
                        let uv1 = frame.to_uv(p1);
                        if (uv1 - uv0).length() > 1e-4 {
                            dxf_lines.push((uv0, uv1));
                        }
                    }
                }
            }
        }

        let mut dxf = String::new();
        dxf.push_str("0\nSECTION\n2\nHEADER\n9\n$INSUNITS\n70\n4\n0\nENDSEC\n");
        dxf.push_str("0\nSECTION\n2\nENTITIES\n");
        for (uv0, uv1) in &dxf_lines {
            dxf.push_str(&format!(
                "0\nLINE\n8\n0\n10\n{:.6}\n20\n{:.6}\n30\n0.0\n11\n{:.6}\n21\n{:.6}\n31\n0.0\n",
                uv0.x, uv0.y, uv1.x, uv1.y
            ));
        }
        dxf.push_str("0\nENDSEC\n0\nEOF\n");

        if let Some(parent) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(path, dxf.as_bytes()).map_err(|e| e.to_string())?;
        Ok(dxf.len())
    }

    pub fn eval_preview(&mut self, preview_feature: Option<&FeatureNode>) -> (Option<BRepSceneMesh>, bool) {
        self.update_preview(preview_feature)
    }

    /// Hidden-line projection of the last rebuild's parts for a drawing view: the given
    /// parts, or every part when `part_ids` is empty. See [`drawing::project_shapes`].
    pub fn project_parts(
        &self,
        part_ids: &[PartId],
        direction: inventia_protocol::DrawingViewDirection,
    ) -> Result<drawing::ProjectedView, KernelError> {
        let shapes: Vec<&OcctShape> = self
            .cached_bodies
            .iter()
            .filter(|b| part_ids.is_empty() || part_ids.contains(&b.0))
            .map(|b| &b.3)
            .collect();
        drawing::project_shapes(&shapes, direction)
    }
}

impl CadKernel for OcctKernel {
    fn version(&self) -> String {
        occt_ffi::occt_version()
    }

    fn export_selected_step_file(&self, path: &str, part_ids: &[PartId]) -> Result<usize, String> {
        OcctKernel::export_selected_step_file(self, path, part_ids)
    }

    fn export_faces_dxf_file(&self, path: &str, face_ids: &[FaceId]) -> Result<usize, String> {
        OcctKernel::export_faces_dxf_file(self, path, face_ids)
    }

    fn rebuild(
        &mut self,
        features: &mut [FeatureNode],
        preview_feature: Option<&FeatureNode>,
        rollback_before: Option<FeatureId>,
        overrides: &PartOverrides,
    ) -> Result<KernelRebuildOutput, KernelError> {
        self.rebuild_with_vars(features, preview_feature, rollback_before, overrides, &[])
    }

    fn rebuild_with_vars(
        &mut self,
        features: &mut [FeatureNode],
        preview_feature: Option<&FeatureNode>,
        rollback_before: Option<FeatureId>,
        overrides: &PartOverrides,
        variables: &[inventia_math::StudioVariable],
    ) -> Result<KernelRebuildOutput, KernelError> {
        let mut memo = std::mem::take(&mut self.memo);
        let ids = self.part_ids.clone();
        let out = memo.during(|| self.replay_features(features, preview_feature, rollback_before, overrides, variables));
        self.memo = memo;
        if out.is_err() {
            // The replay may have stopped half way.
            self.part_ids = ids;
        }
        out
    }

    fn update_preview(&mut self, preview_feature: Option<&FeatureNode>) -> (Option<BRepSceneMesh>, bool) {
        preview::evaluate_preview_feature(
            &self.cached_bodies,
            &self.cached_sketches,
            &self.cached_plane_frames,
            preview_feature,
        )
    }

    fn export_step(&self, path: &Path) -> Result<(), KernelError> {
        if self.cached_bodies.is_empty() {
            return Err(KernelError::EmptyScene);
        }
        // Every part (hidden ones too), each one STEP product with its metadata.
        occt_ffi::export_parts_to_step(&self.step_parts(|_, _| true), path)
    }
}

impl OcctKernel {
    /// Evaluates every feature in order (cheap for what did not change, see [`memo`]).
    fn replay_features(
        &mut self,
        features: &mut [FeatureNode],
        preview_feature: Option<&FeatureNode>,
        rollback_before: Option<FeatureId>,
        overrides: &PartOverrides,
        variables: &[inventia_math::StudioVariable],
    ) -> Result<KernelRebuildOutput, KernelError> {
        let t_start = Instant::now();
        let mut sketch_solve_ms = 0.0;
        let mut boolean_solid_ms = 0.0;
        let mut feature_timings = Vec::new();

        let var_pairs: Vec<(String, f64)> = variables
            .iter()
            .map(|v| (v.name.clone(), v.value_mm))
            .collect();

        let update_planar_face_origin = |frame: &mut PlaneFrame3, bodies: &[(PartId, String, [f32; 4], OcctShape)], source_face_id: Option<FaceId>| {
            if let Some(target_fid) = source_face_id {
                for (pid, _, _, shape) in bodies {
                    if let Ok(mesh) = shape.tessellate_shared(0.2, 0.5) {
                        for f in &mesh.faces {
                            if solid_ops::stamped_face_id(f.face_id, *pid) == target_fid
                                && let FaceSurfaceKind::Plane { origin, normal: _ } = f.kind {
                                    let proj = (origin - frame.origin).dot(frame.normal);
                                    frame.origin += frame.normal * proj;
                                    return;
                                }
                        }
                    }
                }
            }

            let mut best_drift = f64::MAX;
            let mut best_proj = 0.0;
            for (_, _, _, shape) in bodies {
                if let Ok(mesh) = shape.tessellate_shared(0.2, 0.5) {
                    for f in &mesh.faces {
                        if let FaceSurfaceKind::Plane { origin, normal } = f.kind
                            && normal.dot(frame.normal) > 0.99
                        {
                            let diff = origin - frame.origin;
                            let proj = diff.dot(frame.normal);
                            let lateral = (diff - frame.normal * proj).length();
                            if lateral < best_drift {
                                best_drift = lateral;
                                best_proj = proj;
                            }
                        }
                    }
                }
            }
            if best_drift < f64::MAX {
                frame.origin += frame.normal * best_proj;
            }
        };

        // Hidden parts still take part in "Merge with all bodies"; see `apply_solid_feature`.
        let is_hidden = |pid: PartId| overrides.visibility.get(&pid) == Some(&false);
        let mut plane_frames: HashMap<FeatureId, PlaneFrame3> = HashMap::new();
        let mut sketch_cache: HashMap<FeatureId, SketchData> = HashMap::new();
        let mut bodies: Vec<(PartId, String, [f32; 4], OcctShape)> = Vec::new();
        // STEP solids, already stamped with their part id (shared with the global STEP cache).
        let mut pre_computed_step_parts: HashMap<PartId, (SharedMesh, PartMassProps)> = HashMap::new();
        let mut part_ids = std::mem::take(&mut self.part_ids);
        // Part metadata assigned by custom scripts to the parts they created.
        let mut script_part_meta: HashMap<PartId, script_ops::ScriptPartMeta> = HashMap::new();
        let mut rolled_back = false;
        // Features are evaluated strictly in order: a failing feature is skipped (its input bodies
        // pass through unchanged) and recorded here, so it never blocks earlier features from
        // updating nor later independent features from building.
        let mut feature_errors: Vec<(FeatureId, String, KernelError)> = Vec::new();

        for idx in 0..features.len() {
            let node_id = features[idx].id();
            let node_name = features[idx].name().to_string();

            if let Some(stop_id) = rollback_before
                && node_id == stop_id
            {
                rolled_back = true;
            }

            let node = &mut features[idx];
            let t_feat = Instant::now();
            part_ids.begin(node_id);
            match node {
                FeatureNode::Plane(plane) => {
                    if !rolled_back {
                        if let Some(expr) = &plane.offset_expr
                            && !expr.trim().is_empty()
                                && let Ok(v) = inventia_math::eval_cad_expression(expr, &var_pairs, false) {
                                    plane.offset_mm = v;
                                }
                        if let SketchPlaneRef::CustomPlane { plane_id, frame } = &mut plane.base {
                            if let Some(&f) = plane_frames.get(plane_id) {
                                *frame = f;
                            }
                        } else if let SketchPlaneRef::PlanarFace { source_face_id, frame } = &mut plane.base {
                            update_planar_face_origin(frame, &bodies, Some(*source_face_id));
                        }
                        plane.recompute_frame();
                    }
                    plane_frames.insert(plane.id, plane.frame);
                }
                FeatureNode::Sketch(sketch) => {
                    let mut imprinted: Option<(Vec<DVec2>, Vec<SketchCurve>)> = None;
                    if !rolled_back {
                        // 1. Update sketch.plane frame if referencing upstream CustomPlane or PlanarFace
                        if let SketchPlaneRef::CustomPlane { plane_id, frame } = &mut sketch.plane {
                            if let Some(&f) = plane_frames.get(plane_id) {
                                *frame = f;
                            }
                        } else if let SketchPlaneRef::PlanarFace { source_face_id, frame } = &mut sketch.plane {
                            update_planar_face_origin(frame, &bodies, Some(*source_face_id));
                        }

                        // Gather live (upstream-only) part meshes, but only when something needs them:
                        // tessellating every body for every sketch is expensive.
                        let needs_meshes = sketch_loops::bindings_need_part_meshes(sketch)
                            || (sketch.imprint_face() && matches!(sketch.plane, SketchPlaneRef::PlanarFace { .. }));
                        let live_part_meshes: Vec<(PartId, BRepSceneMesh)> = if needs_meshes {
                            bodies
                                .iter()
                                .filter_map(|(pid, _, _, shape)| {
                                    if let Some((mesh, _)) = pre_computed_step_parts.get(pid) {
                                        let mut m: BRepSceneMesh = (**mesh).clone();
                                        solid_ops::stamp_part_id_on_mesh(&mut m, *pid);
                                        Some((*pid, m))
                                    } else if let Ok(mut mesh) = shape.tessellate(0.15, 0.25) {
                                        solid_ops::stamp_part_id_on_mesh(&mut mesh, *pid);
                                        Some((*pid, mesh))
                                    } else {
                                        None
                                    }
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };

                        // 2. Re-project external references from upstream geometry only (bodies,
                        //    sketches and planes built so far). Unresolvable sources are flagged
                        //    dangling and keep their last-known geometry.
                        let pre_ref_state = (sketch.points.clone(), sketch.curves.clone());
                        let mut refs_moved = false;
                        if !sketch.external_bindings.is_empty() {
                            let refresh_ctx = sketch_loops::RefRefreshContext {
                                dst_frame: sketch.plane.frame(),
                                sketch_cache: &sketch_cache,
                                plane_frames: &plane_frames,
                                part_meshes: &live_part_meshes,
                                last_parts: &self.last_parts,
                            };
                            refs_moved = sketch_loops::refresh_external_bindings(sketch, &refresh_ctx);
                        }

                        // 3. Evaluate expressions on dimension constraints
                        let mut has_dim_expr = false;
                        for c in &mut sketch.constraints {
                            if let SketchConstraint::Dimension { value_mm, expression: Some(expr), kind, .. } = c
                                && !expr.trim().is_empty() {
                                    let is_angle = matches!(kind, DimensionKind::Angle { .. });
                                    if let Ok(eval_val) = inventia_math::eval_cad_expression(expr, &var_pairs, is_angle)
                                        && (*value_mm - eval_val).abs() > 1e-6
                                    {
                                        *value_mm = eval_val;
                                        has_dim_expr = true;
                                    }
                                }
                        }

                        // 4. Recompute loops (only solve constraints if expressions or external bindings changed!)
                        let has_external_bindings = !sketch.external_bindings.is_empty();
                        if (has_dim_expr || has_external_bindings)
                            && (!sketch.constraints.is_empty() || sketch.curves.iter().any(|c| matches!(c, SketchCurve::Arc { .. })))
                        {
                            if refs_moved {
                                // Keep dependent geometry on the same side of moved references.
                                inventia_math::sketch_solver::solve_sketch_after_reference_update(
                                    &mut sketch.points,
                                    &mut sketch.curves,
                                    &sketch.constraints,
                                    &pre_ref_state.0,
                                    &pre_ref_state.1,
                                    80,
                                );
                            } else {
                                inventia_math::solve_sketch_constraints(&mut sketch.points, &mut sketch.curves, &sketch.constraints, 80);
                            }
                        }
                        // Loops and regions of an unchanged sketch are still right.
                        if self.solved_sketches.get(&sketch.id) != Some(&*sketch) {
                            sketch.recompute_loops();
                        }

                        // 5. Planar Face Imprinting (when sketch.imprint_face() is enabled)
                        if sketch.imprint_face()
                            && let SketchPlaneRef::PlanarFace { source_face_id, frame } = &sketch.plane
                        {
                                let mut host_edges = Vec::new();
                                for (_pid, mesh) in &live_part_meshes {
                                    let has_face = mesh.faces.iter().any(|f| {
                                        if f.face_id == *source_face_id {
                                            true
                                        } else if let FaceSurfaceKind::Plane { origin, normal } = f.kind {
                                            normal.dot(frame.normal) > 0.995 && (origin - frame.origin).dot(frame.normal).abs() < 0.15
                                        } else {
                                            false
                                        }
                                    });
                                    if has_face {
                                        for edge in &mesh.edges {
                                            if edge.points_mm.len() >= 2 {
                                                let all_on_plane = edge.points_mm.iter().all(|pt| {
                                                    let p = DVec3::new(pt[0] as f64, pt[1] as f64, pt[2] as f64);
                                                    (p - frame.origin).dot(frame.normal).abs() < 0.15
                                                });
                                                if all_on_plane {
                                                    host_edges.push(edge.clone());
                                                }
                                            }
                                        }
                                    }
                                }

                                if !host_edges.is_empty() {
                                    let mut combined_pts = sketch.points.clone();
                                    let mut combined_curves = sketch.curves.clone();
                                    let mut curve_id_alloc = sketch.next_curve_id();
                                    for edge in &host_edges {
                                        sketch_loops::imprint_edge(
                                            &mut combined_pts,
                                            &mut combined_curves,
                                            &mut curve_id_alloc,
                                            &edge.points_mm,
                                            frame,
                                        );
                                    }

                                    let (classified, regions) = inventia_math::extract_sketch_regions_full(
                                        &combined_pts,
                                        &combined_curves,
                                        &sketch.construction_curves,
                                        &sketch.constraints,
                                    );

                                    if !regions.is_empty() {
                                        sketch.closed_loops = classified.loops_ccw;
                                        sketch.regions = regions;
                                        // The exact imprinted curves live only in the evaluated
                                        // (cached) sketch that solid features build wires from;
                                        // the stored feature keeps just the user's own geometry.
                                        imprinted = Some((combined_pts, combined_curves));
                                    }
                                }
                            }
                        }

                    let mut evaluated = sketch.clone();
                    if let Some((pts, curves)) = imprinted {
                        // Imprinted curves only shape the selectable regions: the whole-sketch
                        // profile (extrude with no region picked) stays the user's own geometry.
                        let own_ids: Vec<u32> = evaluated.curves.iter().map(SketchCurve::id).collect();
                        evaluated
                            .construction_curves
                            .extend(curves.iter().map(SketchCurve::id).filter(|id| !own_ids.contains(id)));
                        evaluated.points = pts;
                        evaluated.curves = curves;
                    }
                    sketch_cache.insert(sketch.id, evaluated);
                    sketch_solve_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                }
                _ if rolled_back => {
                    // Do not execute solid features when rolled back!
                }
                FeatureNode::Extrude(ext) => {
                    if let Some(expr) = &ext.depth_expr
                        && !expr.trim().is_empty()
                            && let Ok(v) = inventia_math::eval_cad_expression(expr, &var_pairs, false) {
                                ext.depth_mm = v;
                            }
                    if let Some(expr) = &ext.offset_expr
                        && !expr.trim().is_empty()
                            && let Ok(v) = inventia_math::eval_cad_expression(expr, &var_pairs, false) {
                                ext.offset_mm = v;
                            }
                    let backup_bodies = bodies.clone();
                    let res = (|| -> Result<(), KernelError> {
                        let tools = solid_ops::build_extrude_tool_shapes(ext, &sketch_cache, &bodies)?;
                        for tool in tools {
                            solid_ops::apply_solid_feature(
                                &mut bodies,
                                tool,
                                ext.mode,
                                &ext.target_parts,
                                ext.merge_all,
                                &is_hidden,
                                &mut part_ids,
                            )?;
                        }
                        Ok(())
                    })();
                    match res {
                        Ok(()) => {
                            if ext.mode != ExtrudeMode::New {
                                if ext.merge_all {
                                    pre_computed_step_parts.clear();
                                } else {
                                    for pid in &ext.target_parts {
                                        pre_computed_step_parts.remove(pid);
                                    }
                                }
                            }
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
                FeatureNode::Revolve(rev) => {
                    let backup_bodies = bodies.clone();
                    let res = (|| -> Result<(), KernelError> {
                        let tools = solid_ops::build_multi_sketch_revolve_shapes(rev, &sketch_cache)?;
                        for tool in tools {
                            solid_ops::apply_solid_feature(
                                &mut bodies,
                                tool,
                                rev.mode,
                                &rev.target_parts,
                                rev.merge_all,
                                &is_hidden,
                                &mut part_ids,
                            )?;
                        }
                        Ok(())
                    })();
                    match res {
                        Ok(()) => {
                            if rev.mode != ExtrudeMode::New {
                                if rev.merge_all {
                                    pre_computed_step_parts.clear();
                                } else {
                                    for pid in &rev.target_parts {
                                        pre_computed_step_parts.remove(pid);
                                    }
                                }
                            }
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
                FeatureNode::Fillet(fillet) => {
                    let backup_bodies = bodies.clone();
                    match solid_ops::apply_fillet_feature(&mut bodies, fillet) {
                        Ok(skipped) => {
                            // Built, but not on every edge: keep it and say so.
                            feature_errors.extend(skipped.map(|e| (node_id, node_name.clone(), e)));
                            for e in &fillet.edges {
                                pre_computed_step_parts.remove(&e.part_id);
                            }
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
                FeatureNode::Chamfer(chamfer) => {
                    let backup_bodies = bodies.clone();
                    match solid_ops::apply_chamfer_feature(&mut bodies, chamfer) {
                        Ok(skipped) => {
                            // Built, but not on every edge: keep it and say so.
                            feature_errors.extend(skipped.map(|e| (node_id, node_name.clone(), e)));
                            for e in &chamfer.edges {
                                pre_computed_step_parts.remove(&e.part_id);
                            }
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
                FeatureNode::Mirror(mirror) => {
                    let backup_bodies = bodies.clone();
                    match solid_ops::apply_mirror_feature(&mut bodies, mirror, &plane_frames, &mut part_ids) {
                        Ok(()) => {
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
                FeatureNode::Boolean(bool_data) => {
                    let backup_bodies = bodies.clone();
                    match solid_ops::apply_boolean_feature(&mut bodies, bool_data, &mut part_ids) {
                        Ok(()) => {
                            for pid in &bool_data.targets {
                                pre_computed_step_parts.remove(pid);
                            }
                            for tid in &bool_data.tools {
                                pre_computed_step_parts.remove(tid);
                            }
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
                FeatureNode::Sweep(sweep) => {
                    let backup_bodies = bodies.clone();
                    let res = (|| -> Result<(), KernelError> {
                        let tools = solid_ops::build_sweep_tool_shapes(sweep, &sketch_cache, &bodies)?;
                        for tool in tools {
                            solid_ops::apply_solid_feature(
                                &mut bodies,
                                tool,
                                sweep.mode,
                                &sweep.target_parts,
                                sweep.merge_all,
                                &is_hidden,
                                &mut part_ids,
                            )?;
                        }
                        Ok(())
                    })();
                    match res {
                        Ok(()) => {
                            if sweep.mode != ExtrudeMode::New {
                                if sweep.merge_all {
                                    pre_computed_step_parts.clear();
                                } else {
                                    for pid in &sweep.target_parts {
                                        pre_computed_step_parts.remove(pid);
                                    }
                                }
                            }
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
                FeatureNode::Derived(_) => {}
                // Assembly-only display reference: never evaluated by the kernel.
                FeatureNode::AssemblySketch(_) => {}
                FeatureNode::ImportStep(imp) => {
                    if FILE_IMPORTS_DISABLED.load(std::sync::atomic::Ordering::Relaxed) {
                        return Err(KernelError::Occt(format!(
                            "STEP import \"{}\": importing files by path is disabled on this server",
                            imp.name
                        )));
                    }
                    // Keyed by path + size + mtime: an edited file is re-imported, never served stale.
                    let cache_key = step_cache_key(&imp.path);
                    let mut cache_lock = global_step_cache().lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(cached) = cache_lock.get_mut(&cache_key) {
                        for s in cached.iter_mut() {
                            let part_id = part_ids.next();
                            bodies.push((part_id, s.name.clone(), s.color_rgba, s.shape.clone()));
                            let stamped = if s.stamped.0 == part_id {
                                s.stamped.1.clone()
                            } else {
                                let mut m: BRepSceneMesh = (*s.stamped.1).clone();
                                solid_ops::stamp_part_id_on_mesh(&mut m, part_id);
                                let m = SharedMesh::new(m);
                                s.stamped = (part_id, m.clone());
                                m
                            };
                            pre_computed_step_parts.insert(part_id, (stamped, s.mass_props));
                        }
                    } else {
                        drop(cache_lock);
                        let imported = OcctShape::import_step(Path::new(&imp.path))?;
                        let exploded = imported.explode_solids()?;
                        let solids = if exploded.is_empty() { vec![imported] } else { exploded };
                        let mut cached_solids = Vec::with_capacity(solids.len());
                        let use_adaptive = solids.len() > 8;
                        let base_stem = Path::new(&imp.path)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "Part".to_string());
                        for (i, shape) in solids.into_iter().enumerate() {
                            let part_id = part_ids.next();
                            let color_rgba = solid_ops::PART_COLORS[((part_id - 1) as usize) % solid_ops::PART_COLORS.len()];
                            let name = if i == 0 {
                                base_stem.clone()
                            } else {
                                format!("{base_stem} ({})", i + 1)
                            };
                            let mesh = if use_adaptive {
                                shape.tessellate_adaptive(1).or_else(|_| shape.tessellate(self.linear_deflection_mm, self.angular_deflection_rad))?
                            } else {
                                shape.tessellate(self.linear_deflection_mm, self.angular_deflection_rad)?
                            };
                            let mass_props = shape.compute_mass_props().unwrap_or_default();
                            let mut stamped_mesh = mesh;
                            solid_ops::stamp_part_id_on_mesh(&mut stamped_mesh, part_id);
                            let stamped_mesh = SharedMesh::new(stamped_mesh);
                            cached_solids.push(CachedStepSolid {
                                name: name.clone(),
                                color_rgba,
                                shape: shape.clone(),
                                stamped: (part_id, stamped_mesh.clone()),
                                mass_props,
                            });
                            bodies.push((part_id, name, color_rgba, shape));
                            pre_computed_step_parts.insert(part_id, (stamped_mesh, mass_props));
                        }
                        let mut cache_lock = global_step_cache().lock().unwrap_or_else(|p| p.into_inner());
                        // Bounded: drop stale versions of this path, and everything when full.
                        let prefix = format!("{}|", imp.path);
                        cache_lock.retain(|k, _| !k.starts_with(&prefix));
                        if cache_lock.len() >= STEP_CACHE_MAX_FILES {
                            cache_lock.clear();
                        }
                        cache_lock.insert(cache_key, cached_solids);
                    }
                    boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                }
                FeatureNode::CustomScript(fs) => {
                    let backup_bodies = bodies.clone();
                    let res: Result<(), KernelError> = (|| {
                        let tools = script_bodies(&mut self.script_runs, fs, &plane_frames)?;
                        for tool in tools {
                            // Script metadata names/colors the parts this feature creates; tools
                            // merged into or cut from existing parts leave those parts unchanged.
                            let all_new = fs.mode == ExtrudeMode::New || (fs.mode == ExtrudeMode::Add && bodies.is_empty());
                            let already = part_ids.made().len();
                            solid_ops::apply_solid_feature(
                                &mut bodies,
                                tool.shape,
                                fs.mode,
                                &fs.target_parts,
                                fs.merge_all,
                                &is_hidden,
                                &mut part_ids,
                            )?;
                            if all_new {
                                let mut k = 0;
                                for body in bodies.iter_mut().filter(|b| part_ids.made()[already..].contains(&b.0)) {
                                    k += 1;
                                    if let Some(n) = &tool.meta.name {
                                        body.1 = if k == 1 { n.clone() } else { format!("{n} ({k})") };
                                    }
                                    if let Some(c) = tool.meta.color_rgba {
                                        body.2 = c;
                                    }
                                    script_part_meta.insert(body.0, tool.meta.clone());
                                }
                            }
                        }
                        Ok(())
                    })();
                    match res {
                        Ok(()) => {
                            if fs.mode != ExtrudeMode::New {
                                if fs.merge_all {
                                    pre_computed_step_parts.clear();
                                } else {
                                    for pid in &fs.target_parts {
                                        pre_computed_step_parts.remove(pid);
                                    }
                                }
                            }
                            boolean_solid_ms += t_feat.elapsed().as_secs_f64() * 1000.0;
                        }
                        Err(e) => {
                            bodies = backup_bodies;
                            script_part_meta.retain(|pid, _| !part_ids.made().contains(pid));
                            feature_errors.push((node_id, node_name.clone(), e));
                        }
                    }
                }
            }
            feature_timings.push(StageMetric {
                name: node.name().to_string(),
                duration_ms: t_feat.elapsed().as_secs_f64() * 1000.0,
            });
        }

        self.part_ids = part_ids;
        self.script_runs.retain(|id, _| features.iter().any(|f| f.id() == *id));
        self.solved_sketches = features.iter().filter_map(|f| if let FeatureNode::Sketch(s) = f { Some((s.id, s.clone())) } else { None }).collect();

        if bodies.is_empty() && !feature_errors.is_empty() {
            // Nothing was built at all: report the first failure, and drop the previous rebuild's
            // bodies so no stale geometry is served for a document that now has none.
            self.cached_bodies.clear();
            self.last_parts.clear();
            self.cached_sketches = sketch_cache;
            self.cached_plane_frames = plane_frames;
            return Err(feature_errors.swap_remove(0).2);
        }

        let has_step = features.iter().any(|f| matches!(f, FeatureNode::ImportStep(_)));
        let use_adaptive = bodies.len() > 8 || has_step;

        let t_tess_start = Instant::now();
        let mut parts = Vec::with_capacity(bodies.len());
        let mut combined_scene = BRepSceneMesh::default();
        let mut combined_bounds = Aabb3::EMPTY;
        let mut new_cached_bodies = Vec::with_capacity(bodies.len());

        let detail = if !use_adaptive { 0 } else if bodies.len() > 20 { 2 } else { 1 };
        let part_meshes = std::mem::take(&mut self.part_meshes);

        for (part_id, name, default_color, shape) in &bodies {
            let visible = *overrides.visibility.get(part_id).unwrap_or(&true);
            let color_rgba = *overrides.colors.get(part_id).unwrap_or(default_color);
            let script_meta = script_part_meta.get(part_id);
            // Override > script material > none.
            let material = overrides.materials.get(part_id)
                .or_else(|| script_meta.and_then(|m| m.material.as_ref()))
                .cloned();
            let transparent = script_meta.and_then(|m| m.transparent).unwrap_or(false);
            let (mesh, mass_props) = if let Some((cached_mesh, cached_props)) = pre_computed_step_parts.remove(part_id) {
                (cached_mesh, cached_props)
            } else if let Some(known) = part_meshes.get(&(shape.tag(), *part_id, detail)) {
                known.clone()
            } else {
                let mass_props = shape.compute_mass_props().unwrap_or_default();
                let mut mesh = if use_adaptive {
                    shape.tessellate_adaptive(bodies.len())?
                } else {
                    shape.tessellate(self.linear_deflection_mm, self.angular_deflection_rad)?
                };
                solid_ops::stamp_part_id_on_mesh(&mut mesh, *part_id);
                (SharedMesh::new(mesh), mass_props)
            };

            self.part_meshes.insert((shape.tag(), *part_id, detail), (mesh.clone(), mass_props));

            // `combined_scene` is bounds-only: the merged all-parts mesh was never sent to
            // clients (they draw per-part meshes), so it is no longer built.
            if visible && let Some(b) = mesh.bounds {
                combined_bounds.include(b.min);
                combined_bounds.include(b.max);
            }

            let mut part_body = PartBody {
                part_id: *part_id,
                name: name.clone(),
                color_rgba,
                visible,
                mesh: mesh.clone(),
                material,
                mass_props,
                transparent,
                mate_references: Vec::new(),
            };
            solid_ops::generate_deterministic_mate_references(&mut part_body);

            parts.push(part_body);

            new_cached_bodies.push((*part_id, name.clone(), color_rgba, shape.clone(), mesh));
        }

        if combined_bounds.is_valid() {
            combined_scene.bounds = Some(combined_bounds);
        }

        let tessellate_ms = t_tess_start.elapsed().as_secs_f64() * 1000.0;
        let total_ms = t_start.elapsed().as_secs_f64() * 1000.0;

        self.cached_bodies = new_cached_bodies;
        self.cached_sketches = sketch_cache;
        self.cached_plane_frames = plane_frames;
        self.last_parts = parts.clone();

        let (preview_mesh, preview_is_cut) = self.update_preview(preview_feature);

        let metrics = RebuildMetrics {
            total_ms,
            sketch_solve_ms,
            boolean_solid_ms,
            tessellate_ms,
            feature_timings,
        };

        Ok(KernelRebuildOutput {
            parts,
            combined_scene,
            preview_mesh,
            preview_is_cut,
            metrics,
            feature_errors: feature_errors
                .into_iter()
                .map(|(id, name, e)| FeatureError { feature_id: id, message: format!("{name}: {e}") })
                .collect(),
        })
    }
}

/// Bodies of a script feature; the script runs again only when it, its parameters or its plane
/// changed.
fn script_bodies(
    runs: &mut HashMap<FeatureId, (inventia_protocol::CustomScriptData, PlaneFrame3, Vec<script_ops::ScriptBody>)>,
    fs: &inventia_protocol::CustomScriptData,
    plane_frames: &HashMap<FeatureId, PlaneFrame3>,
) -> Result<Vec<script_ops::ScriptBody>, KernelError> {
    let frame = solid_ops::script_frame(fs, plane_frames);
    if let Some((of, at, bodies)) = runs.get(&fs.id)
        && (&of.script_py, &of.param_values, at) == (&fs.script_py, &fs.param_values, &frame)
    {
        return Ok(bodies.clone());
    }
    let bodies = script_ops::build_bodies(fs, frame)?;
    runs.insert(fs.id, (fs.clone(), frame, bodies.clone()));
    Ok(bodies)
}

#[cfg(test)]
mod tests {
    use super::*;
    use inventia_math::Vec3;
    use inventia_protocol::{ExternalRefBinding, ExternalRefSource};

    #[test]
    fn test_map_aabb_coord_scaling() {
        let old_b = Aabb3 { min: Vec3::new(0.0, 0.0, 0.0), max: Vec3::new(50.0, 50.0, 10.0) };
        let new_b = Aabb3 { min: Vec3::new(0.0, 0.0, 0.0), max: Vec3::new(100.0, 80.0, 20.0) };

        let old_mesh = BRepSceneMesh { bounds: Some(old_b), ..Default::default() };
        let old_part = PartBody {
            part_id: 1,
            name: "Part 1".into(),
            color_rgba: [0.8, 0.8, 0.8, 1.0],
            visible: true,
            mesh: old_mesh.into(),
            material: None,
            mass_props: PartMassProps::default(),
            transparent: false,
            mate_references: Vec::new(),
        };

        let live_mesh = BRepSceneMesh { bounds: Some(new_b), ..Default::default() };

        let old_pos = DVec3::new(50.0, 25.0, 10.0);
        let mapped = sketch_loops::expected_position(old_pos, 1, &[old_part], &live_mesh);

        assert!((mapped.x - 100.0).abs() < 1e-4, "Expected x ~ 100.0, got {}", mapped.x);
        assert!((mapped.y - 40.0).abs() < 1e-4, "Expected y ~ 40.0, got {}", mapped.y);
        assert!((mapped.z - 20.0).abs() < 1e-4, "Expected z ~ 20.0, got {}", mapped.z);
    }

    fn box_features(width: f64) -> Vec<FeatureNode> {
        let mut s1 = SketchData::new(1, "Base".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
        s1.points = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(width, 0.0),
            DVec2::new(width, 30.0),
            DVec2::new(0.0, 30.0),
        ];
        s1.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
            SketchCurve::Line { id: 3, start_idx: 2, end_idx: 3 },
            SketchCurve::Line { id: 4, start_idx: 3, end_idx: 0 },
        ];
        s1.recompute_loops();
        let ext1 = inventia_protocol::ExtrudeData {
            id: 2,
            name: "Extrude 1".into(),
            sketch_id: 1,
            selected_regions: vec![inventia_protocol::RegionRef { sketch_id: 1, region_index: 0 }],
            selected_faces: Vec::new(),
            depth_mm: 20.0,
            symmetric: false,
            mode: ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
            offset_mm: 0.0,
            depth_expr: None,
            offset_expr: None,
        };
        vec![FeatureNode::Sketch(s1), FeatureNode::Extrude(ext1)]
    }

    /// Sketch on Top with a projected reference of the box's top edge at x = width (a vertical
    /// edge in UV), and a user line kept 10 mm to its right by parallel + distance constraints.
    fn referencing_sketch(edge: &inventia_protocol::EdgePolyline) -> SketchData {
        let p0 = DVec3::new(f64::from(edge.points_mm[0][0]), f64::from(edge.points_mm[0][1]), f64::from(edge.points_mm[0][2]));
        let last = edge.points_mm.last().unwrap();
        let p1 = DVec3::new(f64::from(last[0]), f64::from(last[1]), f64::from(last[2]));
        let mut s = SketchData::new(3, "Ref Sketch".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
        s.points = vec![
            DVec2::new(p0.x, p0.y),
            DVec2::new(p1.x, p1.y),
            DVec2::new(p0.x + 10.0, 5.0),
            DVec2::new(p0.x + 10.0, 25.0),
        ];
        s.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 2, end_idx: 3 },
        ];
        s.construction_curves = vec![1];
        s.constraints = vec![
            SketchConstraint::FixCurve { curve_id: 1 },
            SketchConstraint::Parallel { curve_a: 1, curve_b: 2 },
            SketchConstraint::Dimension {
                id: 1,
                kind: DimensionKind::LineLineDistance { line_a: 1, line_b: 2 },
                value_mm: 10.0,
                label_pos_uv: DVec2::ZERO,
                driven: false,
                tolerance: None,
                expression: None,
            },
        ];
        s.external_bindings = vec![ExternalRefBinding {
            source: ExternalRefSource::PartEdge { part_id: 1, edge_id: edge.edge_id, p0_mm: p0.to_array(), p1_mm: p1.to_array() },
            local_pt_indices: vec![0, 1],
            local_curve_id: Some(1),
            dangling: false,
        }];
        s.recompute_loops();
        s
    }

    #[test]
    fn test_projected_reference_follows_upstream_change_and_sketch_resolves() {
        let mut kernel = OcctKernel::default();
        let mut features = box_features(40.0);
        let snap = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("first build");
        // Top-face edge along +Y at x = 40.
        let edge = snap.parts[0]
            .mesh
            .edges
            .iter()
            .find(|e| {
                e.points_mm.len() >= 2
                    && e.points_mm.iter().all(|p| (p[2] - 20.0).abs() < 0.01 && (p[0] - 40.0).abs() < 0.01)
            })
            .expect("top edge at x=40")
            .clone();
        features.push(FeatureNode::Sketch(referencing_sketch(&edge)));
        kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("build with reference");

        // Upstream change: box grows to 70 mm wide.
        if let FeatureNode::Sketch(sk) = &mut features[0] {
            sk.points[1].x = 70.0;
            sk.points[2].x = 70.0;
            sk.recompute_loops();
        }
        kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("rebuild after upstream change");

        let FeatureNode::Sketch(sk) = &features[2] else { panic!("reference sketch") };
        assert!(!sk.external_bindings[0].dangling, "edge still exists upstream");
        assert!((sk.points[0].x - 70.0).abs() < 1e-3 && (sk.points[1].x - 70.0).abs() < 1e-3, "reference must follow the edge: {:?}", sk.points);
        assert!((sk.points[2].x - 80.0).abs() < 1e-3 && (sk.points[3].x - 80.0).abs() < 1e-3, "dependent geometry must re-solve: {:?}", sk.points);
        assert!(sk.regions.is_empty(), "reference curves never form profiles");
    }

    #[test]
    fn test_reference_to_missing_or_downstream_part_is_dangling_not_fatal() {
        let mut kernel = OcctKernel::default();
        let mut features = box_features(40.0);
        let snap = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("first build");
        let edge = snap.parts[0].mesh.edges.iter().find(|e| e.points_mm.len() >= 2).unwrap().clone();

        // The referencing sketch is placed BEFORE the extrude that creates the part: the part
        // is downstream of the sketch, so the reference must not resolve.
        let sk = referencing_sketch(&edge);
        let before = sk.points.clone();
        features.insert(1, FeatureNode::Sketch(sk));
        kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("rebuild must not fail");
        let FeatureNode::Sketch(sk) = &features[1] else { panic!() };
        assert!(sk.external_bindings[0].dangling, "downstream source must be flagged dangling");
        assert_eq!(sk.points[0], before[0], "dangling reference keeps last-known geometry");
        assert_eq!(sk.points[1], before[1]);
        assert_eq!(sk.dangling_reference_count(), 1);
    }

    #[test]
    fn test_dynamic_reprojection_edge_exceeds_25mm_delta() {
        let mut kernel = OcctKernel::default();

        let mut s1 = SketchData::new(1, "Base".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
        s1.points = vec![
            DVec2::new(0.0, 0.0),
            DVec2::new(40.0, 0.0),
            DVec2::new(40.0, 30.0),
            DVec2::new(0.0, 30.0),
        ];
        s1.curves = vec![
            SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 },
            SketchCurve::Line { id: 2, start_idx: 1, end_idx: 2 },
            SketchCurve::Line { id: 3, start_idx: 2, end_idx: 3 },
            SketchCurve::Line { id: 4, start_idx: 3, end_idx: 0 },
        ];
        s1.recompute_loops();

        let ext1 = inventia_protocol::ExtrudeData {
            id: 2,
            name: "Extrude 1".into(),
            sketch_id: 1,
            selected_regions: vec![inventia_protocol::RegionRef { sketch_id: 1, region_index: 0 }],
            selected_faces: Vec::new(),
            depth_mm: 20.0,
            symmetric: false,
            mode: ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
            offset_mm: 0.0,
            depth_expr: None,
            offset_expr: None,
        };

        let mut features1 = vec![FeatureNode::Sketch(s1.clone()), FeatureNode::Extrude(ext1.clone())];
        let snap1 = kernel.rebuild(&mut features1, None, None, &PartOverrides::default()).expect("First build");
        assert_eq!(snap1.parts.len(), 1);

        let edge = snap1.parts[0].mesh.edges.iter().find(|e| {
            e.points_mm.iter().all(|p| (p[2] - 20.0).abs() < 0.5)
        }).expect("Edge on top face").clone();

        let p0_3d = [edge.points_mm[0][0] as f64, edge.points_mm[0][1] as f64, edge.points_mm[0][2] as f64];
        let p1_3d = [edge.points_mm.last().unwrap()[0] as f64, edge.points_mm.last().unwrap()[1] as f64, edge.points_mm.last().unwrap()[2] as f64];

        let mut s2 = SketchData::new(3, "Top Sketch".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
        s2.points = vec![DVec2::new(p0_3d[0], p0_3d[1]), DVec2::new(p1_3d[0], p1_3d[1])];
        s2.curves = vec![SketchCurve::Line { id: 1, start_idx: 0, end_idx: 1 }];
        s2.external_bindings = vec![ExternalRefBinding {
            source: ExternalRefSource::PartEdge {
                part_id: 1,
                edge_id: edge.edge_id,
                p0_mm: p0_3d,
                p1_mm: p1_3d,
            },
            local_pt_indices: vec![0, 1],
            local_curve_id: Some(1),
            dangling: false,
        }];
        s2.recompute_loops();

        // Expand X dimensions by 60mm (> 25mm distance cap)
        if let FeatureNode::Sketch(sk) = &mut features1[0] {
            sk.points[1].x += 60.0;
            sk.points[2].x += 60.0;
            sk.recompute_loops();
        }
        features1.push(FeatureNode::Sketch(s2));

        let snap2 = kernel.rebuild(&mut features1, None, None, &PartOverrides::default()).expect("Rebuild with 60mm delta");
        assert_eq!(snap2.parts.len(), 1);

        if let FeatureNode::Sketch(sk2) = &features1[2] {
            if let ExternalRefSource::PartEdge { p0_mm, p1_mm, .. } = &sk2.external_bindings[0].source {
                let p0 = DVec3::from_array(*p0_mm);
                let p1 = DVec3::from_array(*p1_mm);
                let len = (p1 - p0).length();
                assert!(len > 25.0, "Expected edge length to follow updated geometry, got length = {len}");
            } else {
                panic!("Expected PartEdge external binding");
            }
        }
    }

    #[test]
    fn test_deterministic_mate_references_and_length_variation() {
        let mut kernel = OcctKernel::default();

        // Build a cylinder (circle sketch extruded to 20mm)
        let mut s1 = SketchData::new(1, "Circle".into(), SketchPlaneRef::Datum(inventia_math::DatumPlane::Top));
        s1.points = vec![DVec2::new(0.0, 0.0)];
        s1.curves = vec![SketchCurve::Circle { id: 1, center_idx: 0, radius_mm: 10.0 }];
        s1.recompute_loops();

        let ext1 = inventia_protocol::ExtrudeData {
            id: 2,
            name: "Extrude Standoff".into(),
            sketch_id: 1,
            selected_regions: vec![inventia_protocol::RegionRef { sketch_id: 1, region_index: 0 }],
            selected_faces: Vec::new(),
            depth_mm: 20.0,
            symmetric: false,
            mode: ExtrudeMode::New,
            target_parts: Vec::new(),
            merge_all: true,
            offset_mm: 0.0,
            depth_expr: None,
            offset_expr: None,
        };

        let mut features = vec![FeatureNode::Sketch(s1.clone()), FeatureNode::Extrude(ext1.clone())];
        let snap1 = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("First build 20mm");
        assert_eq!(snap1.parts.len(), 1);
        let part1 = &snap1.parts[0];

        // Should have autogenerated mate references
        assert!(!part1.mate_references.is_empty(), "Expected autogenerated mate references");

        // Find top connector (at z = 20) and bottom (at z = 0)
        let top_conn1 = part1.mate_references.iter().find(|c| (c.frame.origin_local_mm[2] - 20.0).abs() < 1e-3).expect("Top connector at 20mm");
        let bot_conn1 = part1.mate_references.iter().find(|c| c.frame.origin_local_mm[2].abs() < 1e-3).expect("Bottom connector at 0mm");
        let top_id = top_conn1.id;
        let bot_id = bot_conn1.id;

        // Change extrusion depth to 35mm
        if let FeatureNode::Extrude(ref mut ext) = features[1] {
            ext.depth_mm = 35.0;
        }

        let snap2 = kernel.rebuild(&mut features, None, None, &PartOverrides::default()).expect("Rebuild 35mm");
        let part2 = &snap2.parts[0];

        // Find the connectors with the exact same IDs
        let top_conn2 = part2.mate_references.iter().find(|c| c.id == top_id).expect("Top connector preserved id");
        let bot_conn2 = part2.mate_references.iter().find(|c| c.id == bot_id).expect("Bottom connector preserved id");

        // Top connector origin should now be at z = 35mm!
        assert!((top_conn2.frame.origin_local_mm[2] - 35.0).abs() < 1e-3, "Top connector moved to 35mm, got {}", top_conn2.frame.origin_local_mm[2]);
        // Bottom connector origin stays at z = 0mm!
        assert!(bot_conn2.frame.origin_local_mm[2].abs() < 1e-3, "Bottom connector stayed at 0mm");
    }
}
