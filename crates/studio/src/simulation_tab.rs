#![forbid(unsafe_code)]
//! Simulation tabs: the linear static study editor shown when the active tab is a
//! Simulation (`DocumentSnapshot::simulation` is `Some`).
//!
//! The 3D viewport stays: the study's model is drawn and picked like any other geometry, fixture
//! and load faces are picked by clicking faces in the viewport into a focused selection box
//! (never from a list). Everything else is the left panel ([`draw_simulation_panel`]: model,
//! bodies + materials, fixtures, loads, contacts, mesh, problems), a floating fixture / load
//! editor ([`draw_editor`]) and the results window ([`draw_results_window`]: run status, colour
//! legend with Auto / Custom limits, maxima, safety factor, deformation scale, hover probe).
//! Meshing (`MeshSimulation`), contact detection (`DetectSimulationContacts`) and solving
//! (`RunSimulation`, stopped with `CancelSimulation`) run on the node; Run stays disabled until
//! the study is meshed and, with several bodies and detection on, its contacts detected.
//! Progress, mesh and results arrive in pushed snapshots
//! (`DocumentSnapshot::simulation_run`).
//!
//! Viewport geometry: with results shown, the colour-mapped result surface replaces the model;
//! without results the study mesh does once it exists (`scene_sync` hides every part /
//! instance drawable via [`model_hidden`], [`overlay_geometry`] builds the result mesh or mesh
//! preview and the fixture / load glyphs with `inventia_render::sim_render`). In setup mode the
//! glyphs sit on the B-rep face triangles of the source parts (`snapshot.parts` for a Part
//! Studio source, `snapshot.assembly_instances` + catalog meshes for an Assembly source).
//!
//! Every editing control is `add_enabled(!is_read_only())`; result display options (colour
//! limits, deformation scale, probe) are local and per session.

use std::hash::{Hash, Hasher};

use inventia_math::{Aabb3, DVec3, Vec3};
use inventia_protocol::{
    BRepSceneMesh, ClientRequest, DocumentSnapshot, PartBody, SimBody, SimBodyRef, SimContact, SimContactKind, SimFaceRef,
    SimFixture, SimFixtureKind, SimForceDirection, SimLoad, SimLoadKind, SimMaterial, SimMeshPreview, SimMeshRefinement, SimMeshSettings,
    SimulationDef, SimulationResults, SimulationSource, SimulationStatus, StudioTabId, StudioTabKind,
};
use inventia_render::{
    BuiltGpuGeometry, SimDisplay, SimGlyphParams, SimLegend, SimQuantity, auto_deformation_scale, build_sim_boundary_glyphs,
    build_sim_mesh_preview_geometry, build_sim_result_geometry, sim_colormap, sim_legend, sim_result_face_triangles,
    sim_results_bounds, sim_value_at,
};

use crate::rpc_client::RpcClientHandle;
use crate::selection::FaceKey;
use crate::ui_state::ClientUiState;
use crate::widgets::WindowPlacement as _;

/// What the fixture / load editor creates or changes.
#[derive(Clone, Debug, PartialEq)]
pub enum SimEditorKind {
    Fixture(SimFixtureKind),
    /// Total force (N) over the faces, along their inward normals or along `dir`.
    Force { along_normal: bool, dir: [f64; 3], magnitude_n: f64 },
    /// Uniform pressure (MPa), positive into the body.
    Pressure { pressure_mpa: f64 },
    /// A user contact between the editor's `faces` (side A) and `faces_b` (side B);
    /// `b_focused` = viewport clicks go to side B.
    Contact { kind: SimContactKind, faces_b: Vec<SimFaceRef>, b_focused: bool },
    /// A local mesh refinement: elements no larger than `element_size_mm` on the
    /// editor's faces. `index` = the edited row of `base.refinements` (`None` = new); OK sends
    /// `base` with that row replaced / appended (`SetSimulationMesh`).
    Refinement { element_size_mm: f64, index: Option<usize>, base: SimMeshSettings },
}

/// The open fixture / load editor: a new item (`id == 0`) or an existing one.
#[derive(Clone, Debug, PartialEq)]
pub struct SimItemEditor {
    pub id: u64,
    pub name: String,
    pub kind: SimEditorKind,
    pub faces: Vec<SimFaceRef>,
    /// The Faces selection box has focus: viewport clicks on faces add / remove them.
    pub faces_focused: bool,
}

impl SimItemEditor {
    fn new(name: String, kind: SimEditorKind) -> Self {
        Self { id: 0, name, kind, faces: Vec::new(), faces_focused: true }
    }

    /// New fixed fixture, named "Fixture <n>".
    pub fn new_fixture(def: &SimulationDef) -> Self {
        Self::new(format!("Fixture {}", def.fixtures.len() + 1), SimEditorKind::Fixture(SimFixtureKind::Fixed))
    }

    /// New 100 N force along the faces' normals, named "Force <n>".
    pub fn new_force(def: &SimulationDef) -> Self {
        let n = def.loads.iter().filter(|l| matches!(l.kind, SimLoadKind::Force { .. })).count() + 1;
        Self::new(format!("Force {n}"), SimEditorKind::Force { along_normal: true, dir: [0.0, 0.0, -1.0], magnitude_n: 100.0 })
    }

    /// New 1 MPa pressure, named "Pressure <n>".
    pub fn new_pressure(def: &SimulationDef) -> Self {
        let n = def.loads.iter().filter(|l| matches!(l.kind, SimLoadKind::Pressure { .. })).count() + 1;
        Self::new(format!("Pressure {n}"), SimEditorKind::Pressure { pressure_mpa: 1.0 })
    }

    /// New contact of the study's default kind; side A has focus first.
    pub fn new_contact(def: &SimulationDef) -> Self {
        Self::new(
            format!("Contact {}", def.contacts.len() + 1),
            SimEditorKind::Contact { kind: def.contact_detection.default_kind, faces_b: Vec::new(), b_focused: false },
        )
    }

    /// New mesh refinement of `element_size_mm` on faces still to pick.
    pub fn new_refinement(def: &SimulationDef, element_size_mm: f64) -> Self {
        Self::new(
            format!("Refinement {}", def.mesh.refinements.len() + 1),
            SimEditorKind::Refinement { element_size_mm, index: None, base: def.mesh.clone() },
        )
    }

    /// Editor for row `index` of the study's mesh refinements.
    pub fn from_refinement(def: &SimulationDef, index: usize) -> Option<Self> {
        let r = def.mesh.refinements.get(index)?;
        Some(Self {
            id: 0,
            name: format!("Refinement {}", index + 1),
            kind: SimEditorKind::Refinement { element_size_mm: r.element_size_mm, index: Some(index), base: def.mesh.clone() },
            faces: r.faces.clone(),
            faces_focused: false,
        })
    }

    /// Every picked face (both sides of a contact), for the highlight.
    pub fn all_faces(&self) -> Vec<SimFaceRef> {
        let mut out = self.faces.clone();
        if let SimEditorKind::Contact { faces_b, .. } = &self.kind {
            out.extend(faces_b.iter().copied());
        }
        out
    }

    pub fn from_fixture(f: &SimFixture) -> Self {
        Self { id: f.id, name: f.name.clone(), kind: SimEditorKind::Fixture(f.kind), faces: f.faces.clone(), faces_focused: false }
    }

    /// `None` for gravity (no faces to edit).
    pub fn from_load(l: &SimLoad) -> Option<Self> {
        let (kind, faces) = match &l.kind {
            SimLoadKind::Force { faces, direction, magnitude_n } => {
                let (along_normal, dir) = match direction {
                    SimForceDirection::Normal => (true, [0.0, 0.0, -1.0]),
                    SimForceDirection::Vector { dir } => (false, *dir),
                };
                (SimEditorKind::Force { along_normal, dir, magnitude_n: *magnitude_n }, faces.clone())
            }
            SimLoadKind::Pressure { faces, pressure_mpa } => (SimEditorKind::Pressure { pressure_mpa: *pressure_mpa }, faces.clone()),
            SimLoadKind::Gravity { .. } => return None,
        };
        Some(Self { id: l.id, name: l.name.clone(), kind, faces, faces_focused: false })
    }

    /// Adds `face` to the focused box, or removes it when it is already there. A contact's
    /// focus moves to side B once side A has its first face.
    pub fn toggle_face(&mut self, face: SimFaceRef) {
        let toggle = |faces: &mut Vec<SimFaceRef>| {
            if let Some(i) = faces.iter().position(|f| *f == face) {
                faces.remove(i);
            } else {
                faces.push(face);
            }
        };
        match &mut self.kind {
            SimEditorKind::Contact { faces_b, b_focused: true, .. } => toggle(faces_b),
            SimEditorKind::Contact { faces_b, b_focused, .. } => {
                toggle(&mut self.faces);
                if !self.faces.is_empty() && faces_b.is_empty() {
                    *b_focused = true;
                }
            }
            _ => toggle(&mut self.faces),
        }
    }

    /// Why OK is not possible yet (`None` = ready).
    pub fn problem(&self) -> Option<&'static str> {
        if self.faces.is_empty() {
            return Some("Pick at least one face in the viewport");
        }
        match &self.kind {
            SimEditorKind::Force { along_normal, dir, magnitude_n } => {
                if !magnitude_n.is_finite() {
                    return Some("The magnitude must be a number");
                }
                if !along_normal && !(dir.iter().all(|c| c.is_finite()) && dir.iter().any(|c| *c != 0.0)) {
                    return Some("The direction must not be zero");
                }
            }
            SimEditorKind::Pressure { pressure_mpa } if !pressure_mpa.is_finite() => return Some("The pressure must be a number"),
            SimEditorKind::Fixture(SimFixtureKind::PrescribedDisplacement { displacement_mm }) => {
                if displacement_mm.iter().all(Option::is_none) {
                    return Some("Set at least one displacement component");
                }
                if displacement_mm.iter().flatten().any(|d| !d.is_finite()) {
                    return Some("The displacement must be a number");
                }
            }
            SimEditorKind::Refinement { element_size_mm, .. } if !(element_size_mm.is_finite() && *element_size_mm > 0.0) => {
                return Some("The element size must be positive");
            }
            SimEditorKind::Contact { faces_b, .. } => {
                if faces_b.is_empty() {
                    return Some("Pick the faces of side B in the viewport");
                }
                if self.faces.iter().any(|a| faces_b.iter().any(|b| a.body == b.body)) {
                    return Some("Both sides are on the same body");
                }
            }
            _ => {}
        }
        None
    }

    /// The upsert this editor sends on OK (`None` while [`Self::problem`] is `Some`).
    pub fn request(&self) -> Option<ClientRequest> {
        if self.problem().is_some() {
            return None;
        }
        let faces = self.faces.clone();
        let name = if self.name.trim().is_empty() { "Unnamed".to_string() } else { self.name.trim().to_string() };
        Some(match &self.kind {
            SimEditorKind::Fixture(kind) => ClientRequest::UpsertSimulationFixture { fixture: SimFixture { id: self.id, name, kind: *kind, faces } },
            SimEditorKind::Force { along_normal, dir, magnitude_n } => ClientRequest::UpsertSimulationLoad {
                load: SimLoad {
                    id: self.id,
                    name,
                    kind: SimLoadKind::Force {
                        faces,
                        direction: if *along_normal { SimForceDirection::Normal } else { SimForceDirection::Vector { dir: *dir } },
                        magnitude_n: *magnitude_n,
                    },
                },
            },
            SimEditorKind::Pressure { pressure_mpa } => {
                ClientRequest::UpsertSimulationLoad { load: SimLoad { id: self.id, name, kind: SimLoadKind::Pressure { faces, pressure_mpa: *pressure_mpa } } }
            }
            SimEditorKind::Contact { kind, faces_b, .. } => ClientRequest::UpsertSimulationContact {
                contact: SimContact { id: self.id, kind: *kind, faces_a: faces, faces_b: faces_b.clone(), auto_detected: false },
            },
            SimEditorKind::Refinement { element_size_mm, index, base } => {
                let mut mesh = base.clone();
                let row = SimMeshRefinement { faces, element_size_mm: *element_size_mm };
                match index.filter(|&i| i < mesh.refinements.len()) {
                    Some(i) => mesh.refinements[i] = row,
                    None => mesh.refinements.push(row),
                }
                ClientRequest::SetSimulationMesh { mesh }
            }
        })
    }

    fn title(&self) -> &'static str {
        match self.kind {
            SimEditorKind::Fixture(_) => "Fixture",
            SimEditorKind::Force { .. } => "Force",
            SimEditorKind::Pressure { .. } => "Pressure",
            SimEditorKind::Contact { .. } => "Contact",
            SimEditorKind::Refinement { .. } => "Mesh refinement",
        }
    }
}

/// The value of the shown quantity under the cursor (hover probe).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProbeReading {
    pub quantity: SimQuantity,
    pub value: f32,
    /// Cursor position in egui points.
    pub at: [f32; 2],
}

impl ProbeReading {
    /// Label text: `"17.90 MPa"`.
    pub fn text(&self) -> String {
        format!("{} {}", format_value(self.value as f64), self.quantity.unit())
    }
}

/// Magnification of the displacements in the deformed result display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DeformationScale {
    /// [`auto_deformation_scale`]: the largest displacement is drawn at 5% of the model size.
    Auto,
    /// 1×: the real displacements.
    TrueScale,
    Custom(f32),
}

/// Client-only state of the Simulation tab UI.
pub struct SimulationTabState {
    pub editor: Option<SimItemEditor>,
    /// Colour-mapped quantity.
    pub quantity: SimQuantity,
    /// Draw the result surface (and hide the model) when results exist.
    pub show_results: bool,
    /// Draw the result surface deformed (by [`Self::deformation_scale`]).
    pub deformed: bool,
    /// How much the displacements are magnified. Per session only.
    pub deformation_scale: DeformationScale,
    pub show_mesh_edges: bool,
    /// Fixture / load glyphs.
    pub show_glyphs: bool,
    /// Draw the study mesh (`SimulationRun::mesh`) instead of the model while no results are
    /// shown.
    pub show_mesh: bool,
    /// Per Simulation tab: the mesh settings of its last Mesh press (or of the mesh first seen),
    /// so an edit of the settings shows the mesh as out of date at once.
    pub meshed_settings: std::collections::HashMap<StudioTabId, SimMeshSettings>,
    /// The contact row under the pointer: its faces are highlighted.
    pub hovered_contact: Option<u64>,
    /// Hover probe on: the value under the cursor is shown next to it ([`update_probe`]).
    pub probe: bool,
    /// The last probe reading (`None` off the result surface).
    pub probe_reading: Option<ProbeReading>,
    /// Custom colour limits `(min, max)` per quantity; absent = Auto (the values' range).
    /// Per session only.
    pub color_ranges: std::collections::HashMap<SimQuantity, (f32, f32)>,
    /// Last overlay built by [`overlay_geometry`] and its key.
    cache: Option<(u64, BuiltGpuGeometry)>,
}

