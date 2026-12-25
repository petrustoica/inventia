#![forbid(unsafe_code)]
//! Simulation tabs: the data model of a linear static FEA study and its results.
//! Data only: meshing / solving is `inventia-fea`'s job, running a study the node's, result
//! display the renderer's, the study editor the client's.
//!
//! A study lives in its own tab ([`crate::StudioTabKind::Simulation`]) and points at one Part
//! Studio or Assembly tab ([`SimulationSource`]). Why a tab and not a study inside the source
//! tab: results are heavy runtime data that must not ride along every modelling snapshot or
//! undo step, one model can have several studies (load cases) side by side, and the setup
//! edits stay out of the modelling history. Same pattern as Drawing tabs.
//!
//! Units: length mm, force N, stress / pressure / modulus MPa (= N/mm^2), density g/cm^3
//! (same as `PartBody::material`; [`SimMaterial::density_t_mm3`] gives the consistent
//! mm-N-MPa value), acceleration mm/s^2. Directions and displacements are in the coordinates of
//! the source tab (Part Studio part space / assembly world), `+Z` up.
//!
//! Faces are referenced exactly like mate anchors (`MateAnchor { part_id, face_id }`): a
//! [`SimBodyRef`] plus the kernel [`FaceId`] of that body.
//!
//! Persisted: [`SimulationDef`] (`SavedStudioTab::simulation`, vault tab meta). Never
//! persisted: [`SimulationRun`] (status + results, recomputed by running the study).

use serde::{Deserialize, Serialize};

use crate::features::{FaceId, PartId};
use crate::scene::StudioTabId;

/// Standard gravity, mm/s^2.
pub const STANDARD_GRAVITY_MM_S2: f64 = 9_806.65;

/// The model a study analyses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SimulationSource {
    /// Parts of a Part Studio tab (bodies are [`SimBodyRef::Part`]).
    PartStudio { tab_id: StudioTabId },
    /// Instances of an Assembly tab at their solved poses (bodies are
    /// [`SimBodyRef::Instance`]).
    Assembly { tab_id: StudioTabId },
}

impl SimulationSource {
    pub fn tab_id(&self) -> StudioTabId {
        match *self {
            Self::PartStudio { tab_id } | Self::Assembly { tab_id } => tab_id,
        }
    }
}

/// One analysed body, in the terms of the study's [`SimulationSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SimBodyRef {
    /// A part of the Part Studio source.
    Part { part_id: PartId },
    /// An instance of the Assembly source (`AssemblyInstance::instance_id`; the instance's own
    /// `source_part_id` names the part, its pose places it).
    Instance { instance_id: u64 },
}

/// A face of an analysed body (same ids as mate anchors).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SimFaceRef {
    pub body: SimBodyRef,
    pub face_id: FaceId,
}

/// The material of a study body: the shared part material type, so a body can default to
/// its part's `PartBody::material`.
pub type SimMaterial = crate::material::PartMaterial;

/// A body included in the study. `material: None` = the part's own material (`PartBody::material`,
/// resolved by the node when it runs the study; `SimulationDef::problems` alone cannot see it and
/// still reports it); `Some` overrides it for this study.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimBody {
    pub body: SimBodyRef,
    pub material: Option<SimMaterial>,
}

/// Local mesh refinement: elements no larger than `element_size_mm` on these faces.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimMeshRefinement {
    pub faces: Vec<SimFaceRef>,
    pub element_size_mm: f64,
}

/// Volume mesh settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimMeshSettings {
    /// Target tetrahedron edge length, mm (`None` = automatic from the model size).
    pub element_size_mm: Option<f64>,
    /// Quadratic (10-node) tetrahedra; linear (4-node) when `false`.
    pub quadratic: bool,
    pub refinements: Vec<SimMeshRefinement>,
}

impl Default for SimMeshSettings {
    /// Automatic size, quadratic tets, no refinements.
    fn default() -> Self {
        Self { element_size_mm: None, quadratic: true, refinements: Vec::new() }
    }
}