impl Default for SimulationTabState {
    fn default() -> Self {
        Self {
            editor: None,
            quantity: SimQuantity::VonMises,
            show_results: true,
            deformed: true,
            deformation_scale: DeformationScale::Auto,
            show_mesh_edges: false,
            show_glyphs: true,
            show_mesh: true,
            meshed_settings: Default::default(),
            hovered_contact: None,
            color_ranges: Default::default(),
            probe: false,
            probe_reading: None,
            cache: None,
        }
    }
}

/// `true` when the active tab is a Simulation tab.
pub fn is_simulation_tab(snapshot: &DocumentSnapshot) -> bool {
    snapshot.simulation.is_some()
}

/// The last results of the active Simulation tab (also while stale / running / after an error).
pub fn results(snapshot: &DocumentSnapshot) -> Option<&SimulationResults> {
    snapshot.simulation_run.as_ref()?.results.as_ref()
}

/// `true` while the result surface replaces the model in the viewport.
pub fn results_shown(ui: &ClientUiState) -> bool {
    is_simulation_tab(&ui.snapshot) && ui.simulation_tab.show_results && results(&ui.snapshot).is_some_and(|r| !r.bodies.is_empty())
}

/// The study mesh of the active Simulation tab (`SimulationRun::mesh`).
pub fn mesh_preview(snapshot: &DocumentSnapshot) -> Option<&SimMeshPreview> {
    snapshot.simulation_run.as_ref()?.mesh.as_ref()
}

/// Whether the study has a mesh Run can use (Run never meshes by itself).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeshState {
    /// Never meshed, or the node holds no mesh (e.g. after reopening the document).
    Missing,
    /// The mesh settings changed since the last Mesh press, or the node's mesh no longer
    /// matches the bodies / geometry.
    OutOfDate,
    Ready,
}

/// Mesh readiness: the node's `SimulationRun::mesh_up_to_date`, shown as out of date at
/// once when this client edits the mesh settings (before the node's snapshot arrives).
pub fn mesh_state(ui: &ClientUiState) -> MeshState {
    let Some(def) = &ui.snapshot.simulation else { return MeshState::Missing };
    let settings_changed = ui.simulation_tab.meshed_settings.get(&ui.snapshot.active_tab_id).is_some_and(|s| *s != def.mesh);
    let up_to_date = ui.snapshot.simulation_run.as_ref().is_some_and(|r| r.mesh_up_to_date);
    match (up_to_date, mesh_preview(&ui.snapshot).is_some(), settings_changed) {
        (_, _, true) | (false, true, false) => MeshState::OutOfDate,
        (true, _, false) => MeshState::Ready,
        (false, false, false) => MeshState::Missing,
    }
}

/// `true` while the study mesh replaces the model in the viewport (no results shown).
pub fn mesh_shown(ui: &ClientUiState) -> bool {
    is_simulation_tab(&ui.snapshot) && !results_shown(ui) && ui.simulation_tab.show_mesh && mesh_preview(&ui.snapshot).is_some()
}

/// `true` when the viewport draws the result surface or the study mesh instead of the model
/// (`scene_sync` hides the part / instance drawables).
pub fn model_hidden(ui: &ClientUiState) -> bool {
    results_shown(ui) || mesh_shown(ui)
}

/// Deformation scale the result surface is drawn with.
pub fn display_scale(ui: &ClientUiState) -> f32 {
    match results(&ui.snapshot) {
        Some(r) if ui.simulation_tab.deformed => match ui.simulation_tab.deformation_scale {
            DeformationScale::Auto => auto_deformation_scale(&r.bodies),
            DeformationScale::TrueScale => 1.0,
            DeformationScale::Custom(s) if s.is_finite() => s,
            DeformationScale::Custom(_) => 0.0,
        },
        _ => 0.0,
    }
}

/// Part Studio and Assembly tabs a study can analyse.
pub fn source_options(snapshot: &DocumentSnapshot) -> Vec<(SimulationSource, String)> {
    snapshot
        .tabs
        .iter()
        .filter_map(|t| match t.kind {
            StudioTabKind::PartStudio => Some((SimulationSource::PartStudio { tab_id: t.id }, t.name.clone())),
            StudioTabKind::Assembly => Some((SimulationSource::Assembly { tab_id: t.id }, format!("{} (assembly)", t.name))),
            _ => None,
        })
        .collect()
}

/// Display name of a study body.
pub fn body_name(snapshot: &DocumentSnapshot, body: SimBodyRef) -> String {
    let source_tab = snapshot.simulation.as_ref().and_then(|d| d.source).map(|s| s.tab_id());
    match body {
        SimBodyRef::Part { part_id } => snapshot
            .parts
            .iter()
            .find(|p| p.part_id == part_id)
            .map(|p| p.name.clone())
            .or_else(|| {
                snapshot
                    .part_catalog
                    .iter()
                    .find(|c| c.instance_id.is_none() && Some(c.tab_id) == source_tab && c.part.part_id == part_id)
                    .map(|c| c.part.name.clone())
            })
            .unwrap_or_else(|| format!("Part #{part_id}")),
        SimBodyRef::Instance { instance_id } => snapshot
            .assembly_instances
            .iter()
            .find(|i| i.instance_id == instance_id)
            .map(|i| i.name.clone())
            .unwrap_or_else(|| format!("Instance #{instance_id}")),
    }
}

/// Every body of the study's model (the source's parts / instances), then any study body the
/// snapshot no longer lists.
pub fn source_bodies(snapshot: &DocumentSnapshot) -> Vec<(SimBodyRef, String)> {
    let Some(def) = &snapshot.simulation else { return Vec::new() };
    let mut out: Vec<(SimBodyRef, String)> = Vec::new();
    let push = |b: SimBodyRef, name: String, out: &mut Vec<(SimBodyRef, String)>| {
        if !out.iter().any(|(x, _)| *x == b) {
            out.push((b, name));
        }
    };
    match def.source {
        Some(SimulationSource::PartStudio { tab_id }) => {
            for p in &snapshot.parts {
                push(SimBodyRef::Part { part_id: p.part_id }, p.name.clone(), &mut out);
            }
            for c in snapshot.part_catalog.iter().filter(|c| c.instance_id.is_none() && c.tab_id == tab_id) {
                push(SimBodyRef::Part { part_id: c.part.part_id }, c.part.name.clone(), &mut out);
            }
        }
        Some(SimulationSource::Assembly { .. }) => {
            for i in &snapshot.assembly_instances {
                push(SimBodyRef::Instance { instance_id: i.instance_id }, i.name.clone(), &mut out);
            }
        }
        None => {}
    }
    for b in &def.bodies {
        push(b.body, body_name(snapshot, b.body), &mut out);
    }
    out
}

/// Chip text of a picked face: `"Plate face 7"`.
pub fn face_label(snapshot: &DocumentSnapshot, f: &SimFaceRef) -> String {
    format!("{} face {}", body_name(snapshot, f.body), f.face_id)
}

const EXCLUDED: &str = "Not in study";
/// Material box entry of a study body without its own material: the node solves it with its
/// part's material.
const PART_MATERIAL: &str = "Part material";

/// The material of the part behind `body` (Part Studio part or assembly instance source).
pub fn body_part_material(ui: &ClientUiState, body: SimBodyRef) -> Option<SimMaterial> {
    source_parts(ui).into_iter().find(|(b, _, _)| *b == body).and_then(|(_, p, _)| p.material.clone()).or_else(|| match body {
        SimBodyRef::Part { part_id } => {
            let tab = ui.snapshot.simulation.as_ref().and_then(|d| d.source).map(|s| s.tab_id());
            ui.snapshot
                .part_catalog
                .iter()
                .find(|c| c.instance_id.is_none() && Some(c.tab_id) == tab && c.part.part_id == part_id)
                .and_then(|c| c.part.material.clone())
        }
        SimBodyRef::Instance { .. } => None,
    })
}

/// What the body's material box holds: `EXCLUDED`, `PART_MATERIAL` or a material name.
pub fn material_choice(def: &SimulationDef, body: SimBodyRef) -> String {
    match def.body(body) {
        None => EXCLUDED.into(),
        Some(SimBody { material: None, .. }) => PART_MATERIAL.into(),
        Some(SimBody { material: Some(m), .. }) => m.name.clone(),
    }
}

/// Display text of a material box entry: the part material entry names that material.
pub fn material_choice_label(choice: &str, part_material: Option<&SimMaterial>) -> String {
    match (choice, part_material) {
        (PART_MATERIAL, None) => format!("{PART_MATERIAL} (none)"),
        (PART_MATERIAL, Some(m)) => format!("{PART_MATERIAL} ({})", m.name),
        _ => choice.to_string(),
    }
}

/// The request choosing `choice` (an entry of the material box) sends for `body`.
pub fn material_request(ui_state: &ClientUiState, body: SimBodyRef, choice: &str) -> Option<ClientRequest> {
    if choice == EXCLUDED {
        return Some(ClientRequest::DeleteSimulationBody { body });
    }
    if choice == PART_MATERIAL {
        return Some(ClientRequest::UpsertSimulationBody { body: SimBody { body, material: None } });
    }
    let m = crate::materials::find(ui_state, choice)?;
    Some(ClientRequest::UpsertSimulationBody { body: SimBody { body, material: Some(m) } })
}

pub fn fixture_kind_name(k: &SimFixtureKind) -> &'static str {
    match k {
        SimFixtureKind::Fixed => "Fixed",
        SimFixtureKind::Pinned => "Pinned",
        SimFixtureKind::Roller => "Roller",
        SimFixtureKind::PrescribedDisplacement { .. } => "Prescribed displacement",
    }
}

pub fn contact_kind_name(k: SimContactKind) -> &'static str {
    match k {
        SimContactKind::Bonded => "Bonded",
        SimContactKind::NoSeparation => "No separation",
    }
}

/// One-line description of a load (`"Force 100 N, normal"`).
pub fn load_summary(l: &SimLoad) -> String {
    match &l.kind {
        SimLoadKind::Force { faces, direction, magnitude_n } => {
            let dir = match direction {
                SimForceDirection::Normal => "normal to faces".to_string(),
                SimForceDirection::Vector { dir } => format!("dir ({}, {}, {})", format_value(dir[0]), format_value(dir[1]), format_value(dir[2])),
            };
            format!("{} N, {dir}, {} face(s)", format_value(*magnitude_n), faces.len())
        }
        SimLoadKind::Pressure { faces, pressure_mpa } => format!("{} MPa, {} face(s)", format_value(*pressure_mpa), faces.len()),
        SimLoadKind::Gravity { acceleration_mm_s2 } => {
            let g = (acceleration_mm_s2.iter().map(|c| c * c).sum::<f64>()).sqrt();
            format!("gravity {} mm/s^2", format_value(g))
        }
    }
}

/// About four significant digits; scientific notation for very large / small values.
pub fn format_value(v: f64) -> String {
    if !v.is_finite() {
        return "-".into();
    }
    let a = v.abs();
    if a == 0.0 {
        "0".into()
    } else if !(1e-3..1e5).contains(&a) {
        format!("{v:.3e}")
    } else {
        let d = (3 - a.log10().floor() as i32).clamp(0, 6) as usize;
        format!("{v:.d$}")
    }
}

/// Safety factor text (`"1.53"`, `"-"` when nothing is stressed or the strength is not known).
pub fn safety_factor_text(sf: Option<f64>) -> String {
    sf.map_or_else(|| "- (unstressed, or no yield strength)".to_string(), |s| format!("{s:.2}"))
}

/// The legend of the colour map currently drawn (results shown only).
pub fn legend(ui: &ClientUiState) -> Option<SimLegend> {
    results_shown(ui).then(|| display_legend(&results(&ui.snapshot).expect("shown").bodies, &ui.simulation_tab))
}

/// Custom colour limits of the shown quantity (`None` = Auto).
pub fn color_range(st: &SimulationTabState) -> Option<(f32, f32)> {
    st.color_ranges.get(&st.quantity).copied()
}

/// The legend the result surface is coloured with: the custom limits, else the values' range.
fn display_legend(bodies: &[inventia_protocol::SimBodyResult], st: &SimulationTabState) -> SimLegend {
    match color_range(st) {
        Some((min, max)) => SimLegend { quantity: st.quantity, min, max },
        None => sim_legend(bodies, st.quantity),
    }
}

// ---------------------------------------------------------------------------------------------
// Model geometry: picking, glyph faces, bounds
// ---------------------------------------------------------------------------------------------

/// The source model's bodies as drawn: `(body, part, instance matrix)`.
fn source_parts(ui: &ClientUiState) -> Vec<(SimBodyRef, &PartBody, Option<glam::Mat4>)> {
    let Some(def) = &ui.snapshot.simulation else { return Vec::new() };
    match def.source {
        Some(SimulationSource::Assembly { .. }) => ui
            .snapshot
            .assembly_instances
            .iter()
            .filter_map(|i| {
                let part = crate::measure::instance_part(ui, i)?;
                Some((SimBodyRef::Instance { instance_id: i.instance_id }, part, Some(inventia_render::assembly_instance_matrix(i))))
            })
            .collect(),
        _ => ui.snapshot.parts.iter().map(|p| (SimBodyRef::Part { part_id: p.part_id }, p, None)).collect(),
    }
}

/// B-rep triangles of face `face_id` of `mesh`, transformed by `xf`.
fn brep_face_triangles(mesh: &BRepSceneMesh, face_id: u32, xf: Option<glam::Mat4>) -> Vec<[Vec3; 3]> {
    let pos = |i: u32| {
        let p = mesh.positions_mm.get(i as usize).map_or(Vec3::ZERO, |p| Vec3::from_array(*p));
        xf.map_or(p, |m| m.transform_point3(p))
    };
    mesh.indices
        .chunks_exact(3)
        .filter(|t| t.iter().all(|&i| (i as usize) < mesh.positions_mm.len()) && mesh.vertex_face_ids.get(t[0] as usize) == Some(&face_id))
        .map(|t| [pos(t[0]), pos(t[1]), pos(t[2])])
        .collect()
}

/// Bounds of what the viewport shows: the (deformed) result surface, else the model.
pub fn model_bounds(ui: &ClientUiState) -> Option<Aabb3> {
    if results_shown(ui) {
        return sim_results_bounds(&results(&ui.snapshot)?.bodies, display_scale(ui));
    }
    let mut pts = Vec::new();
    for (_, part, xf) in source_parts(ui) {
        if let Some(b) = part.mesh.bounds.as_ref() {
            for k in 0..8 {
                let p = Vec3::new(
                    if k & 1 == 0 { b.min.x } else { b.max.x },
                    if k & 2 == 0 { b.min.y } else { b.max.y },
                    if k & 4 == 0 { b.min.z } else { b.max.z },
                );
                pts.push(xf.map_or(p, |m| m.transform_point3(p)));
            }
        }
    }
    let b = Aabb3::from_points(pts);
    b.is_valid().then_some(b)
}