/// How a fixture holds its faces.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum SimFixtureKind {
    /// All displacement components zero.
    Fixed,
    /// Hinge on cylindrical faces: radial and axial displacement zero, rotation about the
    /// cylinder axis free.
    Pinned,
    /// Roller / slider: displacement normal to the (planar) faces zero, sliding in the plane
    /// free.
    Roller,
    /// Prescribed displacement in source coordinates, mm; a `None` component is free.
    PrescribedDisplacement { displacement_mm: [Option<f64>; 3] },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimFixture {
    /// Document-unique id (0 in an upsert = allocate).
    pub id: u64,
    pub name: String,
    pub kind: SimFixtureKind,
    pub faces: Vec<SimFaceRef>,
}

/// Direction of a face force.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum SimForceDirection {
    /// A fixed direction in source coordinates (normalized by the solver; must not be zero).
    Vector { dir: [f64; 3] },
    /// Along each face's inward normal (pushing into the body; a negative magnitude pulls).
    Normal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum SimLoadKind {
    /// Total force `magnitude_n` (N) spread over the faces by area.
    Force { faces: Vec<SimFaceRef>, direction: SimForceDirection, magnitude_n: f64 },
    /// Uniform pressure (MPa) on the faces; positive pushes into the body.
    Pressure { faces: Vec<SimFaceRef>, pressure_mpa: f64 },
    /// Body acceleration (mm/s^2) on every body of the study, by material density.
    Gravity { acceleration_mm_s2: [f64; 3] },
}

impl SimLoadKind {
    /// Standard gravity along `-Z`.
    pub fn standard_gravity() -> Self {
        Self::Gravity { acceleration_mm_s2: [0.0, 0.0, -STANDARD_GRAVITY_MM_S2] }
    }

    /// The loaded faces (empty for gravity).
    pub fn faces(&self) -> &[SimFaceRef] {
        match self {
            Self::Force { faces, .. } | Self::Pressure { faces, .. } => faces,
            Self::Gravity { .. } => &[],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimLoad {
    /// Document-unique id (0 in an upsert = allocate).
    pub id: u64,
    pub name: String,
    pub kind: SimLoadKind,
}

/// How two touching bodies interact.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SimContactKind {
    /// Glued: no relative motion.
    #[default]
    Bonded,
    /// Frictionless, no separation: the faces stay in contact but slide tangentially.
    NoSeparation,
}

/// A contact between faces of two different bodies.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimContact {
    /// Document-unique id (0 in an upsert = allocate).
    pub id: u64,
    pub kind: SimContactKind,
    pub faces_a: Vec<SimFaceRef>,
    pub faces_b: Vec<SimFaceRef>,
    /// Found by contact detection (re-detection may replace it, keeping its `kind` when the
    /// same face pair is found again) rather than added by the user.
    pub auto_detected: bool,
}

/// Automatic detection of touching faces between bodies.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimContactDetection {
    pub enabled: bool,
    /// Faces closer than this (mm) count as touching.
    pub tolerance_mm: f64,
    /// Kind given to newly detected contacts.
    pub default_kind: SimContactKind,
}

impl Default for SimContactDetection {
    /// Enabled, 0.01 mm, bonded.
    fn default() -> Self {
        Self { enabled: true, tolerance_mm: 0.01, default_kind: SimContactKind::Bonded }
    }
}

/// The content of a Simulation tab: one linear static study.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SimulationDef {
    /// `None` until the user picks the model.
    pub source: Option<SimulationSource>,
    /// Analysed bodies with their materials, at most one entry per body.
    pub bodies: Vec<SimBody>,
    pub mesh: SimMeshSettings,
    pub fixtures: Vec<SimFixture>,
    pub loads: Vec<SimLoad>,
    pub contacts: Vec<SimContact>,
    pub contact_detection: SimContactDetection,
}

impl SimulationDef {
    pub fn body(&self, body: SimBodyRef) -> Option<&SimBody> {
        self.bodies.iter().find(|b| b.body == body)
    }

    /// Every fixture / load / contact id.
    pub fn item_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.fixtures.iter().map(|f| f.id).chain(self.loads.iter().map(|l| l.id)).chain(self.contacts.iter().map(|c| c.id))
    }

    /// Problems that prevent running the study, judged from the definition alone (no
    /// geometry: whether the faces exist and fit the fixture kind is the runner's check).
    /// Empty = ready to run.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let source = match self.source {
            Some(s) => s,
            None => {
                out.push("No model selected".into());
                return out;
            }
        };
        let body_fits = |b: &SimBodyRef| matches!((source, b), (SimulationSource::PartStudio { .. }, SimBodyRef::Part { .. }) | (SimulationSource::Assembly { .. }, SimBodyRef::Instance { .. }));
        if self.bodies.is_empty() {
            out.push("No bodies in the study".into());
        }
        for (i, b) in self.bodies.iter().enumerate() {
            if !body_fits(&b.body) {
                out.push(format!("{:?} does not belong to the study's model", b.body));
            }
            if self.bodies[..i].iter().any(|o| o.body == b.body) {
                out.push(format!("{:?} is listed twice", b.body));
            }
            match &b.material {
                None => out.push(format!("{:?} has no material", b.body)),
                Some(m) => out.extend(m.problem_in_study()),
            }
        }
        let check_faces = |what: &str, faces: &[SimFaceRef], out: &mut Vec<String>| {
            if faces.is_empty() {
                out.push(format!("{what} has no faces"));
            }
            for f in faces {
                if self.body(f.body).is_none() {
                    out.push(format!("{what} uses a face of {:?}, which is not in the study", f.body));
                }
            }
        };
        if let Some(s) = self.mesh.element_size_mm
            && !(s.is_finite() && s > 0.0)
        {
            out.push("Mesh element size must be positive".into());
        }
        for r in &self.mesh.refinements {
            check_faces("Mesh refinement", &r.faces, &mut out);
            if !(r.element_size_mm.is_finite() && r.element_size_mm > 0.0) {
                out.push("Mesh refinement size must be positive".into());
            }
        }
        if self.fixtures.is_empty() {
            out.push("No fixtures: the model is not held (under-constrained)".into());
        }
        for f in &self.fixtures {
            check_faces(&format!("Fixture \"{}\"", f.name), &f.faces, &mut out);
            if let SimFixtureKind::PrescribedDisplacement { displacement_mm } = f.kind
                && displacement_mm.iter().flatten().any(|d| !d.is_finite())
            {
                out.push(format!("Fixture \"{}\": displacement must be finite", f.name));
            }
        }
        if self.loads.is_empty() {
            out.push("No loads".into());
        }
        for l in &self.loads {
            let what = format!("Load \"{}\"", l.name);
            match &l.kind {
                SimLoadKind::Force { faces, direction, magnitude_n } => {
                    check_faces(&what, faces, &mut out);
                    if !magnitude_n.is_finite() {
                        out.push(format!("{what}: magnitude must be finite"));
                    }
                    if let SimForceDirection::Vector { dir } = direction
                        && !(dir.iter().all(|c| c.is_finite()) && dir.iter().any(|c| *c != 0.0))
                    {
                        out.push(format!("{what}: direction must be a non-zero vector"));
                    }
                }
                SimLoadKind::Pressure { faces, pressure_mpa } => {
                    check_faces(&what, faces, &mut out);
                    if !pressure_mpa.is_finite() {
                        out.push(format!("{what}: pressure must be finite"));
                    }
                }
                SimLoadKind::Gravity { acceleration_mm_s2 } => {
                    if !acceleration_mm_s2.iter().all(|c| c.is_finite()) {
                        out.push(format!("{what}: acceleration must be finite"));
                    }
                }
            }
        }
        for c in &self.contacts {
            check_faces("Contact", &c.faces_a, &mut out);
            check_faces("Contact", &c.faces_b, &mut out);
            if c.faces_a.iter().any(|a| c.faces_b.iter().any(|b| a.body == b.body)) {
                out.push("Contact: both sides are on the same body".into());
            }
        }
        if !(self.contact_detection.tolerance_mm.is_finite() && self.contact_detection.tolerance_mm >= 0.0) {
            out.push("Contact detection tolerance must not be negative".into());
        }
        out
    }
}