/// Ray / triangle hit (two-sided Moller-Trumbore): distance along `rd` and the barycentric
/// weights `(u, v)` of `b` and `c` (the weight of `a` is `1 - u - v`).
fn ray_triangle(ro: DVec3, rd: DVec3, a: DVec3, b: DVec3, c: DVec3) -> Option<(f64, f64, f64)> {
    let (e1, e2) = (b - a, c - a);
    let p = rd.cross(e2);
    let det = e1.dot(p);
    if det.abs() < 1e-12 {
        return None;
    }
    let inv = 1.0 / det;
    let s = ro - a;
    let u = s.dot(p) * inv;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = s.cross(e1);
    let v = rd.dot(q) * inv;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = e2.dot(q) * inv;
    (t > 0.0).then_some((t, u, v))
}

/// A hit on the drawn result surface.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SurfaceHit {
    /// Index into `SimulationResults::bodies`.
    pub body: usize,
    /// Index into that body's `surface_triangles`.
    pub triangle: usize,
    /// Weights of the triangle's three nodes (`surface_triangles` order), summing to 1.
    pub barycentrics: [f32; 3],
    /// Distance along the ray, mm.
    pub distance: f64,
    pub face: SimFaceRef,
}

/// The nearest triangle of the result surface under the ray, at the drawn deformation
/// ([`display_scale`]); `None` while results are not shown.
pub fn hit_result_surface(ui: &ClientUiState, ro: DVec3, rd: DVec3) -> Option<SurfaceHit> {
    if !results_shown(ui) {
        return None;
    }
    let scale = display_scale(ui) as f64;
    let mut best: Option<SurfaceHit> = None;
    for (bi, body) in results(&ui.snapshot)?.bodies.iter().enumerate() {
        let at = |i: u32| {
            let p = body.node_positions_mm.get(i as usize).map_or(DVec3::ZERO, |p| Vec3::from_array(*p).as_dvec3());
            let d = body.node_displacements_mm.get(i as usize).map_or(DVec3::ZERO, |d| Vec3::from_array(*d).as_dvec3());
            p + d * scale
        };
        let n = body.node_positions_mm.len();
        for (ti, (tri, fid)) in body.surface_triangles.iter().zip(&body.surface_triangle_face_ids).enumerate() {
            if tri.iter().any(|&i| i as usize >= n) {
                continue;
            }
            if let Some((t, u, v)) = ray_triangle(ro, rd, at(tri[0]), at(tri[1]), at(tri[2]))
                && best.as_ref().is_none_or(|b| t < b.distance)
            {
                best = Some(SurfaceHit {
                    body: bi,
                    triangle: ti,
                    barycentrics: [(1.0 - u - v) as f32, u as f32, v as f32],
                    distance: t,
                    face: SimFaceRef { body: body.body, face_id: *fid },
                });
            }
        }
    }
    best
}

/// Hover in the viewport (from `viewport_input::update_hover_and_sketch_cursor`): with the
/// probe on and results shown, reads the shown quantity where the ray meets the drawn result
/// surface (`sim_value_at` with the hit triangle and barycentrics); `None` off the model.
/// `cursor_px` is in physical pixels.
pub fn update_probe(ui: &mut ClientUiState, ro: DVec3, rd: DVec3, cursor_px: inventia_math::Vec2) {
    let reading = if ui.simulation_tab.probe && results_shown(ui) {
        hit_result_surface(ui, ro, rd).and_then(|hit| {
            let body = results(&ui.snapshot)?.bodies.get(hit.body)?;
            let quantity = ui.simulation_tab.quantity;
            let value = sim_value_at(body, hit.triangle, hit.barycentrics, quantity)?;
            let ppp = ui.pixels_per_point.max(0.01);
            Some(ProbeReading { quantity, value, at: [cursor_px.x / ppp, cursor_px.y / ppp] })
        })
    } else {
        None
    };
    ui.simulation_tab.probe_reading = reading;
}

/// The probe label at the cursor (nothing off the model or with the probe off).
pub fn draw_probe_label(ctx: &egui::Context, ui_state: &ClientUiState) {
    let Some(r) = ui_state.simulation_tab.probe_reading.filter(|_| ui_state.simulation_tab.probe && results_shown(ui_state)) else { return };
    egui::Area::new(egui::Id::new("sim_probe_label"))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .fixed_pos(egui::pos2(r.at[0] + 14.0, r.at[1] + 14.0))
        .show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.label(egui::RichText::new(r.text()).monospace());
            });
        });
}

/// The study face under the ray: on the drawn result surface while results are shown, else on
/// the source model's B-rep faces.
pub fn pick_face(ui: &ClientUiState, ro: DVec3, rd: DVec3) -> Option<SimFaceRef> {
    let def = ui.snapshot.simulation.as_ref()?;
    if results_shown(ui) {
        return hit_result_surface(ui, ro, rd).map(|h| h.face);
    }
    match def.source? {
        SimulationSource::PartStudio { .. } => crate::viewport_input::pick_brep_face_from_parts(&ui.snapshot.parts, ro, rd)
            .map(|(part_id, hit)| SimFaceRef { body: SimBodyRef::Part { part_id }, face_id: hit.face_id }),
        SimulationSource::Assembly { .. } => {
            let instances = crate::viewport_input::get_instances_with_parts(ui);
            crate::viewport_input::pick_assembly_face(&instances, ro, rd)
                .map(|(instance_id, _, hit)| SimFaceRef { body: SimBodyRef::Instance { instance_id }, face_id: hit.face_id })
        }
    }
}

fn face_key(f: &SimFaceRef) -> FaceKey {
    match f.body {
        SimBodyRef::Part { part_id } => FaceKey::part(part_id, f.face_id),
        SimBodyRef::Instance { instance_id } => FaceKey::instance(instance_id, f.face_id),
    }
}

/// The viewport highlights the editor's faces (the selection mirrors them while it is open).
fn sync_face_highlight(ui: &mut ClientUiState) {
    let Some(ed) = &ui.simulation_tab.editor else { return };
    let keys: Vec<FaceKey> = ed.all_faces().iter().map(face_key).collect();
    if ui.selected_faces != keys {
        ui.selected_faces = keys;
        ui.geometry_dirty = true;
        ui.overlay_dirty = true;
    }
}

/// Viewport left press in a Simulation tab: while the editor's Faces box has focus, the face
/// under the cursor is added to (or removed from) it. Returns `true` when the click was taken.
pub fn handle_viewport_click(ui: &mut ClientUiState, ro: DVec3, rd: DVec3) -> bool {
    if !is_simulation_tab(&ui.snapshot) || ui.is_read_only() || !ui.simulation_tab.editor.as_ref().is_some_and(|e| e.faces_focused) {
        return false;
    }
    if let Some(face) = pick_face(ui, ro, rd)
        && let Some(ed) = &mut ui.simulation_tab.editor
    {
        ed.toggle_face(face);
        sync_face_highlight(ui);
    }
    true
}

/// Result surface (colour map) and fixture / load glyphs to append to the dynamic overlay.
/// Rebuilt only when the study, the results, the model or the display options change.
pub fn overlay_geometry(ui: &mut ClientUiState) -> Option<&BuiltGpuGeometry> {
    let def = ui.snapshot.simulation.as_ref()?;
    let st = &ui.simulation_tab;
    let shown = results_shown(ui);
    let mesh_on = mesh_shown(ui);
    let scale = display_scale(ui);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ui.snapshot.active_tab_id.hash(&mut h);
    format!("{def:?}").hash(&mut h);
    (shown, mesh_on, st.show_glyphs, st.show_mesh_edges, st.quantity, scale.to_bits()).hash(&mut h);
    color_range(st).map(|(a, b)| (a.to_bits(), b.to_bits())).hash(&mut h);
    if let Some(m) = mesh_preview(&ui.snapshot) {
        (m.node_count(), m.element_count(), m.mesh_ms.to_bits(), m.bodies.iter().map(|b| b.body).collect::<Vec<_>>()).hash(&mut h);
    }
    if let Some(r) = results(&ui.snapshot) {
        (r.node_count, r.element_count, r.solve_ms.to_bits(), r.max_displacement_mm.to_bits(), r.max_von_mises_mpa.to_bits()).hash(&mut h);
    }
    for (b, part, xf) in source_parts(ui) {
        (b, part.mesh.positions_mm.len(), part.mesh.indices.len(), xf.map(|m| m.to_cols_array().map(f32::to_bits))).hash(&mut h);
    }
    let key = h.finish();
    if ui.simulation_tab.cache.as_ref().is_none_or(|(k, _)| *k != key) {
        let mut out = BuiltGpuGeometry::default();
        if shown {
            let bodies = &results(&ui.snapshot).expect("shown").bodies;
            let display = SimDisplay { quantity: st.quantity, deformation_scale: scale, range: color_range(st), show_mesh_edges: st.show_mesh_edges };
            out.append(&build_sim_result_geometry(bodies, &display).0);
            if st.show_glyphs && let Some(b) = sim_results_bounds(bodies, scale) {
                let faces = sim_result_face_triangles(bodies, scale);
                out.append(&build_sim_boundary_glyphs(def, &faces, &SimGlyphParams::for_bounds(b)));
            }
        } else {
            if mesh_on && let Some(m) = mesh_preview(&ui.snapshot) {
                out.append(&build_sim_mesh_preview_geometry(m));
            }
            if st.show_glyphs && let Some(b) = model_bounds(ui) {
                let parts = source_parts(ui);
                let faces = |f: &SimFaceRef| -> Vec<[Vec3; 3]> {
                    parts.iter().filter(|(body, ..)| *body == f.body).flat_map(|(_, p, xf)| brep_face_triangles(&p.mesh, f.face_id, *xf)).collect()
                };
                out.append(&build_sim_boundary_glyphs(def, &faces, &SimGlyphParams::for_bounds(b)));
            }
        }
        ui.simulation_tab.cache = Some((key, out));
    }
    ui.simulation_tab.cache.as_ref().map(|(_, g)| g)
}

// ---------------------------------------------------------------------------------------------
// UI
// ---------------------------------------------------------------------------------------------

fn color32(c: [f32; 4]) -> egui::Color32 {
    egui::Color32::from_rgb((c[0] * 255.0) as u8, (c[1] * 255.0) as u8, (c[2] * 255.0) as u8)
}

const ERROR_RED: egui::Color32 = egui::Color32::from_rgb(220, 70, 60);
const OK_GREEN: egui::Color32 = egui::Color32::from_rgb(46, 204, 113);
const STALE_AMBER: egui::Color32 = egui::Color32::from_rgb(240, 170, 40);

/// `true` while the node meshes or solves the active study.
pub fn is_running(snapshot: &DocumentSnapshot) -> bool {
    matches!(snapshot.simulation_run.as_ref().map(|r| &r.status), Some(SimulationStatus::Running { .. }))
}

/// The study's problems that stop a run. A body without a study material is solved with its
/// part's material, so it is one only when the part has none either.
pub fn blocking_problems(ui: &ClientUiState, def: &SimulationDef) -> Vec<String> {
    let mut out: Vec<String> = def.problems().into_iter().filter(|p| !p.ends_with(" has no material")).collect();
    for b in def.bodies.iter().filter(|b| b.material.is_none() && body_part_material(ui, b.body).is_none()) {
        out.push(format!("{} has no material", body_name(&ui.snapshot, b.body)));
    }
    out
}

/// `true` when Run needs contacts detected first: the node's
/// `SimulationRun::contacts_up_to_date` (the node keeps the exact detection stamp, also
/// false after reopening a document).
pub fn contacts_outdated(ui: &ClientUiState) -> bool {
    ui.snapshot.simulation.is_some() && !ui.snapshot.simulation_run.as_ref().is_some_and(|r| r.contacts_up_to_date)
}

/// The steps still missing before Run (Run neither meshes nor detects contacts).
pub fn run_steps_missing(ui: &ClientUiState) -> Vec<&'static str> {
    let mut out = Vec::new();
    match mesh_state(ui) {
        MeshState::Ready => {}
        MeshState::Missing => out.push("Mesh the study (Mesh)"),
        MeshState::OutOfDate => out.push("Mesh again: the mesh is out of date (Mesh)"),
    }
    if contacts_outdated(ui) {
        out.push("Detect contacts (Contacts)");
    }
    out
}

/// Run is possible: editable, a complete study, meshed, nothing running.
pub fn can_run(ui: &ClientUiState) -> bool {
    !ui.is_read_only()
        && ui.snapshot.simulation.as_ref().is_some_and(|d| blocking_problems(ui, d).is_empty())
        && run_steps_missing(ui).is_empty()
        && !is_running(&ui.snapshot)
}

fn run_button(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle, label: &str) {
    let mut problems = ui_state.snapshot.simulation.as_ref().map(|d| blocking_problems(ui_state, d)).unwrap_or_default();
    problems.extend(run_steps_missing(ui_state).into_iter().map(String::from));
    let why = if problems.is_empty() { "Wait for the running job".to_string() } else { problems.join("\n") };
    if ui
        .add_enabled(can_run(ui_state), egui::Button::new(label))
        .on_hover_text("Solve the study on the node")
        .on_disabled_hover_text(why)
        .clicked()
    {
        rpc.send(ClientRequest::RunSimulation);
    }
}

/// "Stop" while the study is meshing / solving: sends `CancelSimulation` for the active tab
/// (the node keeps the previous results and mesh; the status becomes `Cancelled`).
fn stop_button(ui: &mut egui::Ui, ui_state: &ClientUiState, rpc: &RpcClientHandle) {
    if !is_running(&ui_state.snapshot) {
        return;
    }
    if ui.add_enabled(!ui_state.is_read_only(), egui::Button::new("Stop")).on_hover_text("Stop meshing / solving; the previous results are kept").clicked() {
        rpc.send(ClientRequest::CancelSimulation { tab_id: ui_state.snapshot.active_tab_id });
    }
}