/// Where a study's run stands.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum SimulationStatus {
    #[default]
    NotRun,
    /// `progress` in `0..=1`; `stage` names the step ("Meshing", "Solving", ...).
    Running { progress: f32, stage: String },
    /// `SimulationRun::results` match the current study and geometry.
    Done,
    /// The study or the geometry changed after the run; the old results are still shown.
    Stale,
    /// The last run failed (invalid study, under-constrained model, mesher / solver failure).
    Error { message: String },
    /// The study was meshed (`ClientRequest::MeshSimulation`) and not solved since:
    /// `SimulationRun::mesh` holds the mesh of the current study and geometry.
    Meshed,
    /// The user stopped the running job (`ClientRequest::CancelSimulation`).
    /// `SimulationRun::results` still hold the results of the previous run, if any.
    Cancelled,
}

/// Per-body results. Node arrays are parallel (index = node); `element_von_mises_mpa` is per
/// volume element. Values are `f32` (display data); maxima `f64`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimBodyResult {
    pub body: SimBodyRef,
    /// Undeformed node positions, mm, source coordinates.
    pub node_positions_mm: Vec<[f32; 3]>,
    pub node_displacements_mm: Vec<[f32; 3]>,
    /// Element stresses averaged to the nodes (smooth colour map), MPa.
    pub node_von_mises_mpa: Vec<f32>,
    /// One value per volume element, MPa.
    pub element_von_mises_mpa: Vec<f32>,
    /// Boundary triangles (node indices, outward winding) for display; the volume
    /// connectivity is not sent.
    pub surface_triangles: Vec<[u32; 3]>,
    /// Per surface triangle: the volume element it bounds (index into
    /// `element_von_mises_mpa`).
    pub surface_triangle_elements: Vec<u32>,
    /// Per surface triangle: the B-Rep face it lies on (fixture / load glyphs, picking).
    pub surface_triangle_face_ids: Vec<FaceId>,
    pub max_displacement_mm: f64,
    pub max_von_mises_mpa: f64,
    /// Yield strength / max von Mises (`None` when the body is unstressed).
    pub safety_factor: Option<f64>,
}

impl SimBodyResult {
    /// No nodes, no stress.
    pub fn empty(body: SimBodyRef) -> Self {
        Self {
            body,
            node_positions_mm: Vec::new(),
            node_displacements_mm: Vec::new(),
            node_von_mises_mpa: Vec::new(),
            element_von_mises_mpa: Vec::new(),
            surface_triangles: Vec::new(),
            surface_triangle_elements: Vec::new(),
            surface_triangle_face_ids: Vec::new(),
            max_displacement_mm: 0.0,
            max_von_mises_mpa: 0.0,
            safety_factor: None,
        }
    }

    /// Fills `max_displacement_mm`, `max_von_mises_mpa` (largest of the element and node
    /// values) and `safety_factor` from the arrays.
    pub fn compute_extrema(&mut self, yield_strength_mpa: f64) {
        self.max_displacement_mm = self
            .node_displacements_mm
            .iter()
            .map(|d| ((d[0] as f64).powi(2) + (d[1] as f64).powi(2) + (d[2] as f64).powi(2)).sqrt())
            .fold(0.0, f64::max);
        self.max_von_mises_mpa =
            self.element_von_mises_mpa.iter().chain(self.node_von_mises_mpa.iter()).map(|v| *v as f64).fold(0.0, f64::max);
        self.safety_factor = safety_factor(yield_strength_mpa, self.max_von_mises_mpa);
    }

    /// `true` when the parallel arrays agree in length and every index is in range.
    pub fn is_consistent(&self) -> bool {
        let n = self.node_positions_mm.len();
        let e = self.element_von_mises_mpa.len();
        let t = self.surface_triangles.len();
        self.node_displacements_mm.len() == n
            && self.node_von_mises_mpa.len() == n
            && self.surface_triangle_elements.len() == t
            && self.surface_triangle_face_ids.len() == t
            && self.surface_triangles.iter().flatten().all(|&i| (i as usize) < n)
            && self.surface_triangle_elements.iter().all(|&i| (i as usize) < e)
    }
}

/// `yield / von_mises`, `None` when the stress is zero (or not finite) or the yield strength is
/// not known (0).
pub fn safety_factor(yield_strength_mpa: f64, von_mises_mpa: f64) -> Option<f64> {
    (von_mises_mpa.is_finite() && von_mises_mpa > 0.0 && yield_strength_mpa > 0.0).then(|| yield_strength_mpa / von_mises_mpa)
}

/// Results of one run of a study.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SimulationResults {
    pub bodies: Vec<SimBodyResult>,
    pub max_displacement_mm: f64,
    pub max_von_mises_mpa: f64,
    /// Smallest body safety factor (`None` when nothing is stressed).
    pub min_safety_factor: Option<f64>,
    pub node_count: u64,
    pub element_count: u64,
    /// Wall time of mesh + solve, ms.
    pub solve_ms: f64,
}

impl SimulationResults {
    /// Study-wide maxima / counts from the bodies (each body's extrema already computed).
    pub fn from_bodies(bodies: Vec<SimBodyResult>, solve_ms: f64) -> Self {
        let max_displacement_mm = bodies.iter().map(|b| b.max_displacement_mm).fold(0.0, f64::max);
        let max_von_mises_mpa = bodies.iter().map(|b| b.max_von_mises_mpa).fold(0.0, f64::max);
        let min_safety_factor = bodies.iter().filter_map(|b| b.safety_factor).reduce(f64::min);
        let node_count = bodies.iter().map(|b| b.node_positions_mm.len() as u64).sum();
        let element_count = bodies.iter().map(|b| b.element_von_mises_mpa.len() as u64).sum();
        Self { bodies, max_displacement_mm, max_von_mises_mpa, min_safety_factor, node_count, element_count, solve_ms }
    }
}

/// Volume mesh of one study body, shown before (or without) solving. Node indices index
/// `node_positions_mm`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimBodyMesh {
    pub body: SimBodyRef,
    /// Node positions (corner and, for quadratic elements, mid-side nodes), mm, source
    /// coordinates.
    pub node_positions_mm: Vec<[f32; 3]>,
    /// Boundary triangles (node indices, outward winding) for the shaded display.
    pub display_triangles: Vec<[u32; 3]>,
    /// Unique element edges (node index pairs, corner to corner) for the wireframe.
    pub element_edges: Vec<[u32; 2]>,
    /// Volume elements of the body.
    pub element_count: u64,
    /// Nodes of the body (`node_positions_mm.len()`).
    pub node_count: u64,
}

impl SimBodyMesh {
    /// `true` when the counts match the arrays and every index is in range.
    pub fn is_consistent(&self) -> bool {
        let n = self.node_positions_mm.len();
        self.node_count == n as u64
            && self.display_triangles.iter().flatten().all(|&i| (i as usize) < n)
            && self.element_edges.iter().flatten().all(|&i| (i as usize) < n)
    }
}

/// The meshed study: one entry per study body.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SimMeshPreview {
    pub bodies: Vec<SimBodyMesh>,
    /// Wall time of meshing, ms.
    pub mesh_ms: f64,
}

impl SimMeshPreview {
    /// Nodes of all bodies.
    pub fn node_count(&self) -> u64 {
        self.bodies.iter().map(|b| b.node_count).sum()
    }

    /// Volume elements of all bodies.
    pub fn element_count(&self) -> u64 {
        self.bodies.iter().map(|b| b.element_count).sum()
    }
}

/// Runtime state of a Simulation tab (never persisted).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SimulationRun {
    pub status: SimulationStatus,
    /// Last successful results (kept while `Stale`, `Running`, `Meshed`, `Cancelled` or after
    /// an `Error`).
    pub results: Option<SimulationResults>,
    /// Mesh of the study from the last `ClientRequest::MeshSimulation` (or run), for display
    /// before solving. The node drops it when the mesh settings or the source model change.
    pub mesh: Option<SimMeshPreview>,
    /// Set by the node on every snapshot: it holds a mesh of the current bodies, mesh
    /// settings and geometry that `RunSimulation` can use. False after reopening a document
    /// (meshes are runtime state): Mesh again before Run.
    pub mesh_up_to_date: bool,
    /// Set by the node on every snapshot: Run needs no contact detection first (one
    /// body, detection off, or detected since the bodies, tolerance and geometry last changed).
    /// False after reopening a multi-body study with detection on: Detect contacts again.
    pub contacts_up_to_date: bool,
}