/// Simulation-tab top toolbar: Run (and Stop while running), show results.
pub fn draw_toolbar(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    run_button(ui, ui_state, rpc, "Run");
    stop_button(ui, ui_state, rpc);
    let has_results = results(&ui_state.snapshot).is_some();
    if ui
        .add_enabled(has_results, egui::SelectableLabel::new(ui_state.simulation_tab.show_results, "Show results"))
        .on_hover_text("Colour-mapped results instead of the model")
        .clicked()
    {
        ui_state.simulation_tab.show_results = !ui_state.simulation_tab.show_results;
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

/// Simulation-tab left panel: the study setup.
pub fn draw_simulation_panel(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let read_only = ui_state.is_read_only();
    let Some(def) = ui_state.snapshot.simulation.clone() else { return };
    ui.heading("Simulation");
    ui.weak("Linear static study");
    ui.separator();
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        // Model.
        ui.label(egui::RichText::new("Model").strong());
        let sources = source_options(&ui_state.snapshot);
        let current = def.source.and_then(|s| sources.iter().find(|(x, _)| *x == s).map(|(_, l)| l.clone()));
        let mut picked = def.source;
        ui.add_enabled_ui(!read_only, |ui| {
            egui::ComboBox::from_id_salt("sim_source")
                .width(200.0)
                .selected_text(current.unwrap_or_else(|| "(pick a model)".into()))
                .show_ui(ui, |ui| {
                    for (s, label) in &sources {
                        ui.selectable_value(&mut picked, Some(*s), label);
                    }
                });
        });
        if picked != def.source
            && !read_only
            && let Some(source) = picked
        {
            rpc.send(ClientRequest::SetSimulationSource { source });
        }
        ui.separator();

        // Bodies and materials.
        ui.label(egui::RichText::new("Bodies and materials").strong());
        let bodies = source_bodies(&ui_state.snapshot);
        if def.source.is_none() {
            ui.weak("Pick a model first.");
        } else if bodies.is_empty() {
            ui.weak("The model has no bodies in this snapshot.");
        }
        for (body, name) in &bodies {
            let current = material_choice(&def, *body);
            let part_material = body_part_material(ui_state, *body);
            let mut choice = current.clone();
            ui.horizontal(|ui| {
                ui.label(name);
                ui.add_enabled_ui(!read_only, |ui| {
                    egui::ComboBox::from_id_salt(("sim_material", *body))
                        .selected_text(material_choice_label(&choice, part_material.as_ref()))
                        .height(420.0)
                        .show_ui(ui, |ui| {
                            let options = [EXCLUDED.to_string(), PART_MATERIAL.to_string()].into_iter().chain(crate::materials::groups(ui_state).into_iter().flat_map(|g| g.1).map(|m| m.name));
                            for option in options {
                                let label = material_choice_label(&option, part_material.as_ref());
                                ui.selectable_value(&mut choice, option, label);
                            }
                        });
                });
            });
            if def.body(*body).is_some_and(|b| b.material.is_none()) && part_material.is_none() {
                ui.colored_label(crate::inspector_panels::NO_MATERIAL_COLOR, "  This part has no material: choose one here or in its Part Studio.");
            }
            let effective = def.body(*body).and_then(|b| b.material.clone().or_else(|| part_material.clone()));
            if let Some(m) = effective {
                if m.youngs_modulus_mpa > 0.0 {
                    let strength = if m.yield_strength_mpa > 0.0 { format!("yield {} MPa", format_value(m.yield_strength_mpa)) } else { "yield not known".into() };
                    ui.weak(format!("  E {} MPa, nu {}, {strength}", format_value(m.youngs_modulus_mpa), m.poisson_ratio));
                } else {
                    ui.colored_label(crate::inspector_panels::NO_MATERIAL_COLOR, format!("  {} has no values for simulations: enter them in Change Material.", m.name));
                }
            }
            if choice != current
                && !read_only
                && let Some(req) = material_request(ui_state, *body, &choice)
            {
                rpc.send(req);
            }
        }
        ui.separator();

        // Fixtures.
        ui.label(egui::RichText::new("Fixtures").strong());
        if def.fixtures.is_empty() {
            ui.weak("None: the model is not held yet.");
        }
        let mut delete: Option<u64> = None;
        let mut edit: Option<SimItemEditor> = None;
        for f in &def.fixtures {
            ui.horizontal(|ui| {
                ui.label(format!("{} ({}, {} face(s))", f.name, fixture_kind_name(&f.kind), f.faces.len()));
                if ui.add_enabled(!read_only, egui::Button::new("Edit").small()).clicked() {
                    edit = Some(SimItemEditor::from_fixture(f));
                }
                if ui.add_enabled(!read_only, egui::Button::new("[x]").small()).on_hover_text("Delete fixture").clicked() {
                    delete = Some(f.id);
                }
            });
        }
        if ui.add_enabled(!read_only && def.source.is_some(), egui::Button::new("Add fixture")).clicked() {
            edit = Some(SimItemEditor::new_fixture(&def));
        }
        ui.separator();

        // Loads.
        ui.label(egui::RichText::new("Loads").strong());
        if def.loads.is_empty() {
            ui.weak("None yet.");
        }
        for l in &def.loads {
            ui.horizontal(|ui| {
                ui.label(format!("{}: {}", l.name, load_summary(l)));
                if let Some(ed) = SimItemEditor::from_load(l)
                    && ui.add_enabled(!read_only, egui::Button::new("Edit").small()).clicked()
                {
                    edit = Some(ed);
                }
                if ui.add_enabled(!read_only, egui::Button::new("[x]").small()).on_hover_text("Delete load").clicked() {
                    delete = Some(l.id);
                }
            });
        }
        let can_add = !read_only && def.source.is_some();
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(can_add, egui::Button::new("Add force")).clicked() {
                edit = Some(SimItemEditor::new_force(&def));
            }
            if ui.add_enabled(can_add, egui::Button::new("Add pressure")).clicked() {
                edit = Some(SimItemEditor::new_pressure(&def));
            }
            let has_gravity = def.loads.iter().any(|l| matches!(l.kind, SimLoadKind::Gravity { .. }));
            if ui.add_enabled(can_add && !has_gravity, egui::Button::new("Add gravity")).on_hover_text("Standard gravity along -Z").clicked() && !read_only {
                rpc.send(ClientRequest::UpsertSimulationLoad { load: SimLoad { id: 0, name: "Gravity".into(), kind: SimLoadKind::standard_gravity() } });
            }
        });
        if !read_only {
            if let Some(id) = delete {
                rpc.send(ClientRequest::DeleteSimulationItem { id });
            }
            if let Some(ed) = edit {
                ui_state.simulation_tab.editor = Some(ed);
                ui_state.selected_faces.clear();
                sync_face_highlight(ui_state);
            }
        }
        ui.separator();

        // Contacts (detected on demand before Run).
        ui.label(egui::RichText::new("Contacts").strong());
        let mut detection = def.contact_detection;
        let mut tol_dragged = false;
        ui.add_enabled_ui(!read_only, |ui| {
            ui.checkbox(&mut detection.enabled, "Detect touching faces between bodies (needed before Run)");
            ui.horizontal(|ui| {
                ui.label("Tolerance");
                tol_dragged = ui.add(egui::DragValue::new(&mut detection.tolerance_mm).speed(0.001).range(0.0..=10.0).suffix(" mm")).dragged();
            });
        });
        if detection != def.contact_detection && !read_only && !tol_dragged {
            rpc.send(ClientRequest::SetSimulationContactDetection { detection });
        }
        let tab = ui_state.snapshot.active_tab_id;
        let several = def.bodies.len() > 1;
        let detected = several && def.contact_detection.enabled && !contacts_outdated(ui_state);
        ui.horizontal(|ui| {
            let can_detect = !read_only && several && !is_running(&ui_state.snapshot);
            if ui
                .add_enabled(can_detect, egui::Button::new("Detect contacts"))
                .on_hover_text("Find touching faces between the study bodies now")
                .on_disabled_hover_text("Needs at least two bodies in the study")
                .clicked()
            {
                rpc.send(ClientRequest::DetectSimulationContacts { tab_id: tab });
            }
            if !several {
                ui.weak("One body: no contacts needed");
            } else if detected {
                ui.colored_label(OK_GREEN, "Detected");
            } else if def.contact_detection.enabled {
                ui.colored_label(STALE_AMBER, "Not detected for the current bodies");
            }
        });
        if def.contacts.is_empty() {
            ui.weak(if detected { "No touching faces found." } else { "No contacts yet: press Detect contacts or add one." });
        }
        let mut changed: Option<SimContact> = None;
        let mut hovered: Option<u64> = None;
        let mut delete_contact: Option<u64> = None;
        for c in &def.contacts {
            let side = |faces: &[SimFaceRef]| faces.first().map(|f| body_name(&ui_state.snapshot, f.body)).unwrap_or_else(|| "?".into());
            let tag = if c.auto_detected { " (auto-detected)" } else { "" };
            let row = ui.vertical(|ui| {
                ui.horizontal(|ui| {
                    ui.label(format!("{} - {}{tag}", side(&c.faces_a), side(&c.faces_b)));
                    if ui.add_enabled(!read_only, egui::Button::new("[x]").small()).on_hover_text("Delete contact").clicked() {
                        delete_contact = Some(c.id);
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    for kind in [SimContactKind::Bonded, SimContactKind::NoSeparation] {
                        if ui.add_enabled(!read_only, egui::SelectableLabel::new(c.kind == kind, contact_kind_name(kind))).clicked() && c.kind != kind {
                            changed = Some(SimContact { kind, ..c.clone() });
                        }
                    }
                });
            });
            if ui.rect_contains_pointer(row.response.rect) {
                hovered = Some(c.id);
            }
        }
        if ui.add_enabled(!read_only && several, egui::Button::new("Add contact")).on_hover_text("Pick the faces of both sides in the viewport").clicked()
            && !read_only
        {
            ui_state.simulation_tab.editor = Some(SimItemEditor::new_contact(&def));
            ui_state.selected_faces.clear();
            sync_face_highlight(ui_state);
        }
        if !read_only {
            if let Some(contact) = changed {
                rpc.send(ClientRequest::UpsertSimulationContact { contact });
            }
            if let Some(id) = delete_contact {
                rpc.send(ClientRequest::DeleteSimulationItem { id });
            }
        }
        highlight_contact(ui_state, &def, hovered);
        ui.separator();

        // Mesh.
        ui.label(egui::RichText::new("Mesh").strong());
        let mut mesh: SimMeshSettings = def.mesh.clone();
        let mut refinement_edit: Option<SimItemEditor> = None;
        let refinement_size = mesh.element_size_mm.unwrap_or_else(|| default_element_size(ui_state)) / 2.0;
        let mut auto = mesh.element_size_mm.is_none();
        let mut size_resp: Option<egui::Response> = None;
        ui.add_enabled_ui(!read_only, |ui| {
            if ui.checkbox(&mut auto, "Automatic element size").changed() {
                mesh.element_size_mm = if auto { None } else { Some(default_element_size(ui_state)) };
            }
            if let Some(size) = &mut mesh.element_size_mm {
                ui.horizontal(|ui| {
                    ui.label("Element size");
                    size_resp = Some(ui.add(egui::DragValue::new(size).speed(0.05).range(0.01..=1.0e4).suffix(" mm")));
                });
            }
            ui.checkbox(&mut mesh.quadratic, "Quadratic elements (10-node)");
            // Local refinements: edited in the face editor, removed here.
            if mesh.refinements.is_empty() {
                ui.weak("No refinements");
            }
            let mut remove: Option<usize> = None;
            for (i, r) in mesh.refinements.iter().enumerate() {
                ui.horizontal(|ui| {
                    ui.label(format!("Refinement {} ({} face(s), {} mm)", i + 1, r.faces.len(), format_value(r.element_size_mm)));
                    if ui.small_button("Edit").clicked() {
                        refinement_edit = SimItemEditor::from_refinement(&def, i);
                    }
                    if ui.small_button("Remove").on_hover_text("Remove this refinement").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                mesh.refinements.remove(i);
            }
            if ui.add_enabled(def.source.is_some(), egui::Button::new("Add refinement")).on_hover_text("Smaller elements on picked faces").clicked() {
                refinement_edit = Some(SimItemEditor::new_refinement(&def, refinement_size));
            }
        });
        if let Some(ed) = refinement_edit.filter(|_| !read_only) {
            ui_state.simulation_tab.editor = Some(ed);
            ui_state.selected_faces.clear();
            sync_face_highlight(ui_state);
        }
        let dragging = size_resp.as_ref().is_some_and(|r| r.dragged());
        if mesh != def.mesh && !read_only && !dragging {
            rpc.send(ClientRequest::SetSimulationMesh { mesh: mesh.clone() });
            if let Some(d) = &mut ui_state.snapshot.simulation {
                d.mesh = mesh;
            }
        }
        draw_mesh_status(ui, ui_state, rpc);
        ui.separator();

        // Problems, missing steps (mesh, contacts) + run.
        let problems = blocking_problems(ui_state, &def);
        let steps = run_steps_missing(ui_state);
        if !problems.is_empty() {
            ui.label(egui::RichText::new("Problems").strong());
            for p in &problems {
                ui.colored_label(ERROR_RED, format!("- {p}"));
            }
        } else if !steps.is_empty() {
            ui.label(egui::RichText::new("Before running").strong());
            for s in &steps {
                ui.colored_label(STALE_AMBER, format!("- {s}"));
            }
        } else {
            ui.colored_label(OK_GREEN, "Ready to run");
        }
        ui.horizontal(|ui| {
            run_button(ui, ui_state, rpc, "Run study");
            stop_button(ui, ui_state, rpc);
        });
    });
}

/// Highlights the faces of the hovered contact row (not while the editor owns the highlight).
fn highlight_contact(ui: &mut ClientUiState, def: &SimulationDef, hovered: Option<u64>) {
    if ui.simulation_tab.editor.is_some() || ui.simulation_tab.hovered_contact == hovered {
        return;
    }
    ui.simulation_tab.hovered_contact = hovered;
    ui.selected_faces = hovered
        .and_then(|id| def.contacts.iter().find(|c| c.id == id))
        .map(|c| c.faces_a.iter().chain(&c.faces_b).map(face_key).collect())
        .unwrap_or_default();
    ui.geometry_dirty = true;
    ui.overlay_dirty = true;
}

/// Mesh button, mesh state and counts, "Show mesh" (Mesh section of the panel).
fn draw_mesh_status(ui: &mut egui::Ui, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(def) = ui_state.snapshot.simulation.clone() else { return };
    let tab = ui_state.snapshot.active_tab_id;
    // A mesh the node already holds (e.g. made before this client connected) counts as meshed
    // with the current settings.
    if mesh_preview(&ui_state.snapshot).is_some() && !ui_state.simulation_tab.meshed_settings.contains_key(&tab) {
        ui_state.simulation_tab.meshed_settings.insert(tab, def.mesh.clone());
    }
    let can_mesh = !ui_state.is_read_only() && !is_running(&ui_state.snapshot) && def.source.is_some() && !def.bodies.is_empty();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(can_mesh, egui::Button::new("Mesh"))
            .on_hover_text("Mesh the study bodies on the node (needed before Run)")
            .on_disabled_hover_text("Pick a model and put bodies in the study first")
            .clicked()
        {
            ui_state.simulation_tab.meshed_settings.insert(tab, def.mesh.clone());
            rpc.send(ClientRequest::MeshSimulation { tab_id: tab });
        }
        match mesh_state(ui_state) {
            MeshState::Ready => ui.colored_label(OK_GREEN, "Meshed"),
            MeshState::OutOfDate => ui.colored_label(STALE_AMBER, "Mesh out of date: mesh again"),
            MeshState::Missing => ui.weak("Not meshed"),
        };
    });
    if let Some(m) = mesh_preview(&ui_state.snapshot) {
        ui.weak(format!("{} nodes, {} elements ({} ms)", m.node_count(), m.element_count(), format_value(m.mesh_ms)));
        let before = ui_state.simulation_tab.show_mesh;
        ui.checkbox(&mut ui_state.simulation_tab.show_mesh, "Show mesh").on_hover_text("Draw the mesh instead of the model while no results are shown");
        if before != ui_state.simulation_tab.show_mesh {
            ui_state.geometry_dirty = true;
            ui_state.overlay_dirty = true;
        }
    }
}