impl SimulationRun {
    /// The study or geometry changed: results become `Stale`, a run without results returns
    /// to `NotRun`. A running job is left alone (its runner decides).
    pub fn mark_stale(&mut self) {
        if matches!(self.status, SimulationStatus::Running { .. }) {
            return;
        }
        self.status = if self.results.is_some() { SimulationStatus::Stale } else { SimulationStatus::NotRun };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P1: SimBodyRef = SimBodyRef::Part { part_id: 1 };
    const P2: SimBodyRef = SimBodyRef::Part { part_id: 2 };

    fn face(body: SimBodyRef, face_id: FaceId) -> SimFaceRef {
        SimFaceRef { body, face_id }
    }

    fn cantilever() -> SimulationDef {
        SimulationDef {
            source: Some(SimulationSource::PartStudio { tab_id: 1 }),
            bodies: vec![SimBody { body: P1, material: Some(SimMaterial::steel()) }, SimBody { body: P2, material: Some(SimMaterial::abs()) }],
            mesh: SimMeshSettings {
                element_size_mm: Some(2.5),
                quadratic: true,
                refinements: vec![SimMeshRefinement { faces: vec![face(P1, 3)], element_size_mm: 0.5 }],
            },
            fixtures: vec![
                SimFixture { id: 10, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![face(P1, 0)] },
                SimFixture {
                    id: 11,
                    name: "Shift".into(),
                    kind: SimFixtureKind::PrescribedDisplacement { displacement_mm: [Some(0.1), None, Some(0.0)] },
                    faces: vec![face(P2, 4)],
                },
            ],
            loads: vec![
                SimLoad {
                    id: 20,
                    name: "Tip".into(),
                    kind: SimLoadKind::Force { faces: vec![face(P1, 1)], direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] }, magnitude_n: 100.0 },
                },
                SimLoad { id: 21, name: "Press".into(), kind: SimLoadKind::Pressure { faces: vec![face(P2, 2)], pressure_mpa: 0.5 } },
                SimLoad { id: 22, name: "Gravity".into(), kind: SimLoadKind::standard_gravity() },
            ],
            contacts: vec![SimContact { id: 30, kind: SimContactKind::NoSeparation, faces_a: vec![face(P1, 5)], faces_b: vec![face(P2, 6)], auto_detected: true }],
            contact_detection: SimContactDetection::default(),
        }
    }

    fn body_result() -> SimBodyResult {
        let mut b = SimBodyResult {
            node_positions_mm: vec![[0.0; 3], [10.0, 0.0, 0.0], [0.0, 10.0, 0.0], [0.0, 0.0, 10.0]],
            node_displacements_mm: vec![[0.0; 3], [0.0, 0.0, -0.3], [0.0, 0.0, -0.4], [0.0, 0.0, 0.0]],
            node_von_mises_mpa: vec![10.0, 20.0, 30.0, 40.0],
            element_von_mises_mpa: vec![47.0],
            surface_triangles: vec![[0, 1, 2], [0, 1, 3], [0, 2, 3], [1, 2, 3]],
            surface_triangle_elements: vec![0; 4],
            surface_triangle_face_ids: vec![0, 1, 2, 3],
            ..SimBodyResult::empty(P1)
        };
        b.compute_extrema(235.0);
        b
    }

    #[test]
    fn study_and_results_round_trip_through_bincode_and_json() {
        let d = cantilever();
        assert_eq!(bincode::deserialize::<SimulationDef>(&bincode::serialize(&d).unwrap()).unwrap(), d);
        assert_eq!(serde_json::from_str::<SimulationDef>(&serde_json::to_string(&d).unwrap()).unwrap(), d);

        let run = SimulationRun {
            status: SimulationStatus::Running { progress: 0.25, stage: "Solving".into() },
            results: Some(SimulationResults::from_bodies(vec![body_result()], 12.5)),
            mesh: None,
            mesh_up_to_date: true,
            contacts_up_to_date: false,
        };
        assert_eq!(bincode::deserialize::<SimulationRun>(&bincode::serialize(&run).unwrap()).unwrap(), run);
        assert_eq!(serde_json::from_str::<SimulationRun>(&serde_json::to_string(&run).unwrap()).unwrap(), run);
        for status in [SimulationStatus::NotRun, SimulationStatus::Done, SimulationStatus::Stale, SimulationStatus::Error { message: "x".into() }] {
            assert_eq!(bincode::deserialize::<SimulationStatus>(&bincode::serialize(&status).unwrap()).unwrap(), status);
        }
    }

    #[test]
    fn a_complete_study_has_no_problems_and_gaps_are_named() {
        assert_eq!(cantilever().problems(), Vec::<String>::new());
        assert_eq!(SimulationDef::default().problems(), vec!["No model selected".to_string()]);

        let mut d = cantilever();
        d.bodies[1].material = None;
        d.fixtures.clear();
        d.loads.clear();
        let p = d.problems();
        assert!(p.iter().any(|m| m.contains("no material")), "{p:?}");
        assert!(p.iter().any(|m| m.contains("under-constrained")), "{p:?}");
        assert!(p.iter().any(|m| m == "No loads"), "{p:?}");

        let mut d = cantilever();
        d.bodies[0].material.as_mut().unwrap().poisson_ratio = 0.5;
        d.bodies.push(SimBody { body: SimBodyRef::Instance { instance_id: 9 }, material: Some(SimMaterial::steel()) });
        d.loads[0].kind = SimLoadKind::Force { faces: vec![face(SimBodyRef::Part { part_id: 7 }, 1)], direction: SimForceDirection::Vector { dir: [0.0; 3] }, magnitude_n: 1.0 };
        d.contacts[0].faces_b = vec![face(P1, 8)];
        d.mesh.element_size_mm = Some(0.0);
        let p = d.problems();
        for needle in ["Poisson", "does not belong", "not in the study", "non-zero vector", "same body", "element size"] {
            assert!(p.iter().any(|m| m.contains(needle)), "missing {needle:?} in {p:?}");
        }
    }

    #[test]
    fn extrema_safety_factor_and_staleness() {
        let b = body_result();
        assert!(b.is_consistent());
        assert!((b.max_displacement_mm - 0.4).abs() < 1e-6);
        assert_eq!(b.max_von_mises_mpa, 47.0);
        assert!((b.safety_factor.unwrap() - 5.0).abs() < 1e-12);
        let mut quiet = SimBodyResult::empty(P2);
        quiet.compute_extrema(40.0);
        assert_eq!(quiet.safety_factor, None, "unstressed body");
        let r = SimulationResults::from_bodies(vec![b.clone(), quiet], 1.0);
        assert_eq!((r.node_count, r.element_count, r.max_von_mises_mpa, r.min_safety_factor), (4, 1, 47.0, b.safety_factor));
        let mut broken = b;
        broken.surface_triangles[0] = [0, 1, 4];
        assert!(!broken.is_consistent());

        let mut run = SimulationRun::default();
        run.mark_stale();
        assert_eq!(run.status, SimulationStatus::NotRun, "nothing to be stale");
        run = SimulationRun { status: SimulationStatus::Done, results: Some(r), mesh: None, ..Default::default() };
        run.mark_stale();
        assert_eq!(run.status, SimulationStatus::Stale);
        run.status = SimulationStatus::Running { progress: 0.5, stage: "Meshing".into() };
        run.mark_stale();
        assert!(matches!(run.status, SimulationStatus::Running { .. }), "the runner owns a running job");
        assert!((SimMaterial::steel().density_t_mm3() - 7.85e-9).abs() < 1e-20);
    }
}