fn default_element_size(ui: &ClientUiState) -> f64 {
    model_bounds(ui).map_or(2.0, |b| ((b.extents().length() / 20.0) as f64).max(0.01))
}

/// The fixture / load editor window (faces are picked in the viewport).
pub fn draw_editor(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(mut ed) = ui_state.simulation_tab.editor.take() else { return };
    let read_only = ui_state.is_read_only();
    let mut keep = true;
    let mut ok = false;
    let title = format!("{}{}", ed.title(), if ed.id == 0 { "" } else { " (edit)" });
    egui::Window::new(title).id(egui::Id::new("sim_item_editor")).default_pos(crate::widgets::dialog_pos(ctx)).resizable(true).min_size(crate::widgets::DIALOG_MIN_SIZE).collapsible(false).show_dialog(ctx, |ui| {
        ui.add_enabled_ui(!read_only, |ui| {
            if !matches!(ed.kind, SimEditorKind::Contact { .. } | SimEditorKind::Refinement { .. }) {
                ui.horizontal(|ui| {
                    ui.label("Name");
                    ui.text_edit_singleline(&mut ed.name);
                });
            }
            if let SimEditorKind::Contact { kind, .. } = &mut ed.kind {
                ui.horizontal(|ui| {
                    for k in [SimContactKind::Bonded, SimContactKind::NoSeparation] {
                        ui.radio_value(kind, k, contact_kind_name(k));
                    }
                });
            }
            if let SimEditorKind::Fixture(kind) = &mut ed.kind {
                ui.horizontal_wrapped(|ui| {
                    for k in [SimFixtureKind::Fixed, SimFixtureKind::Pinned, SimFixtureKind::Roller] {
                        if ui.radio(*kind == k, fixture_kind_name(&k)).clicked() {
                            *kind = k;
                        }
                    }
                    let prescribed = matches!(kind, SimFixtureKind::PrescribedDisplacement { .. });
                    if ui.radio(prescribed, "Prescribed displacement").clicked() && !prescribed {
                        *kind = SimFixtureKind::PrescribedDisplacement { displacement_mm: [Some(0.0); 3] };
                    }
                });
                // Each component is prescribed (value, mm) or free.
                if let SimFixtureKind::PrescribedDisplacement { displacement_mm } = kind {
                    for (axis, c) in ["X", "Y", "Z"].iter().zip(displacement_mm.iter_mut()) {
                        ui.horizontal(|ui| {
                            let mut set = c.is_some();
                            if ui.checkbox(&mut set, format!("Set {axis}")).changed() {
                                *c = set.then_some(0.0);
                            }
                            match c {
                                Some(v) => {
                                    ui.add(egui::DragValue::new(v).speed(0.01).suffix(" mm"));
                                }
                                None => {
                                    ui.weak("free");
                                }
                            }
                        });
                    }
                }
            }
        });
        let chips = |faces: &[SimFaceRef]| -> Vec<String> { faces.iter().map(|f| face_label(&ui_state.snapshot, f)).collect() };
        if let SimEditorKind::Contact { faces_b, b_focused, .. } = &mut ed.kind {
            // Two boxes; one of them (or none) has focus.
            let hint = "Click faces in the viewport to add them.";
            let a_chips = chips(&ed.faces);
            let (a_clicked, a_removed) = crate::feature_dialogs::selection_box(ui, "Side A", ed.faces_focused && !*b_focused, &a_chips, hint);
            let b_chips = chips(faces_b);
            let (b_clicked, b_removed) = crate::feature_dialogs::selection_box(ui, "Side B", ed.faces_focused && *b_focused, &b_chips, hint);
            if let Some(i) = a_removed {
                ed.faces.remove(i);
            } else if a_clicked {
                ed.faces_focused = !(ed.faces_focused && !*b_focused);
                *b_focused = false;
            }
            if let Some(i) = b_removed {
                faces_b.remove(i);
            } else if b_clicked {
                ed.faces_focused = !(ed.faces_focused && *b_focused);
                *b_focused = true;
            }
        } else {
            let (clicked, removed) =
                crate::feature_dialogs::selection_box(ui, "Faces", ed.faces_focused, &chips(&ed.faces), "Click faces in the viewport to add them.");
            if let Some(i) = removed {
                ed.faces.remove(i);
            } else if clicked {
                ed.faces_focused = !ed.faces_focused;
            }
        }
        ui.add_enabled_ui(!read_only, |ui| match &mut ed.kind {
            SimEditorKind::Fixture(_) | SimEditorKind::Contact { .. } => {}
            SimEditorKind::Refinement { element_size_mm, .. } => {
                ui.horizontal(|ui| {
                    ui.label("Element size");
                    ui.add(egui::DragValue::new(element_size_mm).speed(0.01).range(0.001..=1.0e4).suffix(" mm"));
                });
                ui.weak("Elements on these faces are no larger than this.");
            }
            SimEditorKind::Force { along_normal, dir, magnitude_n } => {
                ui.horizontal(|ui| {
                    ui.radio_value(along_normal, true, "Normal to faces");
                    ui.radio_value(along_normal, false, "Direction");
                });
                if !*along_normal {
                    ui.horizontal(|ui| {
                        for (axis, c) in ["X", "Y", "Z"].iter().zip(dir.iter_mut()) {
                            ui.label(*axis);
                            ui.add(egui::DragValue::new(c).speed(0.05));
                        }
                        if ui.small_button("Reverse").clicked() {
                            *dir = dir.map(|c| if c == 0.0 { 0.0 } else { -c });
                        }
                    });
                }
                ui.horizontal(|ui| {
                    ui.label("Magnitude");
                    ui.add(egui::DragValue::new(magnitude_n).speed(1.0).suffix(" N"));
                });
            }
            SimEditorKind::Pressure { pressure_mpa } => {
                ui.horizontal(|ui| {
                    ui.label("Pressure");
                    ui.add(egui::DragValue::new(pressure_mpa).speed(0.01).suffix(" MPa"));
                });
                ui.weak("Positive pushes into the body.");
            }
        });
        if let Some(p) = ed.problem() {
            ui.weak(p);
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui.add_enabled(!read_only && ed.problem().is_none(), egui::Button::new("OK")).clicked() {
                ok = true;
            }
            if ui.button("Cancel").clicked() {
                keep = false;
            }
        });
    });
    if ok
        && let Some(req) = ed.request()
    {
        rpc.send(req);
        keep = false;
    }
    if keep {
        ui_state.simulation_tab.editor = Some(ed);
        sync_face_highlight(ui_state);
    } else {
        ui_state.selected_faces.clear();
        ui_state.geometry_dirty = true;
        ui_state.overlay_dirty = true;
    }
}

fn paint_legend(ui: &mut egui::Ui, legend: &SimLegend, stale: bool) {
    let title = format!("{} ({}){}", legend.quantity.label(), legend.unit(), if stale { " - stale" } else { "" });
    ui.label(egui::RichText::new(title).strong());
    let (w, h) = (230.0_f32, 14.0_f32);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    let n = 48;
    for i in 0..n {
        let x0 = rect.left() + w * i as f32 / n as f32;
        let x1 = rect.left() + w * (i + 1) as f32 / n as f32;
        let c = sim_colormap((i as f32 + 0.5) / n as f32);
        ui.painter().rect_filled(egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x1 + 0.5, rect.bottom())), 0.0, color32(c));
    }
    ui.painter().rect_stroke(rect, 0.0, egui::Stroke::new(1.0_f32, egui::Color32::from_gray(30)), egui::StrokeKind::Middle);
    let ticks = legend.ticks(5);
    let (tr, _) = ui.allocate_exact_size(egui::vec2(w, 14.0), egui::Sense::hover());
    for (i, (v, _)) in ticks.iter().enumerate() {
        let t = i as f32 / (ticks.len() - 1) as f32;
        let align = if i == 0 { egui::Align2::LEFT_TOP } else if i + 1 == ticks.len() { egui::Align2::RIGHT_TOP } else { egui::Align2::CENTER_TOP };
        ui.painter().text(
            egui::pos2(tr.left() + w * t, tr.top()),
            align,
            format_value(*v as f64),
            egui::FontId::monospace(10.0),
            ui.visuals().text_color(),
        );
    }
}

/// Colour limits of the shown quantity: Auto (the values' range) or Custom min / max.
fn draw_color_limits(ui: &mut egui::Ui, st: &mut SimulationTabState, bodies: &[inventia_protocol::SimBodyResult]) {
    let auto = sim_legend(bodies, st.quantity);
    let q = st.quantity;
    let mut custom = st.color_ranges.contains_key(&q);
    ui.horizontal(|ui| {
        ui.label("Colour limits");
        ui.radio_value(&mut custom, false, "Auto");
        ui.radio_value(&mut custom, true, "Custom");
    });
    if !custom {
        st.color_ranges.remove(&q);
        return;
    }
    let (mut min, mut max) = st.color_ranges.get(&q).copied().unwrap_or((auto.min, auto.max));
    let speed = ((auto.max - auto.min).abs() / 200.0).max(1e-6) as f64;
    ui.horizontal(|ui| {
        ui.label("Min");
        ui.add(egui::DragValue::new(&mut min).speed(speed).range(f32::MIN..=max).suffix(format!(" {}", q.unit())));
        ui.label("Max");
        ui.add(egui::DragValue::new(&mut max).speed(speed).range(min..=f32::MAX).suffix(format!(" {}", q.unit())));
    });
    st.color_ranges.insert(q, (min, max));
}

/// Deformation scale choice: Auto (showing its value), True scale (1×) or Custom (a number).
fn draw_deformation_scale(ui: &mut egui::Ui, st: &mut SimulationTabState, auto: f32) {
    let mut kind = match st.deformation_scale {
        DeformationScale::Auto => 0,
        DeformationScale::TrueScale => 1,
        DeformationScale::Custom(_) => 2,
    };
    ui.horizontal(|ui| {
        ui.add_space(12.0);
        ui.radio_value(&mut kind, 0, format!("Auto (× {})", format_value(auto as f64)));
        ui.radio_value(&mut kind, 1, "True scale (1×)");
        ui.radio_value(&mut kind, 2, "Custom scale");
    });
    st.deformation_scale = match (kind, st.deformation_scale) {
        (0, _) => DeformationScale::Auto,
        (1, _) => DeformationScale::TrueScale,
        (_, DeformationScale::Custom(s)) => DeformationScale::Custom(s),
        // Custom starts from the scale that was drawn.
        (_, DeformationScale::TrueScale) => DeformationScale::Custom(1.0),
        (_, DeformationScale::Auto) => DeformationScale::Custom(auto),
    };
    if let DeformationScale::Custom(s) = &mut st.deformation_scale {
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label("Scale ×");
            let speed = (*s as f64 * 0.01).max(0.01);
            ui.add(egui::DragValue::new(s).speed(speed).range(0.0..=1.0e9));
        });
    }
}

/// Run status, colour legend, maxima / safety factor and display options.
pub fn draw_results_window(ctx: &egui::Context, ui_state: &mut ClientUiState, rpc: &RpcClientHandle) {
    let Some(run) = ui_state.snapshot.simulation_run.clone() else { return };
    egui::Window::new("Results")
        .id(egui::Id::new("sim_results_window"))
        .open_at(ctx, egui::Id::new("sim_results_window"), egui::Align2::RIGHT_BOTTOM, egui::vec2(-12.0, -40.0))
        .resizable(true)
        .min_size(crate::widgets::DIALOG_MIN_SIZE)
        .collapsible(true)
        .show_dialog(ctx, |ui| {
            let stale = matches!(run.status, SimulationStatus::Stale);
            match &run.status {
                SimulationStatus::NotRun => {
                    ui.weak("Not run yet. Complete the study and press Run.");
                }
                SimulationStatus::Running { progress, stage } => {
                    ui.add(egui::ProgressBar::new(progress.clamp(0.0, 1.0)).desired_width(230.0).text(format!("{stage} {:.0}%", progress * 100.0)));
                    stop_button(ui, ui_state, rpc);
                }
                SimulationStatus::Done => {
                    ui.colored_label(OK_GREEN, "Done: results are up to date");
                }
                SimulationStatus::Stale => {
                    ui.colored_label(STALE_AMBER, "Results are out of date: the model or the study changed. Run again.");
                }
                SimulationStatus::Error { message } => {
                    ui.colored_label(ERROR_RED, format!("Run failed: {message}"));
                }
                SimulationStatus::Meshed => {
                    ui.weak("Meshed. Press Run to solve.");
                }
                SimulationStatus::Cancelled => {
                    ui.colored_label(STALE_AMBER, "Stopped. Press Run to start again.");
                }
            }
            let Some(res) = &run.results else { return };
            ui.separator();
            let st = &mut ui_state.simulation_tab;
            let before = (st.quantity, st.show_results, st.deformed, st.deformation_scale, st.show_mesh_edges, st.show_glyphs, st.color_ranges.clone());
            ui.horizontal(|ui| {
                for q in [SimQuantity::VonMises, SimQuantity::VonMisesElement, SimQuantity::Displacement] {
                    let label = match q {
                        SimQuantity::VonMises => "Stress",
                        SimQuantity::VonMisesElement => "Stress (element)",
                        SimQuantity::Displacement => "Displacement",
                    };
                    ui.selectable_value(&mut st.quantity, q, label);
                }
            });
            if st.show_results {
                paint_legend(ui, &display_legend(&res.bodies, st), stale);
                draw_color_limits(ui, st, &res.bodies);
            }
            ui.separator();
            ui.label(format!("Max displacement: {} mm", format_value(res.max_displacement_mm)));
            ui.label(format!("Max von Mises stress: {} MPa", format_value(res.max_von_mises_mpa)));
            let sf_text = format!("Min safety factor: {}", safety_factor_text(res.min_safety_factor));
            match res.min_safety_factor {
                Some(sf) if sf < 1.0 => ui.colored_label(ERROR_RED, format!("{sf_text} (yields)")),
                _ => ui.label(sf_text),
            };
            if res.bodies.len() > 1 {
                for b in &res.bodies {
                    ui.weak(format!(
                        "  {}: {} mm, {} MPa, SF {}",
                        body_name(&ui_state.snapshot, b.body),
                        format_value(b.max_displacement_mm),
                        format_value(b.max_von_mises_mpa),
                        safety_factor_text(b.safety_factor)
                    ));
                }
            }
            ui.weak(format!("{} nodes, {} elements, {} ms", res.node_count, res.element_count, format_value(res.solve_ms)));
            ui.separator();
            let st = &mut ui_state.simulation_tab;
            ui.checkbox(&mut st.show_results, "Show results");
            ui.checkbox(&mut st.deformed, "Deformed shape");
            if st.deformed {
                draw_deformation_scale(ui, st, auto_deformation_scale(&res.bodies));
            }
            ui.checkbox(&mut st.show_mesh_edges, "Mesh edges");
            ui.checkbox(&mut st.show_glyphs, "Fixture and load glyphs");
            if ui.checkbox(&mut st.probe, "Probe values under the cursor").on_hover_text("Hover the result surface to read the value").changed() && !st.probe {
                st.probe_reading = None;
            }
            if before != (st.quantity, st.show_results, st.deformed, st.deformation_scale, st.show_mesh_edges, st.show_glyphs, st.color_ranges.clone()) {
                ui_state.geometry_dirty = true;
                ui_state.overlay_dirty = true;
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::LauncherState;
    use crate::profiler_window::ProfilerTelemetry;
    use crate::test_ui::UiHarness;
    use crate::ui_panels::draw_ui;
    use inventia_protocol::{CatalogPartEntry, FaceDescriptor, FaceSurfaceKind, SimBodyResult, SimulationRun, StudioTabSummary};
    use inventia_render::OrbitCamera;

    const PLATE: SimBodyRef = SimBodyRef::Part { part_id: 1 };

    /// Box 0..20 x 0..10 x 0..5 (part 1, "Beam") with faces: 1 = x=0 end, 2 = x=20 end,
    /// 3 = top (z=5).
    fn beam() -> PartBody {
        let mut positions = Vec::new();
        let mut ids = Vec::new();
        let mut indices = Vec::new();
        let mut quad = |face: u32, q: [[f32; 3]; 4]| {
            let b = positions.len() as u32;
            positions.extend_from_slice(&q);
            ids.extend_from_slice(&[face; 4]);
            indices.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
        };
        quad(1, [[0.0, 0.0, 0.0], [0.0, 0.0, 5.0], [0.0, 10.0, 5.0], [0.0, 10.0, 0.0]]);
        quad(2, [[20.0, 0.0, 0.0], [20.0, 10.0, 0.0], [20.0, 10.0, 5.0], [20.0, 0.0, 5.0]]);
        quad(3, [[0.0, 0.0, 5.0], [20.0, 0.0, 5.0], [20.0, 10.0, 5.0], [0.0, 10.0, 5.0]]);
        let plane = |id, o: [f64; 3], n: [f64; 3]| FaceDescriptor {
            face_id: id,
            kind: FaceSurfaceKind::Plane { origin: DVec3::from_array(o), normal: DVec3::from_array(n) },
            area_mm2: 50.0,
        };
        let mesh = BRepSceneMesh {
            normals: vec![[0.0, 0.0, 1.0]; positions.len()],
            positions_mm: positions,
            vertex_face_ids: ids,
            indices,
            faces: vec![plane(1, [0.0, 5.0, 2.5], [-1.0, 0.0, 0.0]), plane(2, [20.0, 5.0, 2.5], [1.0, 0.0, 0.0]), plane(3, [10.0, 5.0, 5.0], [0.0, 0.0, 1.0])],
            edges: Vec::new(),
            bounds: Some(Aabb3 { min: Vec3::ZERO, max: Vec3::new(20.0, 10.0, 5.0) }),
            ..Default::default()
        };
        PartBody {
            part_id: 1,
            name: "Beam".into(),
            color_rgba: [0.7, 0.7, 0.7, 1.0],
            visible: true,
            mesh: mesh.into(),
            material: Some(inventia_protocol::PartMaterial::steel()),
            mass_props: Default::default(),
            transparent: false,
            mate_references: Vec::new(),
            info: Default::default(),
        }
    }

    /// Active tab "Simulation 1" (id 3) with no model picked; "Part Studio 1" (id 1) holds the beam.
    fn sim_state() -> ClientUiState {
        let mut ui = ClientUiState::new("127.0.0.1:9099");
        let s = &mut ui.snapshot;
        s.tabs = vec![
            StudioTabSummary { id: 1, name: "Part Studio 1".into(), kind: StudioTabKind::PartStudio },
            StudioTabSummary { id: 2, name: "Assembly 1".into(), kind: StudioTabKind::Assembly },
            StudioTabSummary { id: 3, name: "Simulation 1".into(), kind: StudioTabKind::Simulation },
        ];
        s.active_tab_id = 3;
        s.part_catalog = vec![CatalogPartEntry { tab_id: 1, tab_name: "Part Studio 1".into(), part: beam(), instance_id: None }];
        s.simulation = Some(SimulationDef::default());
        s.simulation_run = Some(SimulationRun::default());
        ui
    }

    /// The study after the model is picked: the source parts ride in the snapshot.
    fn with_source(mut ui: ClientUiState) -> ClientUiState {
        ui.snapshot.parts = vec![beam()];
        ui.snapshot.simulation.as_mut().unwrap().source = Some(SimulationSource::PartStudio { tab_id: 1 });
        ui
    }

    fn face(face_id: u32) -> SimFaceRef {
        SimFaceRef { body: PLATE, face_id }
    }

    /// A complete cantilever study: steel beam, fixed at face 1, 100 N down on face 2.
    fn complete(mut ui: ClientUiState) -> ClientUiState {
        let d = ui.snapshot.simulation.as_mut().unwrap();
        d.bodies = vec![SimBody { body: PLATE, material: Some(SimMaterial::steel()) }];
        d.fixtures = vec![SimFixture { id: 10, name: "Wall".into(), kind: SimFixtureKind::Fixed, faces: vec![face(1)] }];
        d.loads = vec![SimLoad {
            id: 11,
            name: "Tip".into(),
            kind: SimLoadKind::Force { faces: vec![face(2)], direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] }, magnitude_n: 100.0 },
        }];
        ui
    }

    /// One tet "result" spanning the beam's top and end, with stresses 10..40 MPa.
    fn results_fixture() -> SimulationResults {
        let mut b = SimBodyResult {
            node_positions_mm: vec![[0.0, 0.0, 5.0], [20.0, 0.0, 5.0], [20.0, 10.0, 5.0], [20.0, 0.0, 0.0]],
            node_displacements_mm: vec![[0.0; 3], [0.0, 0.0, -0.2], [0.0, 0.0, -0.2], [0.0, 0.0, -0.1]],
            node_von_mises_mpa: vec![40.0, 10.0, 12.0, 20.0],
            element_von_mises_mpa: vec![47.0],
            surface_triangles: vec![[0, 1, 2], [1, 3, 2]],
            surface_triangle_elements: vec![0, 0],
            surface_triangle_face_ids: vec![3, 2],
            ..SimBodyResult::empty(PLATE)
        };
        b.compute_extrema(235.0);
        SimulationResults::from_bodies(vec![b], 12.0)
    }

    struct Env {
        cam: OrbitCamera,
        launcher: LauncherState,
        telemetry: ProfilerTelemetry,
        rpc: RpcClientHandle,
    }

    fn env() -> Env {
        let mut launcher = LauncherState::load();
        launcher.in_launcher = false;
        Env { cam: OrbitCamera::default(), launcher, telemetry: ProfilerTelemetry::new(), rpc: RpcClientHandle::detached_for_test() }
    }

    fn sent(rpc: &RpcClientHandle) -> Vec<ClientRequest> {
        rpc.take_queued().0
    }

    /// `reqs` holds a request equal to `want` (`ClientRequest` has no `PartialEq`).
    fn has(reqs: &[ClientRequest], want: &ClientRequest) -> bool {
        let w = format!("{want:?}");
        reqs.iter().any(|r| format!("{r:?}") == w)
    }

    /// Clicks the viewport (through `viewport_input`) where `at` projects, the camera looking
    /// at it from outside the face it lies on.
    fn click_face(ui: &mut ClientUiState, e: &mut Env, at: [f64; 3]) {
        let vp = inventia_math::Vec2::new(1280.0, 800.0);
        let from = if at[0] >= 20.0 { Vec3::new(1.0, 0.2, 0.3) } else { Vec3::new(0.3, 0.2, 1.0) };
        e.cam.orthographic = false;
        e.cam.target = Vec3::new(10.0, 5.0, 2.5);
        e.cam.distance_mm = 120.0;
        e.cam.set_view_direction(from);
        let (px, _) = e.cam.project_world_to_screen(DVec3::from_array(at), vp).expect("face centre on screen");
        crate::viewport_input::handle_viewport_left_down(ui, &e.rpc, &mut e.cam, px, vp, 0.1);
        crate::viewport_input::handle_viewport_left_up(ui, &e.rpc, 0.1);
    }

    #[test]
    fn a_simulation_tab_shows_the_study_ui_and_keeps_the_viewport() {
        let mut ui = sim_state();
        let mut e = env();
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry));
        for text in ["Simulation", "Model", "Bodies and materials", "Fixtures", "Loads", "Contacts", "Mesh", "Run study", "No model selected"] {
            assert!(h.has_text(text), "missing {text:?}");
        }
        assert!(h.find_exact("Extrude").is_none() && !h.has_text("Features ("), "no Part Studio tools / tree in a study");
        assert!(h.has_text("View ▼") && h.find_exact("Fit").is_some(), "the 3D view buttons stay");
        assert!(!h.has_text("Export DXF..."), "not a drawing");
        // Picking the model sends SetSimulationSource.
        sent(&e.rpc);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.click_text("(pick a model)", &mut draw);
        h.click_exact_text("Part Studio 1", &mut draw);
        drop(draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::SetSimulationSource { source: SimulationSource::PartStudio { tab_id: 1 } }));
    }

    #[test]
    fn a_material_is_assigned_per_body() {
        let mut ui = with_source(sim_state());
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Beam"));
        sent(&e.rpc);
        h.click_exact_text(EXCLUDED, &mut draw);
        h.click_exact_text("Steel S235", &mut draw);
        drop(draw);
        assert!(
            has(&sent(&e.rpc), &ClientRequest::UpsertSimulationBody { body: SimBody { body: PLATE, material: Some(SimMaterial::steel()) } }),
            "choosing Steel puts the body in the study with that material"
        );
        assert!(has(&material_request(&ui, PLATE, EXCLUDED).into_iter().collect::<Vec<_>>(), &ClientRequest::DeleteSimulationBody { body: PLATE }));
        let abs = ClientRequest::UpsertSimulationBody { body: SimBody { body: PLATE, material: Some(SimMaterial::abs()) } };
        assert!(has(&material_request(&ui, PLATE, "ABS").into_iter().collect::<Vec<_>>(), &abs));
    }

    #[test]
    fn a_study_body_shows_its_part_material_and_can_override_it_from_the_library() {
        let mut ui = with_source(sim_state());
        // In the study without its own material: the box names the part's material.
        ui.snapshot.simulation.as_mut().unwrap().bodies = vec![SimBody { body: PLATE, material: None }];
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.find_exact("Part material (Steel S235)").is_some(), "the beam's part material is shown by default");
        assert!(h.has_text("yield 235.0 MPa"),"the effective (part) material values are listed");
        sent(&e.rpc);
        // The list is the shared part material library.
        h.click_exact_text("Part material (Steel S235)", &mut draw);
        for m in inventia_protocol::PartMaterial::library().iter().take(10) {
            assert!(h.find_exact(&m.name).is_some(), "missing {}", m.name);
        }
        h.click_exact_text("Titanium Ti-6Al-4V", &mut draw);
        drop(draw);
        let ti = inventia_protocol::PartMaterial::library_material("Titanium Ti-6Al-4V").unwrap();
        assert!(has(&sent(&e.rpc), &ClientRequest::UpsertSimulationBody { body: SimBody { body: PLATE, material: Some(ti) } }), "study-only override");
        // Back to the part material: the study material is cleared.
        assert!(has(
            &material_request(&ui, PLATE, PART_MATERIAL).into_iter().collect::<Vec<_>>(),
            &ClientRequest::UpsertSimulationBody { body: SimBody { body: PLATE, material: None } }
        ));
    }

    #[test]
    fn a_fixture_is_added_by_clicking_faces_in_the_viewport() {
        let mut ui = with_source(sim_state());
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        h.click_exact_text("Add fixture", &mut draw);
        assert!(h.has_text("Faces: 0 selected") && h.has_text("Click faces in the viewport"), "a selection box, not a list of faces");
        assert!(!h.has_text("face 1") && !h.has_text("face 3"), "faces are not listed to pick from");
        drop(draw);
        // Click the top face (3) in the viewport: it lands in the box and is highlighted.
        click_face(&mut ui, &mut e, [10.0, 5.0, 5.0]);
        assert_eq!(ui.simulation_tab.editor.as_ref().unwrap().faces, vec![face(3)]);
        assert_eq!(ui.selected_faces, vec![FaceKey::part(1, 3)], "picked faces are highlighted");
        // A second click on the same face removes it, a click on another adds that one.
        click_face(&mut ui, &mut e, [10.0, 5.0, 5.0]);
        assert!(ui.simulation_tab.editor.as_ref().unwrap().faces.is_empty());
        click_face(&mut ui, &mut e, [10.0, 5.0, 5.0]);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Faces: 1 selected") && h.has_text("Beam face 3 [X]"));
        sent(&e.rpc);
        h.click_exact_text("OK", &mut draw);
        drop(draw);
        let reqs = sent(&e.rpc);
        assert!(
            has(&reqs, &ClientRequest::UpsertSimulationFixture {
                fixture: SimFixture { id: 0, name: "Fixture 1".into(), kind: SimFixtureKind::Fixed, faces: vec![face(3)] }
            }),
            "{reqs:?}"
        );
        assert!(ui.simulation_tab.editor.is_none() && ui.selected_faces.is_empty(), "OK closes the editor");
    }

    #[test]
    fn unfocused_face_box_leaves_viewport_clicks_alone() {
        let mut ui = with_source(sim_state());
        let mut e = env();
        let mut ed = SimItemEditor::new_fixture(ui.snapshot.simulation.as_ref().unwrap());
        ed.faces_focused = false;
        ui.simulation_tab.editor = Some(ed);
        click_face(&mut ui, &mut e, [10.0, 5.0, 5.0]);
        assert!(ui.simulation_tab.editor.as_ref().unwrap().faces.is_empty());
    }

    #[test]
    fn a_force_and_a_pressure_go_on_clicked_faces_with_direction_and_magnitude() {
        let mut ui = with_source(sim_state());
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        h.click_exact_text("Add force", &mut draw);
        assert!(h.has_text("Normal to faces") && h.has_text("Magnitude"));
        h.click_exact_text("Direction", &mut draw);
        drop(draw);
        click_face(&mut ui, &mut e, [20.0, 5.0, 2.5]);
        if let Some(SimItemEditor { kind: SimEditorKind::Force { dir, magnitude_n, .. }, .. }) = &mut ui.simulation_tab.editor {
            *dir = [0.0, 0.0, 1.0];
            *magnitude_n = 250.0;
        }
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        h.click_exact_text("Reverse", &mut draw);
        sent(&e.rpc);
        h.click_exact_text("OK", &mut draw);
        drop(draw);
        let force = SimLoad {
            id: 0,
            name: "Force 1".into(),
            kind: SimLoadKind::Force { faces: vec![face(2)], direction: SimForceDirection::Vector { dir: [0.0, 0.0, -1.0] }, magnitude_n: 250.0 },
        };
        let reqs = sent(&e.rpc);
        assert!(has(&reqs, &ClientRequest::UpsertSimulationLoad { load: force }), "{reqs:?}");

        // Pressure on the top face.
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        h.click_exact_text("Add pressure", &mut draw);
        drop(draw);
        click_face(&mut ui, &mut e, [10.0, 5.0, 5.0]);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        h.click_exact_text("OK", &mut draw);
        drop(draw);
        let pressure = SimLoad { id: 0, name: "Pressure 1".into(), kind: SimLoadKind::Pressure { faces: vec![face(3)], pressure_mpa: 1.0 } };
        assert!(has(&sent(&e.rpc), &ClientRequest::UpsertSimulationLoad { load: pressure }));
    }

    #[test]
    fn editing_an_existing_load_keeps_its_id_and_gravity_is_one_click() {
        let mut ui = with_source(complete(sim_state()));
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Wall (Fixed, 1 face(s))") && h.has_text("Tip: 100.0 N"));
        sent(&e.rpc);
        h.click_exact_text("Add gravity", &mut draw);
        drop(draw);
        assert!(sent(&e.rpc).iter().any(|r| matches!(r, ClientRequest::UpsertSimulationLoad { load } if load.id == 0 && matches!(load.kind, SimLoadKind::Gravity { .. }))));
        let tip = ui.snapshot.simulation.as_ref().unwrap().loads[0].clone();
        let ed = SimItemEditor::from_load(&tip).unwrap();
        assert!(has(&ed.request().into_iter().collect::<Vec<_>>(), &ClientRequest::UpsertSimulationLoad { load: tip }), "an unchanged edit round-trips");
    }

    #[test]
    fn auto_detected_contacts_are_shown_and_their_kind_can_change() {
        let mut ui = with_source(complete(sim_state()));
        let c = SimContact {
            id: 30,
            kind: SimContactKind::Bonded,
            faces_a: vec![face(2)],
            faces_b: vec![SimFaceRef { body: SimBodyRef::Part { part_id: 9 }, face_id: 4 }],
            auto_detected: true,
        };
        ui.snapshot.simulation.as_mut().unwrap().contacts = vec![c.clone()];
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Beam - Part #9 (auto-detected)"));
        sent(&e.rpc);
        h.click_exact_text("No separation", &mut draw);
        drop(draw);
        let reqs = sent(&e.rpc);
        assert!(has(&reqs, &ClientRequest::UpsertSimulationContact { contact: SimContact { kind: SimContactKind::NoSeparation, ..c } }), "{reqs:?}");
    }

    /// A prescribed-displacement fixture is picked in the fixture editor, each
    /// component set or left free, and sent in the fixture upsert.
    #[test]
    fn b4_028d_a_prescribed_displacement_fixture_is_added_and_edited() {
        let mut ui = with_source(sim_state());
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        h.click_exact_text("Add fixture", &mut draw);
        h.click_exact_text("Prescribed displacement", &mut draw);
        assert!(h.has_text("Set X") && h.has_text("Set Y") && h.has_text("Set Z"), "{:?}", h.texts_with_rects());
        // Free the Y component.
        h.click_exact_text("Set Y", &mut draw);
        drop(draw);
        click_face(&mut ui, &mut e, [20.0, 5.0, 2.5]);
        let Some(SimItemEditor { kind: SimEditorKind::Fixture(SimFixtureKind::PrescribedDisplacement { displacement_mm }), .. }) =
            &mut ui.simulation_tab.editor
        else {
            panic!("prescribed displacement editor: {:?}", ui.simulation_tab.editor)
        };
        assert_eq!(*displacement_mm, [Some(0.0), None, Some(0.0)]);
        displacement_mm[0] = Some(0.5);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        h.click_exact_text("OK", &mut draw);
        drop(draw);
        let want = SimFixture {
            id: 0,
            name: "Fixture 1".into(),
            kind: SimFixtureKind::PrescribedDisplacement { displacement_mm: [Some(0.5), None, Some(0.0)] },
            faces: vec![face(2)],
        };
        let reqs = sent(&e.rpc);
        assert!(has(&reqs, &ClientRequest::UpsertSimulationFixture { fixture: want.clone() }), "{reqs:?}");

        // Editing it keeps the kind and its id; all components free is refused.
        let mut ed = SimItemEditor::from_fixture(&SimFixture { id: 7, ..want });
        assert!(matches!(ed.kind, SimEditorKind::Fixture(SimFixtureKind::PrescribedDisplacement { .. })));
        ed.kind = SimEditorKind::Fixture(SimFixtureKind::PrescribedDisplacement { displacement_mm: [None; 3] });
        assert!(ed.problem().is_some() && ed.request().is_none());
    }

    /// A mesh refinement is added on clicked faces with its own element size and sent
    /// as the study's mesh settings; editing replaces it, deleting removes it.
    #[test]
    fn b4_028d_a_mesh_refinement_is_added_edited_and_deleted() {
        let mut ui = with_source(complete(sim_state()));
        let mut e = env();
        let mut h = UiHarness::with_size(1280.0, 1400.0);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("No refinements"), "{:?}", h.texts_with_rects());
        h.click_exact_text("Add refinement", &mut draw);
        assert!(h.has_text("Mesh refinement") && h.has_text("Faces: 0 selected"));
        drop(draw);
        click_face(&mut ui, &mut e, [10.0, 5.0, 5.0]);
        let Some(SimItemEditor { kind: SimEditorKind::Refinement { element_size_mm, .. }, faces, .. }) = &mut ui.simulation_tab.editor else {
            panic!("refinement editor: {:?}", ui.simulation_tab.editor)
        };
        assert_eq!(*faces, vec![face(3)]);
        *element_size_mm = 0.5;
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        h.click_exact_text("OK", &mut draw);
        drop(draw);
        let refined = SimMeshSettings {
            refinements: vec![inventia_protocol::SimMeshRefinement { faces: vec![face(3)], element_size_mm: 0.5 }],
            ..SimMeshSettings::default()
        };
        let reqs = sent(&e.rpc);
        assert!(has(&reqs, &ClientRequest::SetSimulationMesh { mesh: refined.clone() }), "{reqs:?}");
        assert!(ui.simulation_tab.editor.is_none());

        // The node echoes the settings: the row is listed.
        ui.snapshot.simulation.as_mut().unwrap().mesh = refined.clone();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Refinement 1 (1 face(s), 0.5000 mm)"), "{:?}", h.texts_with_rects());
        drop(draw);

        // Edit: same row, new size.
        let def = ui.snapshot.simulation.clone().unwrap();
        let mut ed = SimItemEditor::from_refinement(&def, 0).expect("row 0");
        assert_eq!(ed.faces, vec![face(3)]);
        if let SimEditorKind::Refinement { element_size_mm, .. } = &mut ed.kind {
            *element_size_mm = 0.25;
        }
        let edited = SimMeshSettings {
            refinements: vec![inventia_protocol::SimMeshRefinement { faces: vec![face(3)], element_size_mm: 0.25 }],
            ..SimMeshSettings::default()
        };
        assert!(has(&[ed.request().unwrap()], &ClientRequest::SetSimulationMesh { mesh: edited }));
        if let SimEditorKind::Refinement { element_size_mm, .. } = &mut ed.kind {
            *element_size_mm = 0.0;
        }
        assert!(ed.problem().is_some(), "a zero size is refused");

        // Delete: the settings without the row.
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        sent(&e.rpc);
        h.click_exact_text("Remove", &mut draw);
        drop(draw);
        let reqs = sent(&e.rpc);
        assert!(has(&reqs, &ClientRequest::SetSimulationMesh { mesh: SimMeshSettings::default() }), "{reqs:?}");
    }

    #[test]
    fn mesh_size_and_detection_settings_are_sent() {
        let mut ui = with_source(complete(sim_state()));
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        h.click_text("Automatic element size", &mut draw);
        let reqs = sent(&e.rpc);
        let Some(ClientRequest::SetSimulationMesh { mesh }) = reqs.iter().find(|r| matches!(r, ClientRequest::SetSimulationMesh { .. })) else {
            panic!("no SetSimulationMesh in {reqs:?}")
        };
        let size = mesh.element_size_mm.expect("a fixed size");
        assert!((size - Vec3::new(20.0, 10.0, 5.0).length() as f64 / 20.0).abs() < 1e-3, "default size from the model: {size}");
        assert!(h.has_text("Element size"));
        h.click_text("Detect touching faces", &mut draw);
        drop(draw);
        assert!(sent(&e.rpc).iter().any(|r| matches!(r, ClientRequest::SetSimulationContactDetection { detection } if !detection.enabled)));
    }

    #[test]
    fn run_needs_a_complete_study_and_sends_run_simulation() {
        let mut ui = with_source(sim_state());
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("No bodies in the study"), "problems are listed");
        sent(&e.rpc);
        h.click_exact_text("Run study", &mut draw);
        drop(draw);
        assert!(!has(&sent(&e.rpc), &ClientRequest::RunSimulation), "Run is disabled while the study has problems");

        let mut ui = complete(ui);
        let run = ui.snapshot.simulation_run.as_mut().unwrap();
        (run.mesh, run.mesh_up_to_date, run.contacts_up_to_date) = (Some(mesh_fixture()), true, true);
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Ready to run"));
        h.click_exact_text("Run", &mut draw);
        drop(draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::RunSimulation));
        // Running: progress is shown and Run is disabled.
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Running { progress: 0.4, stage: "Solving".into() }, results: None, mesh: None, ..Default::default() });
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Solving 40%"));
        h.click_exact_text("Run", &mut draw);
        drop(draw);
        assert!(!has(&sent(&e.rpc), &ClientRequest::RunSimulation));
    }

    /// A one-body mesh preview (one tet) as the node sends it after `MeshSimulation`.
    fn mesh_fixture() -> inventia_protocol::SimMeshPreview {
        inventia_protocol::SimMeshPreview {
            bodies: vec![inventia_protocol::SimBodyMesh {
                body: PLATE,
                node_positions_mm: vec![[0.0, 0.0, 5.0], [20.0, 0.0, 5.0], [20.0, 10.0, 5.0], [20.0, 0.0, 0.0]],
                display_triangles: vec![[0, 1, 2], [1, 3, 2], [0, 3, 1], [0, 2, 3]],
                element_edges: vec![[0, 1], [1, 2], [2, 0], [0, 3], [1, 3], [2, 3]],
                element_count: 1,
                node_count: 4,
            }],
            mesh_ms: 3.0,
        }
    }

    #[test]
    fn a_running_study_can_be_stopped_and_run_again() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.simulation_run =
            Some(SimulationRun { status: SimulationStatus::Running { progress: 0.5, stage: "Solving".into() }, results: Some(results_fixture()), mesh: Some(mesh_fixture()), ..Default::default() });
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Solving 50%"));
        let stops = h.texts_equal("Stop");
        assert!(stops >= 3, "Stop in the toolbar, the panel and the Results window: {stops}");
        sent(&e.rpc);
        h.click_exact_text("Run", &mut draw);
        assert!(!has(&sent(&e.rpc), &ClientRequest::RunSimulation), "Run is disabled while running");
        h.click_exact_text("Stop", &mut draw);
        drop(draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::CancelSimulation { tab_id: 3 }), "Stop cancels the active tab's job");

        // The node answers Cancelled: "Stopped", no Stop button, Run is enabled again.
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Cancelled, results: Some(results_fixture()), mesh: Some(mesh_fixture()), mesh_up_to_date: true, contacts_up_to_date: true });
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Stopped"));
        assert!(h.find_exact("Stop").is_none(), "no Stop once stopped");
        h.click_exact_text("Run", &mut draw);
        drop(draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::RunSimulation));
    }

    #[test]
    fn a_body_without_a_study_material_does_not_block_run() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.simulation.as_mut().unwrap().bodies[0].material = None;
        assert!(!ui.snapshot.simulation.as_ref().unwrap().problems().is_empty(), "the protocol still lists it");
        assert!(blocking_problems(&ui, ui.snapshot.simulation.as_ref().unwrap()).is_empty(), "the node uses the part's material");
    }

    #[test]
    fn the_study_is_meshed_before_run_and_the_mesh_is_shown() {
        let mut ui = with_source(complete(sim_state()));
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Not meshed") && h.has_text("Mesh the study (Mesh)"), "Run waits for a mesh");
        sent(&e.rpc);
        h.click_exact_text("Run", &mut draw);
        assert!(!has(&sent(&e.rpc), &ClientRequest::RunSimulation), "Run is disabled without a mesh");
        h.click_exact_text("Mesh", &mut draw);
        drop(draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::MeshSimulation { tab_id: 3 }));
        assert!(!model_hidden(&ui), "the model stays until the mesh arrives");

        // The mesh arrives: counts in the panel, the mesh replaces the model, Run is enabled.
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Meshed, results: None, mesh: Some(mesh_fixture()), mesh_up_to_date: true, contacts_up_to_date: true });
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("4 nodes, 1 elements") && h.has_text("Meshed"));
        assert!(h.has_text("Ready to run"));
        h.click_exact_text("Run", &mut draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::RunSimulation));
        drop(draw);
        assert!(mesh_shown(&ui) && model_hidden(&ui));
        let g = overlay_geometry(&mut ui).unwrap();
        assert!(g.opaque_indices.len() / 3 >= 4, "the four mesh triangles are drawn");

        // Editing the mesh settings marks the mesh out of date and disables Run again.
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.click_text("Quadratic elements", &mut draw);
        h.settle(&mut draw);
        assert!(h.has_text("Mesh out of date"));
        sent(&e.rpc);
        h.click_exact_text("Run", &mut draw);
        drop(draw);
        assert!(!has(&sent(&e.rpc), &ClientRequest::RunSimulation));
        assert_eq!(mesh_state(&ui), MeshState::OutOfDate);
    }

    const BLOCK: SimBodyRef = SimBodyRef::Part { part_id: 2 };

    /// The beam moved to x = 20..40 as part 2 "Block" (its face 1 touches the beam's face 2).
    fn block() -> PartBody {
        let mut p = beam();
        p.part_id = 2;
        p.name = "Block".into();
        let mut mesh = (*p.mesh).clone();
        for v in &mut mesh.positions_mm {
            v[0] += 20.0;
        }
        mesh.bounds = Some(Aabb3 { min: Vec3::new(20.0, 0.0, 0.0), max: Vec3::new(40.0, 10.0, 5.0) });
        p.mesh = mesh.into();
        p
    }

    /// The complete cantilever plus the block as a second steel body, meshed.
    fn two_bodies() -> ClientUiState {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.parts.push(block());
        ui.snapshot.simulation.as_mut().unwrap().bodies.push(SimBody { body: BLOCK, material: Some(SimMaterial::steel()) });
        let run = ui.snapshot.simulation_run.as_mut().unwrap();
        (run.mesh, run.mesh_up_to_date) = (Some(mesh_fixture()), true);
        ui
    }

    #[test]
    fn contacts_are_detected_before_run_and_can_be_added_deleted_and_highlighted() {
        let mut ui = two_bodies();
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("No contacts yet: press Detect contacts"), "contacts are listed before any run");
        assert!(!h.has_text("when the study runs"));
        assert!(h.has_text("Detect contacts (Contacts)"), "Run waits for contact detection");
        sent(&e.rpc);
        h.click_exact_text("Run", &mut draw);
        assert!(!has(&sent(&e.rpc), &ClientRequest::RunSimulation));
        h.click_exact_text("Detect contacts", &mut draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::DetectSimulationContacts { tab_id: 3 }));
        h.settle(&mut draw);
        assert!(!h.has_text("Detected"), "the node decides, not the button press");
        drop(draw);
        // The node's snapshot after the detection: contacts up to date.
        ui.snapshot.simulation_run.as_mut().unwrap().contacts_up_to_date = true;
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Ready to run") && h.has_text("Detected"));
        h.click_exact_text("Run", &mut draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::RunSimulation));

        // Add a contact by picking a face of each body (side A, then side B).
        h.click_exact_text("Add contact", &mut draw);
        assert!(h.has_text("Side A: 0 selected") && h.has_text("Side B: 0 selected"));
        drop(draw);
        let down = DVec3::new(0.0, 0.0, -1.0);
        assert!(handle_viewport_click(&mut ui, DVec3::new(10.0, 5.0, 50.0), down));
        assert!(handle_viewport_click(&mut ui, DVec3::new(30.0, 5.0, 50.0), down));
        let a = face(3);
        let b = SimFaceRef { body: BLOCK, face_id: 3 };
        assert_eq!(ui.selected_faces, vec![FaceKey::part(1, 3), FaceKey::part(2, 3)], "both sides are highlighted");
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Beam face 3 [X]") && h.has_text("Block face 3 [X]"));
        h.click_exact_text("OK", &mut draw);
        drop(draw);
        let user = SimContact { id: 0, kind: SimContactKind::Bonded, faces_a: vec![a], faces_b: vec![b], auto_detected: false };
        let reqs = sent(&e.rpc);
        assert!(has(&reqs, &ClientRequest::UpsertSimulationContact { contact: user.clone() }), "{reqs:?}");
        assert!(ui.simulation_tab.editor.is_none());

        // The node lists it: hovering the row highlights its faces, [x] deletes it.
        ui.snapshot.simulation.as_mut().unwrap().contacts = vec![SimContact { id: 40, ..user }];
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        let row = h.find("Beam - Block").expect("contact row");
        h.frame(vec![egui::Event::PointerMoved(row.center())], &mut draw);
        h.frame(Vec::new(), &mut draw);
        drop(draw);
        assert_eq!(ui.selected_faces, vec![FaceKey::part(1, 3), FaceKey::part(2, 3)], "the hovered contact's faces highlight");
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.frame(vec![egui::Event::PointerMoved(egui::pos2(900.0, 400.0))], &mut draw);
        h.frame(Vec::new(), &mut draw);
        drop(draw);
        assert!(ui.selected_faces.is_empty(), "the highlight goes with the pointer");
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        sent(&e.rpc);
        h.click_exact_text("[x]", &mut draw);
        drop(draw);
        assert!(has(&sent(&e.rpc), &ClientRequest::DeleteSimulationItem { id: 40 }));
    }

    #[test]
    fn colour_limits_are_auto_or_custom_per_session() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Done, results: Some(results_fixture()), mesh: None, ..Default::default() });
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Colour limits") && h.has_text("Auto") && h.has_text("Custom"));
        assert!(h.find_exact("Min").is_none(), "no limit fields while Auto");
        let auto_key = {
            drop(draw);
            let g = overlay_geometry(&mut ui).unwrap();
            format!("{:?}", g.opaque_verts)
        };
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.click_exact_text("Custom", &mut draw);
        h.settle(&mut draw);
        assert!(h.find_exact("Min").is_some() && h.find_exact("Max").is_some(), "Custom shows the limit fields");
        drop(draw);
        assert_eq!(color_range(&ui.simulation_tab), Some((10.0, 40.0)));

        // Custom limits 0..100 MPa: legend and colour map use them.
        ui.simulation_tab.color_ranges.insert(SimQuantity::VonMises, (0.0, 100.0));
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("100.0") && h.has_text("50.00"), "legend ticks follow the custom limits");
        drop(draw);
        let l = legend(&ui).unwrap();
        assert_eq!((l.min, l.max), (0.0, 100.0));
        let g = format!("{:?}", overlay_geometry(&mut ui).unwrap().opaque_verts);
        assert_ne!(g, auto_key, "the overlay cache is rebuilt for new limits");
        let bodies = &results(&ui.snapshot).unwrap().bodies;
        let want = build_sim_result_geometry(
            bodies,
            &SimDisplay { quantity: SimQuantity::VonMises, deformation_scale: display_scale(&ui), range: Some((0.0, 100.0)), show_mesh_edges: false },
        );
        assert_eq!(g, format!("{:?}", want.0.opaque_verts), "the range reaches the geometry builder");

        // Back to Auto.
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.click_exact_text("Auto", &mut draw);
        drop(draw);
        assert_eq!(color_range(&ui.simulation_tab), None);
        assert_eq!(format!("{:?}", overlay_geometry(&mut ui).unwrap().opaque_verts), auto_key);
    }

    #[test]
    fn the_deformation_scale_is_auto_true_or_custom() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Done, results: Some(results_fixture()), mesh: None, ..Default::default() });
        let auto = auto_deformation_scale(&results(&ui.snapshot).unwrap().bodies);
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Auto (× ") && h.has_text("True scale (1×)"));
        drop(draw);
        assert_eq!(display_scale(&ui), auto, "Auto by default");

        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.click_exact_text("True scale (1×)", &mut draw);
        drop(draw);
        assert_eq!(display_scale(&ui), 1.0);
        // The bounds follow the drawn (deformed) surface: lowest node z = 0 - 0.1 * scale.
        assert!((model_bounds(&ui).unwrap().min.z + 0.1).abs() < 1e-5);

        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.click_exact_text("Custom scale", &mut draw);
        h.settle(&mut draw);
        assert!(h.has_text("Scale ×"), "Custom has a number field");
        drop(draw);
        assert_eq!(ui.simulation_tab.deformation_scale, DeformationScale::Custom(1.0), "Custom starts from the drawn scale");
        ui.simulation_tab.deformation_scale = DeformationScale::Custom(10.0);
        assert_eq!(display_scale(&ui), 10.0);
        assert!((model_bounds(&ui).unwrap().min.z + 1.0).abs() < 1e-5);
        // Picking hits the surface drawn at that scale: straight down at (15, 2) the top
        // triangle sits at z = 5 - 0.2 * 10 * 15 / 20 = 3.5.
        let hit = hit_result_surface(&ui, DVec3::new(15.0, 2.0, 50.0), DVec3::new(0.0, 0.0, -1.0)).expect("hit");
        assert!((hit.distance - 46.5).abs() < 1e-4, "{}", hit.distance);
        ui.simulation_tab.deformed = false;
        assert_eq!(display_scale(&ui), 0.0, "undeformed");
    }

    #[test]
    fn the_hover_probe_shows_the_value_under_the_cursor() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Done, results: Some(results_fixture()), mesh: None, ..Default::default() });
        ui.simulation_tab.deformed = false;
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        h.click_text("Probe values under the cursor", &mut draw);
        drop(draw);
        assert!(ui.simulation_tab.probe, "the Results window toggles the probe");

        // Hover (15, 2) on the top triangle: weights 0.25 / 0.55 / 0.2 of 40 / 10 / 12 MPa.
        let vp = inventia_math::Vec2::new(1280.0, 800.0);
        e.cam.orthographic = false;
        e.cam.target = Vec3::new(10.0, 5.0, 2.5);
        e.cam.distance_mm = 120.0;
        e.cam.set_view_direction(Vec3::new(0.3, 0.2, 1.0));
        let (px, _) = e.cam.project_world_to_screen(DVec3::new(15.0, 2.0, 5.0), vp).expect("on screen");
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &e.cam, px, vp);
        let r = ui.simulation_tab.probe_reading.expect("a reading on the model");
        assert!((r.value - 17.9).abs() < 1e-3, "{r:?}");
        assert_eq!(r.text(), "17.90 MPa");
        assert_eq!(r.at, [px.x, px.y], "at the cursor (1 px per point)");
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        let label = h.find_exact("17.90 MPa").expect("label drawn");
        assert!(label.min.x >= px.x && label.min.y >= px.y && label.min.x - px.x < 60.0, "next to the cursor: {label:?} vs {px:?}");
        drop(draw);

        // Displacement shows mm.
        ui.simulation_tab.quantity = SimQuantity::Displacement;
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &e.cam, px, vp);
        assert_eq!(ui.simulation_tab.probe_reading.unwrap().text(), "0.1500 mm");

        // Off the model: no label.
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &e.cam, inventia_math::Vec2::new(5.0, 5.0), vp);
        assert!(ui.simulation_tab.probe_reading.is_none());
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.find_exact("0.1500 mm").is_none(), "no label off the model");
        drop(draw);

        // Probe off: nothing read even on the model.
        ui.simulation_tab.probe = false;
        crate::viewport_input::update_hover_and_sketch_cursor(&mut ui, &e.cam, px, vp);
        assert!(ui.simulation_tab.probe_reading.is_none());
    }

    #[test]
    fn results_show_a_colour_map_legend_maxima_and_safety_factor() {
        let mut ui = with_source(complete(sim_state()));
        let res = results_fixture();
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Done, results: Some(res.clone()), mesh: None, ..Default::default() });
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        assert!(h.has_text("Done: results are up to date"));
        assert!(h.has_text("Von Mises stress (MPa)"), "legend title");
        assert!(h.has_text("10.00") && h.has_text("40.00"), "legend range = nodal stress range");
        assert!(h.has_text("Max displacement: 0.2000 mm"));
        assert!(h.has_text("Max von Mises stress: 47.00 MPa"));
        assert!(h.has_text("Min safety factor: 5.00"), "235 / 47");
        h.click_exact_text("Displacement", &mut draw);
        drop(draw);
        assert_eq!(ui.simulation_tab.quantity, SimQuantity::Displacement);
        let l = legend(&ui).expect("legend while results are shown");
        assert!(l.min == 0.0 && (l.max - 0.2).abs() < 1e-6, "{l:?}");

        // The colour-mapped result replaces the model; glyphs are drawn too.
        assert!(results_shown(&ui));
        let n_tris = overlay_geometry(&mut ui).unwrap().opaque_indices.len() / 3;
        assert!(n_tris >= 2, "two result triangles at least");
        let lines = overlay_geometry(&mut ui).unwrap().line_verts.len();
        assert!(lines > 0, "fixture / load glyph lines");
        // Picking in results mode hits the result surface (face ids from the result mesh).
        let (ro, rd) = (DVec3::new(10.0, 3.0, 50.0), DVec3::new(0.0, 0.0, -1.0));
        ui.simulation_tab.deformed = false;
        assert_eq!(pick_face(&ui, ro, rd), Some(face(3)));
    }

    #[test]
    fn setup_glyphs_sit_on_the_b_rep_faces() {
        let mut ui = with_source(complete(sim_state()));
        let g = overlay_geometry(&mut ui).unwrap();
        assert!(g.opaque_indices.is_empty(), "no result surface without results");
        assert!(!g.line_verts.is_empty(), "fixture and force glyphs from the B-rep face triangles");
        assert_eq!(brep_face_triangles(&beam().mesh, 2, None).len(), 2);
    }

    #[test]
    fn editing_geometry_shows_results_as_stale() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Stale, results: Some(results_fixture()), mesh: None, ..Default::default() });
        let mut e = env();
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry));
        assert!(h.has_text("Results are out of date"));
        assert!(h.has_text("Von Mises stress (MPa) - stale"), "the legend says the shown results are stale");
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Error { message: "under-constrained".into() }, results: None, mesh: None, ..Default::default() });
        h.settle(|ctx| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry));
        assert!(h.has_text("Run failed: under-constrained"));
    }

    #[test]
    fn read_only_study_sends_no_edits() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.read_only = true;
        let mut e = env();
        let mut h = UiHarness::new();
        let mut draw = |ctx: &egui::Context| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry);
        h.settle(&mut draw);
        sent(&e.rpc);
        e.rpc.take_diverted();
        for label in ["Add fixture", "Add force", "Add gravity", "[x]", "Run study", "Edit"] {
            h.click_exact_text(label, &mut draw);
        }
        drop(draw);
        let reqs = sent(&e.rpc);
        let diverted = e.rpc.take_diverted();
        assert!(reqs.iter().chain(&diverted).all(|r| !crate::rpc_client::is_mutating_request(r)), "{reqs:?} {diverted:?}");
        assert!(ui.simulation_tab.editor.is_none(), "no editor opens");
    }

    #[test]
    fn study_ui_text_is_ascii_or_allowed_symbols() {
        let mut ui = with_source(complete(sim_state()));
        ui.snapshot.simulation_run = Some(SimulationRun { status: SimulationStatus::Done, results: Some(results_fixture()), mesh: None, ..Default::default() });
        ui.simulation_tab.editor = Some(SimItemEditor::new_force(ui.snapshot.simulation.as_ref().unwrap()));
        let src = include_str!("simulation_tab.rs");
        let allowed = ['±', 'Ø', '°', '×', '▲', '▼'];
        let code = src.split("#[cfg(test)]").next().unwrap();
        let bad: Vec<char> = code.chars().filter(|c| !c.is_ascii() && !allowed.contains(c)).collect();
        assert!(bad.is_empty(), "non-ASCII glyphs in the study UI: {bad:?}");
        let mut e = env();
        let mut h = UiHarness::new();
        h.settle(|ctx| draw_ui(ctx, &mut ui, &mut e.cam, &e.rpc, &mut e.launcher, &mut e.telemetry));
        assert!(h.has_text("Force") && h.has_text("Results"));
    }

    #[test]
    fn values_are_formatted_with_four_significant_digits() {
        assert_eq!(format_value(45.6), "45.60");
        assert_eq!(format_value(0.0123), "0.01230");
        assert_eq!(format_value(235.0), "235.0");
        assert_eq!(format_value(0.0), "0");
        assert_eq!(format_value(1.5e-5), "1.500e-5");
        assert_eq!(safety_factor_text(None), "- (unstressed, or no yield strength)");
        assert_eq!(safety_factor_text(Some(1.5333)), "1.53");
    }
}
